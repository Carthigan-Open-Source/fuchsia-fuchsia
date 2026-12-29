// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <ftw.h>
#include <lib/fit/defer.h>
#include <lib/stdcompat/string_view.h>
#include <limits.h>
#include <mntent.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <unistd.h>

#include <atomic>
#include <cerrno>
#include <chrono>
#include <cstdint>
#include <fstream>
#include <iostream>
#include <iterator>
#include <latch>
#include <string_view>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/fscrypt.h>
#include <linux/loop.h>

#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/fxl/strings/split_string.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/proc_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

using ::testing::IsSupersetOf;
using ::testing::UnorderedElementsAreArray;

bool skip_mount_tests = false;

class MountTest : public ::testing::Test {
 public:
  static void SetUpTestSuite() {
    // The unshare() call will isolate the mount namespaces for the running
    // test process. This allows the Linux-based tests to execute syscalls with
    // root permissions, without fear of messing the environment up. While the
    // Starnix tests don't strictly need to unshare, it's beneficial to run the
    // same test binaries on Linux and on Starnix so we can be sure the semantics
    // match. As a side effect, this means that the mounted directories will not
    // be viewable in traditional ways, e.g. ffx component explore.
    int rv = unshare(CLONE_NEWNS);
    if (rv == -1 && errno == EPERM) {
      // GTest does not support GTEST_SKIP() from a suite setup, so record that we want to skip
      // every test here and skip/fail in SetUp().
      skip_mount_tests = true;
      return;
    }
    ASSERT_EQ(rv, 0) << "unshare(CLONE_NEWNS) failed: " << strerror(errno) << "(" << errno << ")";
    rv = mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr);
    ASSERT_EQ(rv, 0) << "mount(/, MS_PRIVATE | MS_REC) failed: " << strerror(errno) << "(" << errno
                     << ")";
  }

  void SetUp() override {
    SKIP_UNLESS_PRIVILEGED(!skip_mount_tests) << "Permission denied for unshare(CLONE_NEWNS)";

    ASSERT_FALSE(temp_dir_.path().empty());
    ASSERT_THAT(mount(nullptr, temp_dir_.path().c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

    MakeOwnMount("1");
    MakeDir("1/1");
    MakeOwnMount("2");
    MakeDir("2/2");

    ASSERT_TRUE(FileExists("1/1"));
    ASSERT_TRUE(FileExists("2/2"));
  }

  /// All paths used in test functions are relative to the temp directory. This function makes the
  /// path absolute.
  std::string TestPath(const char *path) const { return temp_dir_.path() + "/" + path; }

  // Create a directory.
  int MakeDir(const char *name) const {
    auto path = TestPath(name);
    return mkdir(path.c_str(), 0777);
  }

  // Create a file.
  fbl::unique_fd MakeFile(const char *name) const {
    auto path = TestPath(name);
    return fbl::unique_fd(open(path.c_str(), O_CREAT | O_RDWR, S_IRUSR | S_IWUSR));
  }

  /// Make the directory into a bind mount of itself.
  int MakeOwnMount(const char *name) const {
    int err = MakeDir(name);
    if (err < 0)
      return err;
    return Mount(name, name, MS_BIND | MS_PRIVATE);
  }

  // Call mount with a null fstype and data.
  int Mount(const char *src, const char *target, int flags) const {
    return mount(src == nullptr ? nullptr : TestPath(src).c_str(), TestPath(target).c_str(),
                 nullptr, flags, nullptr);
  }

  int Unmount(const char *path, int flags) const {
    return umount2(path == nullptr ? nullptr : TestPath(path).c_str(), flags);
  }

  ::testing::AssertionResult FileExists(const char *name) const {
    auto path = TestPath(name);
    if (access(path.c_str(), F_OK) != 0)
      return ::testing::AssertionFailure() << path << ": " << strerror(errno);
    return ::testing::AssertionSuccess();
  }

 private:
  test_helper::ScopedTempDir temp_dir_;
};

[[maybe_unused]] void DumpMountinfo() {
  int fd = open("/proc/self/mountinfo", O_RDONLY);
  char buf[10000];
  size_t n;
  while ((n = read(fd, buf, sizeof(buf))) > 0)
    write(STDOUT_FILENO, buf, n);
  close(fd);
}

#define ASSERT_SUCCESS(call) ASSERT_THAT((call), SyscallSucceeds())

TEST_F(MountTest, RecursiveBind) {
  // Make some mounts
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount("2", "a/1", MS_BIND));
  ASSERT_TRUE(FileExists("a/1"));
  ASSERT_TRUE(FileExists("a/1/2"));

  // Copy the tree
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(Mount("a", "b", MS_BIND | MS_REC));
  ASSERT_TRUE(FileExists("b/1"));
  ASSERT_TRUE(FileExists("b/1/2"));
}

TEST_F(MountTest, BindIgnoresSharingFlags) {
  ASSERT_SUCCESS(MakeDir("a"));
  // The bind mount should ignore the MS_SHARED flag, so we should end up with non-shared mounts.
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND | MS_SHARED));
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(Mount("a", "b", MS_BIND | MS_SHARED));

  ASSERT_SUCCESS(Mount("2", "a/1", MS_BIND));
  ASSERT_TRUE(FileExists("a/1/2"));
  ASSERT_FALSE(FileExists("b/1/2"));
}

TEST_F(MountTest, BasicSharing) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  // Must be done in two steps! MS_BIND | MS_SHARED just ignores the MS_SHARED
  ASSERT_SUCCESS(Mount(nullptr, "a", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(Mount("a", "b", MS_BIND));

  ASSERT_SUCCESS(Mount("2", "a/1", MS_BIND));
  ASSERT_TRUE(FileExists("a/1/2"));
  ASSERT_TRUE(FileExists("b/1/2"));
  ASSERT_FALSE(FileExists("1/1/2"));
}

TEST_F(MountTest, FlagVerification) {
  ASSERT_THAT(Mount(nullptr, "1", MS_SHARED | MS_PRIVATE), SyscallFailsWithErrno(EINVAL));
  ASSERT_THAT(Mount(nullptr, "1", MS_SHARED | MS_NOUSER), SyscallFailsWithErrno(EINVAL));
  ASSERT_THAT(Mount(nullptr, "1", MS_SHARED | MS_SILENT), SyscallSucceeds());
}

// Quiz question A from https://www.kernel.org/doc/Documentation/filesystems/sharedsubtree.txt
TEST_F(MountTest, QuizAMountMove) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SHARED));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount("a", "1/1", MS_MOVE));

  ASSERT_TRUE(FileExists("1/1"));
  ASSERT_TRUE(FileExists("1/1/1"));
  ASSERT_TRUE(FileExists("1/1/1/1"));
}

// Quiz question B from https://www.kernel.org/doc/Documentation/filesystems/sharedsubtree.txt
TEST_F(MountTest, QuizBRecursion) {
  // Create a hierarchy
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount("2", "a/1", MS_BIND));

  // Make it shared
  ASSERT_SUCCESS(Mount(nullptr, "a", MS_SHARED | MS_REC));

  // Clone it into itself
  ASSERT_SUCCESS(Mount("a", "a/1/2", MS_BIND | MS_REC));
  ASSERT_TRUE(FileExists("a/1/2/1/2"));
  ASSERT_FALSE(FileExists("a/1/2/1/2/1/2"));
  ASSERT_FALSE(FileExists("a/1/2/1/2/1/2/1/2"));
}

// Quiz question C from https://www.kernel.org/doc/Documentation/filesystems/sharedsubtree.txt
TEST_F(MountTest, QuizCPropagation) {
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("1/1/2"));
  ASSERT_SUCCESS(MakeDir("1/1/2/3"));
  ASSERT_SUCCESS(MakeDir("1/1/test"));

  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount("1/1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SLAVE));
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(Mount("1/1/2", "b", MS_BIND));
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SLAVE));

  ASSERT_SUCCESS(Mount("2", "a/test", MS_BIND));
  ASSERT_TRUE(FileExists("1/1/test/2"));
}

TEST_F(MountTest, PropagateOntoMountRoot) {
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("1/1/1"));
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount("1/1", "a", MS_BIND));
  // The propagation of this should be equivalent to shadowing the "a" mount.
  ASSERT_SUCCESS(Mount("2", "1/1", MS_BIND));
  ASSERT_TRUE(FileExists("a/2"));
}

TEST_F(MountTest, InheritShared) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount(nullptr, "a", MS_SHARED));
  ASSERT_SUCCESS(Mount("2", "a/1", MS_BIND));
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(Mount("a/1", "b", MS_BIND));
  ASSERT_SUCCESS(Mount("1", "b/2", MS_BIND));
  ASSERT_TRUE(FileExists("a/1/2/1"));
}

TEST_F(MountTest, LotsOfShadowing) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SHARED));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
}

TEST_F(MountTest, PropagateUnmount) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount(nullptr, "1", MS_SHARED));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount("2", "1/1", MS_BIND));
  ASSERT_TRUE(FileExists("1/1/2"));
  ASSERT_TRUE(FileExists("a/1/2"));

  ASSERT_SUCCESS(Unmount("1/1", 0));
  ASSERT_FALSE(FileExists("1/1/2"));
  ASSERT_FALSE(FileExists("a/1/2"));
}

TEST_F(MountTest, PropagateOvermount) {
  // Set up shared mount "a" and slave mount "b".
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(Mount("1", "a", MS_BIND));
  ASSERT_SUCCESS(Mount(nullptr, "a", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(Mount("a", "b", MS_BIND));
  ASSERT_SUCCESS(Mount(nullptr, "b", MS_SLAVE));

  // Mount "2" at "b/1". Since "b" is a slave, this does not propagate to "a".
  ASSERT_SUCCESS(Mount("2", "b/1", MS_BIND));
  ASSERT_TRUE(FileExists("b/1/2"));
  ASSERT_FALSE(FileExists("a/1/2"));

  // Mount "1" at "a/1". This propagates from "a" to "b" at "b/1", overmounting the existing "2"
  // mount and reparenting it onto the propagated mount's root.
  ASSERT_SUCCESS(Mount("1", "a/1", MS_BIND));
  ASSERT_TRUE(FileExists("a/1/1"));
  ASSERT_TRUE(FileExists("b/1/2"));

  // Unmounting "b/1" should unmount the top (displaced) mount "2".
  ASSERT_SUCCESS(Unmount("b/1", 0));
  ASSERT_FALSE(FileExists("b/1/2"));
  ASSERT_TRUE(FileExists("b/1/1"));

  // Unmounting "b/1" again should unmount the propagated "1" mount.
  ASSERT_SUCCESS(Unmount("b/1", 0));
}

// TODO(tbodt): write more tests:
// - A and B are shared, make B downstream, make A private, should now both be private

// Check that correct mount root is reported in in `/proc/<pid>/mountinfo`.
TEST_F(MountTest, ProcMountInfoRoot) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(MakeDir("a/foo"));
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(Mount("a/foo", "b", MS_BIND));

  auto info = test_helper::ReadMountInfoLine(TestPath("b"));
  ASSERT_TRUE(info.has_value());
  EXPECT_EQ(info->root, "/a/foo");

  ASSERT_THAT(rmdir(TestPath("a/foo").c_str()), SyscallSucceeds());

  info = test_helper::ReadMountInfoLine(TestPath("b"));
  ASSERT_TRUE(info.has_value());
  EXPECT_EQ(info->root, "/a/foo//deleted");
}

TEST_F(MountTest, Ext4ReadOnlySmokeTest) {
  std::string expected_contents;
  EXPECT_TRUE(files::ReadFileToString("data/hello_world.txt", &expected_contents));

  fbl::unique_fd ext_image(open("data/mount_ext4.img", O_RDONLY));
  ASSERT_TRUE(ext_image.is_valid());
  auto loop_res = test_helper::ScopedLoopDevice::Create(ext_image.get());
  ASSERT_THAT(loop_res, SyscallResultIsOk());
  auto scoped_loop_device = std::move(loop_res.value());

  ASSERT_SUCCESS(MakeDir("basic_ext4"));
  auto mount_res = test_helper::ScopedMount::Mount(
      scoped_loop_device.path(), TestPath("basic_ext4"), "ext4", MS_RDONLY, nullptr);
  ASSERT_THAT(mount_res, SyscallResultIsOk());
  auto scoped_mount = std::move(mount_res.value());

  std::string observed_contents;
  EXPECT_TRUE(files::ReadFileToString(TestPath("basic_ext4/hello_world.txt"), &observed_contents));

  ASSERT_EQ(expected_contents, observed_contents);
}

TEST_F(MountTest, Ext4RequiresReadOnly) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "Starnix ext4 is read-only.";
  }

  fbl::unique_fd ext_image(open("data/mount_ext4.img", O_RDONLY));
  ASSERT_TRUE(ext_image.is_valid());
  auto loop_res = test_helper::ScopedLoopDevice::Create(ext_image.get());
  ASSERT_THAT(loop_res, SyscallResultIsOk());
  auto scoped_loop_device = std::move(loop_res.value());

  ASSERT_SUCCESS(MakeDir("basic_ext4"));
  const std::string mount_path = TestPath("basic_ext4");

  EXPECT_THAT(mount("/dev/null", mount_path.c_str(), "ext4", 0, nullptr),
              SyscallFailsWithErrno(ENODEV));
  EXPECT_THAT(mount(scoped_loop_device.path().c_str(), mount_path.c_str(), "ext4", 0, nullptr),
              SyscallFailsWithErrno(EROFS));

  auto mount_res = test_helper::ScopedMount::Mount(scoped_loop_device.path(), mount_path, "ext4",
                                                   MS_RDONLY, nullptr);
  ASSERT_THAT(mount_res, SyscallResultIsOk());
  auto scoped_mount = std::move(mount_res.value());

  EXPECT_THAT(access(mount_path.c_str(), W_OK), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(mount(nullptr, mount_path.c_str(), nullptr, MS_REMOUNT, nullptr),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(mount(nullptr, mount_path.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
}

TEST_F(MountTest, ErofsReadOnlySmokeTest) {
  std::string expected_contents;
  EXPECT_TRUE(files::ReadFileToString("data/file1", &expected_contents));

  fbl::unique_fd loop_control(open("/dev/loop-control", O_RDWR, 0777));
  ASSERT_TRUE(loop_control.is_valid());

  int free_loop_device_num(ioctl(loop_control.get(), LOOP_CTL_GET_FREE, nullptr));
  ASSERT_TRUE(free_loop_device_num >= 0);

  std::string loop_device_path = "/dev/loop" + std::to_string(free_loop_device_num);
  fbl::unique_fd free_loop_device(open(loop_device_path.c_str(), O_RDONLY, 0644));
  ASSERT_TRUE(free_loop_device.is_valid());

  fbl::unique_fd erofs_image(open("data/simple.erofs", O_RDONLY, 0644));
  ASSERT_TRUE(erofs_image.is_valid());

  ASSERT_SUCCESS(ioctl(free_loop_device.get(), LOOP_SET_FD, erofs_image.get()));

  ASSERT_SUCCESS(MakeDir("basic_erofs"));
  ASSERT_SUCCESS(mount(loop_device_path.c_str(), TestPath("basic_erofs").c_str(), "erofs",
                       MS_RDONLY, nullptr));

  std::string observed_contents;
  EXPECT_TRUE(files::ReadFileToString(TestPath("basic_erofs/file1"), &observed_contents));

  ASSERT_EQ(expected_contents, observed_contents);
}

TEST_F(MountTest, ErofsRejectsCasefoldMountOption) {
  fbl::unique_fd erofs_image(open("data/simple.erofs", O_RDONLY));
  ASSERT_TRUE(erofs_image.is_valid()) << strerror(errno);
  auto loop_res = test_helper::ScopedLoopDevice::Create(erofs_image.get());
  ASSERT_THAT(loop_res, SyscallResultIsOk());
  auto scoped_loop_device = std::move(loop_res.value());

  std::string mount_dir = TestPath("erofs_casefold");
  ASSERT_THAT(mkdir(mount_dir.c_str(), 0755), SyscallSucceeds());

  auto res = test_helper::ScopedMount::Mount(scoped_loop_device.path(), mount_dir, "erofs",
                                             MS_RDONLY, "casefold");
  if (!test_helper::IsStarnix() && res.is_error() && res.error_value() == ENODEV) {
    GTEST_SKIP() << "erofs filesystem is not supported by kernel.";
  }
  EXPECT_THAT(res, SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMount::Mount(scoped_loop_device.path(), mount_dir, "erofs",
                                              MS_RDONLY, "casefold=1"),
              SyscallResultIsErrno(EINVAL));
}

TEST_F(MountTest, ErofsSpecialNodes) {
  constexpr size_t kBlockSize = 4096;
  constexpr size_t kInodeSlotSize = 32;
  constexpr size_t kSuperblockOffset = 1024;
  constexpr size_t kDirentSize = 12;
  constexpr uint32_t kErofsMagic = 0xE0F5E1E2;
  constexpr uint32_t kMetaBlock = 1;
  constexpr uint32_t kDirDataBlock = 2;
  constexpr uint32_t kTotalBlocks = 3;

  auto put_le16 = [](uint8_t *dst, uint16_t val) {
    uint32_t v = val;
    dst[0] = static_cast<uint8_t>(v & 0xffu);
    dst[1] = static_cast<uint8_t>((v >> 8u) & 0xffu);
  };
  auto put_le32 = [](uint8_t *dst, uint32_t val) {
    dst[0] = static_cast<uint8_t>(val & 0xffu);
    dst[1] = static_cast<uint8_t>((val >> 8u) & 0xffu);
    dst[2] = static_cast<uint8_t>((val >> 16u) & 0xffu);
    dst[3] = static_cast<uint8_t>((val >> 24u) & 0xffu);
  };
  auto put_le64 = [&](uint8_t *dst, uint64_t val) {
    put_le32(dst, static_cast<uint32_t>(val & 0xffffffffu));
    put_le32(dst + 4, static_cast<uint32_t>(val >> 32u));
  };
  auto new_encode_dev = [](uint32_t maj, uint32_t min) -> uint32_t {
    return (min & 0xffu) | ((maj & 0xfffu) << 8u) | ((min & 0xfff00u) << 12u);
  };

  // Use 12-bit majors above 511 to avoid Linux DYN_MAJOR_RANGE collisions and cover extended
  // majors and minors (> 255).
  constexpr uint32_t kChrMajor = 0xabc;
  constexpr uint32_t kChrMinor = 0x1234;
  constexpr uint32_t kBlkMajor = 0xabd;
  constexpr uint32_t kBlkMinor = 0x205;
  constexpr uint32_t kZeroMajor = 1;
  constexpr uint32_t kZeroMinor = 5;

  std::vector<uint8_t> image(kTotalBlocks * kBlockSize, 0);
  uint8_t *sb = image.data() + kSuperblockOffset;
  put_le32(sb + 0, kErofsMagic);
  sb[12] = 12;           // blkszbits (4096)
  put_le16(sb + 14, 0);  // root_nid
  put_le64(sb + 16, 6);  // inos
  put_le32(sb + 36, kTotalBlocks);
  put_le32(sb + 40, kMetaBlock);

  uint8_t *meta = image.data() + (kMetaBlock * kBlockSize);

  auto write_compact = [&](uint64_t nid, uint16_t mode, uint16_t nlink, uint32_t size,
                           uint32_t raw_u, uint32_t ino) {
    uint8_t *slot = meta + (nid * kInodeSlotSize);
    put_le16(slot + 0, 0);  // compact inode, FlatPlain layout
    put_le16(slot + 4, mode);
    put_le16(slot + 6, nlink);
    put_le32(slot + 8, size);
    put_le32(slot + 16, raw_u);
    put_le32(slot + 20, ino);
  };
  auto write_extended = [&](uint64_t nid, uint16_t mode, uint32_t nlink, uint64_t size,
                            uint32_t raw_u, uint32_t ino) {
    uint8_t *slot = meta + (nid * kInodeSlotSize);
    put_le16(slot + 0, 1);  // extended inode, FlatPlain layout
    put_le16(slot + 4, mode);
    put_le64(slot + 8, size);
    put_le32(slot + 16, raw_u);
    put_le32(slot + 20, ino);
    put_le32(slot + 44, nlink);
  };

  constexpr uint64_t kChrNid = 1;
  constexpr uint64_t kBlkNid = 2;  // extended: occupies slots 2..3
  constexpr uint64_t kFifoNid = 4;
  constexpr uint64_t kSockNid = 5;  // extended: occupies slots 5..6
  constexpr uint64_t kZeroNid = 7;

  write_compact(kChrNid, S_IFCHR | 0600, 1, 0, new_encode_dev(kChrMajor, kChrMinor), 2);
  write_extended(kBlkNid, S_IFBLK | 0600, 1, 0, new_encode_dev(kBlkMajor, kBlkMinor), 3);
  write_compact(kFifoNid, S_IFIFO | 0644, 1, 0, 0, 4);
  write_extended(kSockNid, S_IFSOCK | 0755, 1, 0, 0, 5);
  write_compact(kZeroNid, S_IFCHR | 0444, 1, 0, new_encode_dev(kZeroMajor, kZeroMinor), 6);

  struct DirentSpec {
    const char *name;
    uint64_t nid;
    uint8_t file_type;
  };
  constexpr DirentSpec kDirents[] = {
      {.name = ".", .nid = 0, .file_type = 2},
      {.name = "..", .nid = 0, .file_type = 2},
      {.name = "blk", .nid = kBlkNid, .file_type = 4},
      {.name = "chr", .nid = kChrNid, .file_type = 3},
      {.name = "fifo", .nid = kFifoNid, .file_type = 5},
      {.name = "sock", .nid = kSockNid, .file_type = 6},
      {.name = "zero", .nid = kZeroNid, .file_type = 3},
  };
  constexpr size_t kDirentCount = std::size(kDirents);
  uint8_t *dir_block = image.data() + (kDirDataBlock * kBlockSize);
  size_t name_off = kDirentCount * kDirentSize;
  for (size_t i = 0; i < kDirentCount; ++i) {
    uint8_t *entry = dir_block + (i * kDirentSize);
    put_le64(entry + 0, kDirents[i].nid);
    put_le16(entry + 8, static_cast<uint16_t>(name_off));
    entry[10] = kDirents[i].file_type;
    size_t len = strlen(kDirents[i].name);
    memcpy(dir_block + name_off, kDirents[i].name, len);
    name_off += len;
  }

  write_compact(0, S_IFDIR | 0755, 2, static_cast<uint32_t>(name_off), kDirDataBlock, 1);

  // Use MUTABLE_STORAGE when available because Starnix loop devices cannot create slice VMO
  // children over resizable tmpfs files; fall back to TestPath when running without it.
  const char *mutable_storage = getenv("MUTABLE_STORAGE");
  std::string image_parent = (mutable_storage != nullptr && mutable_storage[0] != '\0')
                                 ? std::string(mutable_storage)
                                 : TestPath("");
  test_helper::ScopedTempDir image_dir(image_parent);
  ASSERT_FALSE(image_dir.path().empty());
  std::string image_path = image_dir.path() + "/erofs_special.img";
  ASSERT_TRUE(
      files::WriteFile(image_path, reinterpret_cast<const char *>(image.data()), image.size()));
  fbl::unique_fd erofs_image(open(image_path.c_str(), O_RDONLY));
  ASSERT_TRUE(erofs_image.is_valid()) << strerror(errno);

  auto loop_res = test_helper::ScopedLoopDevice::Create(erofs_image.get());
  ASSERT_THAT(loop_res, SyscallResultIsOk());
  auto scoped_loop_device = std::move(loop_res.value());

  std::string mount_dir = TestPath("erofs_special");
  auto res = test_helper::ScopedMount::CreateDirAndMount(scoped_loop_device.path(), mount_dir,
                                                         "erofs", MS_RDONLY, nullptr);
  if (!test_helper::IsStarnix() && res.is_error() && res.error_value() == ENODEV) {
    GTEST_SKIP() << "erofs filesystem is not supported by kernel.";
  }
  ASSERT_THAT(res, SyscallResultIsOk());
  auto scoped_mount = std::move(res.value());

  // TODO(https://fxbug.dev/598108570): Return ENXIO instead of ENODEV for unregistered devices.
  const int kUnregisteredDevErrno = test_helper::IsStarnix() ? ENODEV : ENXIO;

  struct stat st{};
  std::string chr_path = mount_dir + "/chr";
  ASSERT_THAT(stat(chr_path.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISCHR(st.st_mode));
  EXPECT_EQ(major(st.st_rdev), kChrMajor);
  EXPECT_EQ(minor(st.st_rdev), kChrMinor);
  EXPECT_EQ(st.st_size, 0);
  EXPECT_EQ(st.st_blocks, 0);
  {
    fbl::unique_fd fd(open(chr_path.c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(kUnregisteredDevErrno));
  }

  std::string blk_path = mount_dir + "/blk";
  ASSERT_THAT(stat(blk_path.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISBLK(st.st_mode));
  EXPECT_EQ(major(st.st_rdev), kBlkMajor);
  EXPECT_EQ(minor(st.st_rdev), kBlkMinor);
  EXPECT_EQ(st.st_size, 0);
  EXPECT_EQ(st.st_blocks, 0);
  {
    fbl::unique_fd fd(open(blk_path.c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(kUnregisteredDevErrno));
  }

  // Verify real driver dispatch on a registered character device (/dev/zero, 1:5).
  std::string zero_path = mount_dir + "/zero";
  ASSERT_THAT(stat(zero_path.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISCHR(st.st_mode));
  EXPECT_EQ(major(st.st_rdev), kZeroMajor);
  EXPECT_EQ(minor(st.st_rdev), kZeroMinor);
  EXPECT_EQ(st.st_size, 0);
  EXPECT_EQ(st.st_blocks, 0);
  {
    fbl::unique_fd zero_fd(open(zero_path.c_str(), O_RDONLY));
    ASSERT_TRUE(zero_fd.is_valid()) << strerror(errno);
    uint8_t zero_buf[16];
    memset(zero_buf, 0xaa, sizeof(zero_buf));
    ASSERT_THAT(read(zero_fd.get(), zero_buf, sizeof(zero_buf)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(zero_buf))));
    EXPECT_THAT(zero_buf, ::testing::Each(uint8_t{0}));
  }

  std::string fifo_path = mount_dir + "/fifo";
  ASSERT_THAT(stat(fifo_path.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISFIFO(st.st_mode));
  EXPECT_EQ(st.st_rdev, 0u);
  EXPECT_EQ(st.st_size, 0);
  EXPECT_EQ(st.st_blocks, 0);
  fbl::unique_fd reader(open(fifo_path.c_str(), O_RDONLY | O_NONBLOCK));
  ASSERT_TRUE(reader.is_valid()) << strerror(errno);
  fbl::unique_fd writer(open(fifo_path.c_str(), O_WRONLY | O_NONBLOCK));
  ASSERT_TRUE(writer.is_valid()) << strerror(errno);
  constexpr char kPayload[] = "hello";
  ASSERT_THAT(write(writer.get(), kPayload, sizeof(kPayload) - 1),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload) - 1)));
  char buf[16] = {};
  ASSERT_THAT(read(reader.get(), buf, sizeof(buf)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload) - 1)));
  EXPECT_EQ(std::string_view(buf, sizeof(kPayload) - 1), "hello");

  std::string sock_path = mount_dir + "/sock";
  ASSERT_THAT(stat(sock_path.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISSOCK(st.st_mode));
  EXPECT_EQ(st.st_rdev, 0u);
  EXPECT_EQ(st.st_size, 0);
  EXPECT_EQ(st.st_blocks, 0);
  {
    fbl::unique_fd fd(open(sock_path.c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(ENXIO));
  }
}

TEST_F(MountTest, RemountReadOnlyToReadWriteIgnored) {
  // Create a tmpfs mount with a readonly superblock, and verify the reported mount flags.
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", MS_RDONLY, nullptr), SyscallSucceeds());
  struct statfs64 fs_stat{};
  ASSERT_THAT(statfs64(dir.c_str(), &fs_stat), SyscallSucceeds());
  ASSERT_TRUE(fs_stat.f_flags & ST_RDONLY);

  // Attempt to bind remount as read-write, which will succeed without actually removing the
  // read-only mount flag.
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(statfs64(dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
}

TEST_F(MountTest, RemountReadWriteToReadOnly) {
  // Create a tmpfs mount with a read-write superblock, and verify the reported mount flags.
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  struct statfs64 fs_stat{};
  ASSERT_THAT(statfs64(dir.c_str(), &fs_stat), SyscallSucceeds());
  ASSERT_FALSE(fs_stat.f_flags & ST_RDONLY);

  // Remount read-only and verify the reported mount flags.
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(statfs64(dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);

  // Remount back to read-write and verify the reported flags.
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(statfs64(dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_FALSE(fs_stat.f_flags & ST_RDONLY);
}

TEST_F(MountTest, RemountBindReadOnlyFlagInheritance) {
  // To validate propagation and inheritance of the `MS_RDONLY` flag between base and bind mounts
  // we create:
  //   base - A tmpfs instance created with an initially read-only superblock.
  //   bind1 & bind2 - Bind mounts created from "base" directly.
  //   sub_bind1 - Bind mount created from "bind1".

  ASSERT_SUCCESS(MakeDir("base"));
  auto base_dir = TestPath("base");
  ASSERT_THAT(mount(nullptr, base_dir.c_str(), "tmpfs", MS_RDONLY, nullptr), SyscallSucceeds());

  ASSERT_SUCCESS(MakeDir("bind1"));
  auto bind1_dir = TestPath("bind1");
  ASSERT_THAT(mount(base_dir.c_str(), bind1_dir.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());

  ASSERT_SUCCESS(MakeDir("sub_bind1"));
  auto sub_bind1_dir = TestPath("sub_bind1");
  ASSERT_THAT(mount(bind1_dir.c_str(), sub_bind1_dir.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());

  ASSERT_SUCCESS(MakeDir("bind2"));
  auto bind2_dir = TestPath("bind2");
  ASSERT_THAT(mount(base_dir.c_str(), bind2_dir.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());

  // Verify the initial states of all the mounts.
  struct statfs64 fs_stat{};
  ASSERT_THAT(statfs64(base_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(bind1_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(sub_bind1_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(bind2_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);

  // Remounting "bind2" read-write will succeed, but have no visible effect because the superblock
  // is still read-write.
  ASSERT_THAT(mount(nullptr, bind2_dir.c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(statfs64(bind2_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);

  // Remount "base" read-write and verify that this only affects "bind2", because we just cleared
  // the `MS_RDONLY` bit associated with that bind mount, and now the superblock is also read-write.
  // "sub_bind1" and "bind2" remaining read-only, having inherited `MS_RDONLY` at creation.
  ASSERT_THAT(mount(nullptr, base_dir.c_str(), nullptr, MS_REMOUNT, nullptr), SyscallSucceeds());
  ASSERT_THAT(statfs64(base_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_FALSE(fs_stat.f_flags & ST_RDONLY);

  ASSERT_THAT(statfs64(base_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_FALSE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(bind1_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(sub_bind1_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(bind2_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_FALSE(fs_stat.f_flags & ST_RDONLY);

  // Remounting "sub_bind1" read-write will succeed, even though "bind1", from which it was created
  // is still read-only, because it only inherits the superblock state.
  ASSERT_THAT(mount(nullptr, sub_bind1_dir.c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(statfs64(sub_bind1_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_FALSE(fs_stat.f_flags & ST_RDONLY);

  // Remount the base filesystem read-only, and verify that all mounts are now read-only
  ASSERT_THAT(mount(nullptr, base_dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(statfs64(base_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(bind1_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(sub_bind1_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
  ASSERT_THAT(statfs64(bind2_dir.c_str(), &fs_stat), SyscallSucceeds());
  EXPECT_TRUE(fs_stat.f_flags & ST_RDONLY);
}

TEST_F(MountTest, RemountReadWriteToReadOnlyWithOpenWriterFails) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

  // Open a file for writing.
  fbl::unique_fd writer = MakeFile("a/foo");
  ASSERT_THAT(writer.get(), SyscallSucceeds());

  // Attempt to remount read-only. This should fail with EBUSY because of the open writer.
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));
}

TEST_F(MountTest, RemountBindReadWriteToReadOnlyWithOpenWriterToBindFails) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(MakeDir("b"));

  // Mount the filesystem read-write, and create a new bind mount to it.
  auto base = TestPath("a");
  ASSERT_THAT(mount(nullptr, base.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto bind = TestPath("b");
  ASSERT_THAT(mount(base.c_str(), bind.c_str(), nullptr, MS_BIND, nullptr), SyscallSucceeds());

  // Open files for writing via the base and the bind mount.
  fbl::unique_fd base_writer = MakeFile("a/base_writer");
  ASSERT_THAT(base_writer.get(), SyscallSucceeds());
  fbl::unique_fd bind_writer = MakeFile("b/bind_writer");
  ASSERT_THAT(bind_writer.get(), SyscallSucceeds());

  // Attempt to remount the bind read-only, without changing the filesystem to read-only.
  // This should fail with EBUSY because of the open `bind_writer`.
  ASSERT_THAT(mount(nullptr, bind.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));

  // Close the `bind_writer` and try remounting again.
  bind_writer.reset();
  ASSERT_THAT(mount(nullptr, bind.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
}

TEST_F(MountTest, RemountFilesystemReadWriteToReadOnlyWithOpenWriterToBindFails) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(MakeDir("b"));

  // Mount the filesystem read-write, and create a new bind mount to it.
  auto base = TestPath("a");
  ASSERT_THAT(mount(nullptr, base.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto bind = TestPath("b");
  ASSERT_THAT(mount(base.c_str(), bind.c_str(), nullptr, MS_BIND, nullptr), SyscallSucceeds());

  // Open a file for writing via bind mount.
  fbl::unique_fd bind_writer = MakeFile("b/bind_writer");
  ASSERT_THAT(bind_writer.get(), SyscallSucceeds());

  // Attempt to remount the base read-only, rendering the whole filesystem read-only.
  // This should fail with EBUSY because of the open `bind_writer`.
  ASSERT_THAT(mount(nullptr, base.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));

  // Close the `bind_writer` and try remounting again.
  bind_writer.reset();
  ASSERT_THAT(mount(nullptr, base.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
}

TEST_F(MountTest, RemountReadWriteToReadOnlyWithOpenReaderSucceeds) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

  // Create a file.
  ASSERT_THAT(MakeFile("a/foo").get(), SyscallSucceeds());

  // Open it for reading.
  fbl::unique_fd reader(open(TestPath("a/foo").c_str(), O_RDONLY));
  ASSERT_THAT(reader.get(), SyscallSucceeds());

  // Remount read-only should succeed.
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
}

struct MappedWriterRemountParam {
  const char *name;
  int prot;
};

class RemountMappedWriterTest : public MountTest,
                                public ::testing::WithParamInterface<MappedWriterRemountParam> {};

TEST_P(RemountMappedWriterTest, RemountReadWriteToReadOnlyFailsWhileMapped) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  fbl::unique_fd writer = MakeFile("a/foo");
  ASSERT_THAT(writer.get(), SyscallSucceeds());
  ASSERT_THAT(ftruncate(writer.get(), static_cast<off_t>(page_size)), SyscallSucceeds());

  auto mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, GetParam().prot, MAP_SHARED, writer.get(), 0));

  // Closing the fd leaves the shared mapping holding the writable open file description.
  writer.reset();

  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));

  mapped.Unmap();

  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/bar").c_str(), O_CREAT | O_RDWR, 0644)).get(),
              SyscallFailsWithErrno(EROFS));
}

INSTANTIATE_TEST_SUITE_P(
    MountTest, RemountMappedWriterTest,
    ::testing::Values(MappedWriterRemountParam{"ReadWrite", PROT_READ | PROT_WRITE},
                      MappedWriterRemountParam{"ReadOnly", PROT_READ}),
    [](const ::testing::TestParamInfo<MappedWriterRemountParam> &info) { return info.param.name; });

TEST_F(MountTest, RemountReadWriteToReadOnlyWithOpenSpecialFileWriterSucceeds) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

  auto fifo_path = TestPath("a/fifo");
  ASSERT_THAT(mkfifo(fifo_path.c_str(), 0666), SyscallSucceeds());

  fbl::unique_fd fifo_fd(open(fifo_path.c_str(), O_RDWR | O_NONBLOCK));
  ASSERT_THAT(fifo_fd.get(), SyscallSucceeds());

  // Open writers on special files (FIFOs, devices, sockets) do not block MS_REMOUNT | MS_RDONLY.
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());

  // Opening the special file for writing on the now read-only mount also succeeds.
  fbl::unique_fd fifo_fd2(open(fifo_path.c_str(), O_RDWR | O_NONBLOCK));
  ASSERT_THAT(fifo_fd2.get(), SyscallSucceeds());
}

TEST_F(MountTest, FailedRemountReadOnlyPreservesState) {
  ASSERT_SUCCESS(MakeDir("proc"));
  auto proc_dir = TestPath("proc");
  ASSERT_THAT(mount("proc", proc_dir.c_str(), "proc", 0, nullptr), SyscallSucceeds());

  const std::string writable_path = proc_dir + "/self/comm";

  // Failing MS_REMOUNT | MS_RDONLY on a writable mount must roll back the read-only seal.
  EXPECT_THAT(mount("proc", proc_dir.c_str(), "proc", MS_REMOUNT | MS_RDONLY, "hidepid=invalid"),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(fbl::unique_fd(open(writable_path.c_str(), O_WRONLY)).get(), SyscallSucceeds());

  // Remount read-only, then verify a failing read-only remount keeps the mount read-only.
  ASSERT_THAT(mount("proc", proc_dir.c_str(), "proc", MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  EXPECT_THAT(mount("proc", proc_dir.c_str(), "proc", MS_REMOUNT | MS_RDONLY, "hidepid=invalid"),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(fbl::unique_fd(open(writable_path.c_str(), O_WRONLY)).get(),
              SyscallFailsWithErrno(EROFS));
}

TEST_F(MountTest, NonReadOnlyRemountPreservesOpenWriters) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup = fit::defer([&] { umount2(dir.c_str(), MNT_DETACH); });

  fbl::unique_fd writer = MakeFile("a/foo");
  ASSERT_THAT(writer.get(), SyscallSucceeds());

  // Non-MS_RDONLY remounts succeed with an open writer and preserve the active writer count.
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_NOEXEC, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_NOEXEC, nullptr),
              SyscallSucceeds());

  EXPECT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));

  writer.reset();

  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
}

TEST_F(MountTest, RemountReadOnlyToReadWriteAllowsWriters) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(MakeDir("b"));
  ASSERT_SUCCESS(MakeDir("c"));
  auto dir_a = TestPath("a");
  auto dir_b = TestPath("b");
  auto dir_c = TestPath("c");

  ASSERT_THAT(mount(nullptr, dir_a.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_a = fit::defer([&] { umount2(dir_a.c_str(), MNT_DETACH); });
  {
    fbl::unique_fd init_file = MakeFile("a/foo");
    ASSERT_THAT(init_file.get(), SyscallSucceeds());
  }
  ASSERT_THAT(mount(dir_a.c_str(), dir_b.c_str(), nullptr, MS_BIND, nullptr), SyscallSucceeds());
  auto cleanup_b = fit::defer([&] { umount2(dir_b.c_str(), MNT_DETACH); });
  ASSERT_THAT(mount(dir_a.c_str(), dir_c.c_str(), nullptr, MS_BIND, nullptr), SyscallSucceeds());
  auto cleanup_c = fit::defer([&] { umount2(dir_c.c_str(), MNT_DETACH); });

  ASSERT_THAT(mount(nullptr, dir_a.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, dir_b.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, dir_c.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());

  // Unsealing only a bind mount still fails writable opens until the superblock is writable.
  ASSERT_THAT(mount(nullptr, dir_b.c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());
  EXPECT_THAT(fbl::unique_fd(open(TestPath("b/foo").c_str(), O_WRONLY)).get(),
              SyscallFailsWithErrno(EROFS));

  // Unsealing the superblock allows writes on `a` and `b`, while `c` remains per-mount read-only.
  ASSERT_THAT(mount(nullptr, dir_a.c_str(), nullptr, MS_REMOUNT, nullptr), SyscallSucceeds());
  EXPECT_THAT(fbl::unique_fd(open(TestPath("c/foo").c_str(), O_WRONLY)).get(),
              SyscallFailsWithErrno(EROFS));

  fbl::unique_fd writer_b(open(TestPath("b/foo").c_str(), O_WRONLY));
  ASSERT_THAT(writer_b.get(), SyscallSucceeds());
  EXPECT_THAT(mount(nullptr, dir_a.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(mount(nullptr, dir_b.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));
  writer_b.reset();

  // After closing the writer, read-only remounts succeed again, and unsealing `c` allows writes.
  ASSERT_THAT(mount(nullptr, dir_b.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, dir_a.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, dir_a.c_str(), nullptr, MS_REMOUNT, nullptr), SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, dir_c.c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());
  fbl::unique_fd writer_c(open(TestPath("c/foo").c_str(), O_WRONLY));
  ASSERT_THAT(writer_c.get(), SyscallSucceeds());
}

TEST_F(MountTest, OverlayUpperRemountReadOnlyWithOpenOverlayWriter) {
  ASSERT_SUCCESS(MakeDir("lower_root"));
  ASSERT_SUCCESS(MakeDir("upper_root"));
  ASSERT_SUCCESS(MakeDir("merged"));
  auto lower_root = TestPath("lower_root");
  auto upper_root = TestPath("upper_root");
  auto merged = TestPath("merged");

  ASSERT_THAT(mount(nullptr, lower_root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_lower = fit::defer([&] { umount2(lower_root.c_str(), MNT_DETACH); });
  ASSERT_THAT(mount(nullptr, upper_root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_upper = fit::defer([&] { umount2(upper_root.c_str(), MNT_DETACH); });

  ASSERT_SUCCESS(MakeDir("upper_root/upper"));
  ASSERT_SUCCESS(MakeDir("upper_root/work"));
  {
    fbl::unique_fd init_file = MakeFile("lower_root/file");
    ASSERT_THAT(init_file.get(), SyscallSucceeds());
  }

  std::string options = "lowerdir=" + lower_root + ",upperdir=" + TestPath("upper_root/upper") +
                        ",workdir=" + TestPath("upper_root/work");
  ASSERT_THAT(mount("overlay", merged.c_str(), "overlay", 0, options.c_str()), SyscallSucceeds());
  auto cleanup_merged = fit::defer([&] { umount2(merged.c_str(), MNT_DETACH); });

  // Open a writable overlay file, triggering copy-up to the upper filesystem.
  fbl::unique_fd overlay_writer(open(TestPath("merged/file").c_str(), O_RDWR));
  ASSERT_THAT(overlay_writer.get(), SyscallSucceeds());

  // Remounting the overlay itself read-only fails with `EBUSY` while `overlay_writer` is open,
  // whereas a per-mount read-only remount on `upper_root` succeeds.
  EXPECT_THAT(mount(nullptr, merged.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EBUSY));
  ASSERT_THAT(
      mount(nullptr, upper_root.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
      SyscallSucceeds());

  // After closing the overlay writer, remounting the upper superblock read-only succeeds and
  // subsequent writable opens through the overlay fail with `EROFS`.
  overlay_writer.reset();
  ASSERT_THAT(mount(nullptr, upper_root.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  EXPECT_THAT(fbl::unique_fd(open(TestPath("merged/file").c_str(), O_RDWR)).get(),
              SyscallFailsWithErrno(EROFS));
}

TEST_F(MountTest, ReadOnlyErrnoPrecedence) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

  ASSERT_THAT(MakeFile("a/file").get(), SyscallSucceeds());
  ASSERT_SUCCESS(MakeDir("a/sub"));
  ASSERT_THAT(mkfifo(TestPath("a/fifo").c_str(), 0666), SyscallSucceeds());

  ASSERT_THAT(mount(nullptr, dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());

  // Missing files without O_CREAT return ENOENT rather than EROFS.
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/missing").c_str(), O_WRONLY)).get(),
              SyscallFailsWithErrno(ENOENT));
  // Writable opens of directories return EISDIR rather than EROFS.
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/sub").c_str(), O_WRONLY)).get(),
              SyscallFailsWithErrno(EISDIR));
  // O_CREAT | O_RDONLY on an existing file succeeds even on a read-only mount.
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/file").c_str(), O_CREAT | O_RDONLY, 0644)).get(),
              SyscallSucceeds());
  // O_CREAT | O_RDONLY on a missing file fails with EROFS.
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/missing").c_str(), O_CREAT | O_RDONLY, 0644)).get(),
              SyscallFailsWithErrno(EROFS));
  // O_RDONLY | O_TRUNC fails with EROFS on a read-only mount.
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/file").c_str(), O_RDONLY | O_TRUNC)).get(),
              SyscallFailsWithErrno(EROFS));
  // O_TMPFILE on a non-directory returns ENOTDIR rather than EROFS.
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/file").c_str(), O_TMPFILE | O_RDWR, 0644)).get(),
              SyscallFailsWithErrno(ENOTDIR));
  // O_TMPFILE on a directory on a read-only mount returns EROFS.
  EXPECT_THAT(fbl::unique_fd(open(TestPath("a/sub").c_str(), O_TMPFILE | O_RDWR, 0644)).get(),
              SyscallFailsWithErrno(EROFS));
  // truncate(2) on a directory returns EISDIR rather than EROFS.
  EXPECT_THAT(truncate(TestPath("a/sub").c_str(), 0), SyscallFailsWithErrno(EISDIR));
  // xattr mutations return EROFS before prefix-specific checks (such as EPERM for user.* on a FIFO
  // or unprivileged trusted.* access).
  EXPECT_THAT(setxattr(TestPath("a/fifo").c_str(), "user.foo", "bar", 3, 0),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(removexattr(TestPath("a/fifo").c_str(), "user.foo"), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(setxattr(TestPath("a/file").c_str(), "trusted.foo", "bar", 3, 0),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(removexattr(TestPath("a/file").c_str(), "trusted.foo"), SyscallFailsWithErrno(EROFS));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    EXPECT_THAT(setxattr(TestPath("a/file").c_str(), "trusted.foo", "bar", 3, 0),
                SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(removexattr(TestPath("a/file").c_str(), "trusted.foo"),
                SyscallFailsWithErrno(EROFS));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Filesystems without fscrypt support (such as tmpfs) reject FS_IOC_SET_ENCRYPTION_POLICY as
  // unsupported (ENOTTY on Linux, ENOTSUP on Starnix) rather than EROFS.
  fbl::unique_fd sub_fd(open(TestPath("a/sub").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(sub_fd.get(), SyscallSucceeds());
  fscrypt_policy_v2 policy = {
      .version = FSCRYPT_POLICY_V2,
      .contents_encryption_mode = FSCRYPT_MODE_AES_256_XTS,
      .filenames_encryption_mode = FSCRYPT_MODE_AES_256_CTS,
      .flags = FSCRYPT_POLICY_FLAGS_PAD_16,
  };
  EXPECT_THAT(ioctl(sub_fd.get(), FS_IOC_SET_ENCRYPTION_POLICY, &policy),
              SyscallFailsWithErrno(::testing::AnyOf(ENOTSUP, ENOTTY)));
}

TEST_F(MountTest, UnlinkMountpointErrnoPrecedence) {
  constexpr uid_t kNonOwnerUid = 1000;
  constexpr gid_t kNonOwnerGid = 1000;

  ASSERT_THAT(MakeFile("bind_src_root_file").get(), SyscallSucceeds());
  ASSERT_THAT(MakeDir("bind_src_root_dir"), SyscallSucceeds());

  // Read-only parent superblock: EROFS takes precedence over EBUSY, entry-type mismatches,
  // trailing-slash checks, parent-write EACCES, and sticky-bit EPERM, while missing parent search
  // still fails with EACCES.
  auto ro_sb_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::CreateDirAndMount("", TestPath("ro_sb"), "tmpfs"));
  ASSERT_THAT(chmod(TestPath("ro_sb").c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(MakeDir("ro_sb/sticky"), SyscallSucceeds());
  ASSERT_THAT(chmod(TestPath("ro_sb/sticky").c_str(), S_ISVTX | 0777), SyscallSucceeds());
  ASSERT_THAT(MakeDir("ro_sb/nosearch"), SyscallSucceeds());
  ASSERT_THAT(chmod(TestPath("ro_sb/nosearch").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(MakeFile("ro_sb/mounted_file").get(), SyscallSucceeds());
  ASSERT_THAT(MakeDir("ro_sb/mounted_dir"), SyscallSucceeds());
  ASSERT_THAT(MakeFile("ro_sb/sticky/mounted_file").get(), SyscallSucceeds());
  ASSERT_THAT(MakeDir("ro_sb/sticky/mounted_dir"), SyscallSucceeds());
  ASSERT_THAT(MakeFile("ro_sb/nosearch/mounted_file").get(), SyscallSucceeds());
  auto ro_sb_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("ro_sb/mounted_file"), "", MS_BIND));
  auto ro_sb_dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_dir"), TestPath("ro_sb/mounted_dir"), "", MS_BIND));
  auto ro_sb_sticky_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("ro_sb/sticky/mounted_file"), "", MS_BIND));
  auto ro_sb_sticky_dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_dir"), TestPath("ro_sb/sticky/mounted_dir"), "", MS_BIND));
  auto ro_sb_nosearch_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("ro_sb/nosearch/mounted_file"), "", MS_BIND));
  ASSERT_THAT(Mount(nullptr, "ro_sb", MS_REMOUNT | MS_RDONLY), SyscallSucceeds());

  EXPECT_THAT(unlink(TestPath("ro_sb/mounted_file").c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(rmdir(TestPath("ro_sb/mounted_dir").c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(unlink(TestPath("ro_sb/mounted_file/").c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(rmdir(TestPath("ro_sb/mounted_file").c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(rmdir(TestPath("ro_sb/mounted_file/").c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(unlink(TestPath("ro_sb/mounted_dir").c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(unlink(TestPath("ro_sb/mounted_dir/").c_str()), SyscallFailsWithErrno(EROFS));

  // Read-only bind mount over a writable mount also rejects unlinking a mountpoint with EROFS.
  auto rw_base_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::CreateDirAndMount("", TestPath("rw_base"), "tmpfs"));
  ASSERT_THAT(MakeFile("rw_base/mounted_file").get(), SyscallSucceeds());
  ASSERT_THAT(MakeDir("rw_base/mounted_dir"), SyscallSucceeds());
  ASSERT_THAT(MakeDir("ro_bind"), SyscallSucceeds());
  auto ro_bind_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount(TestPath("rw_base"), TestPath("ro_bind"), "", MS_BIND));
  auto ro_bind_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("ro_bind/mounted_file"), "", MS_BIND));
  auto ro_bind_dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_dir"), TestPath("ro_bind/mounted_dir"), "", MS_BIND));
  ASSERT_THAT(Mount(nullptr, "ro_bind", MS_BIND | MS_REMOUNT | MS_RDONLY), SyscallSucceeds());
  EXPECT_THAT(unlink(TestPath("ro_bind/mounted_file").c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(rmdir(TestPath("ro_bind/mounted_dir").c_str()), SyscallFailsWithErrno(EROFS));

  // Writable parent mount with a read-only child mount returns EBUSY, not EROFS.
  ASSERT_THAT(MakeDir("ro_child_dir"), SyscallSucceeds());
  ASSERT_THAT(MakeFile("ro_child_file").get(), SyscallSucceeds());
  auto ro_child_dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_dir"), TestPath("ro_child_dir"), "", MS_BIND));
  ASSERT_THAT(Mount(nullptr, "ro_child_dir", MS_BIND | MS_REMOUNT | MS_RDONLY), SyscallSucceeds());
  auto ro_child_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("ro_child_file"), "", MS_BIND));
  ASSERT_THAT(Mount(nullptr, "ro_child_file", MS_BIND | MS_REMOUNT | MS_RDONLY), SyscallSucceeds());
  EXPECT_THAT(rmdir(TestPath("ro_child_dir").c_str()), SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(unlink(TestPath("ro_child_file").c_str()), SyscallFailsWithErrno(EBUSY));

  SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids(kNonOwnerUid))
      << "Cannot switch UIDs in this environment.";

  ASSERT_THAT(MakeFile("bind_src_file").get(), SyscallSucceeds());
  ASSERT_THAT(chown(TestPath("bind_src_file").c_str(), kNonOwnerUid, kNonOwnerGid),
              SyscallSucceeds());
  ASSERT_THAT(MakeDir("bind_src_dir"), SyscallSucceeds());
  ASSERT_THAT(chown(TestPath("bind_src_dir").c_str(), kNonOwnerUid, kNonOwnerGid),
              SyscallSucceeds());

  // Non-writable, non-writable-sticky, and sticky directories on a writable mount.
  ASSERT_THAT(MakeDir("nowrite"), SyscallSucceeds());
  ASSERT_THAT(chmod(TestPath("nowrite").c_str(), 0555), SyscallSucceeds());
  ASSERT_THAT(MakeFile("nowrite/mounted_file").get(), SyscallSucceeds());
  ASSERT_THAT(MakeDir("nowrite/mounted_dir"), SyscallSucceeds());
  ASSERT_THAT(symlink("mounted_dir", TestPath("nowrite/link_to_dir").c_str()), SyscallSucceeds());
  ASSERT_THAT(symlink("mounted_file", TestPath("nowrite/link_to_file").c_str()), SyscallSucceeds());
  auto nw_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("nowrite/mounted_file"), "", MS_BIND));
  auto nw_dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_dir"), TestPath("nowrite/mounted_dir"), "", MS_BIND));

  ASSERT_THAT(MakeDir("nowrite_sticky"), SyscallSucceeds());
  ASSERT_THAT(chmod(TestPath("nowrite_sticky").c_str(), S_ISVTX | 0555), SyscallSucceeds());
  ASSERT_THAT(MakeFile("nowrite_sticky/mounted_file").get(), SyscallSucceeds());
  auto nws_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("nowrite_sticky/mounted_file"), "", MS_BIND));

  ASSERT_THAT(MakeDir("sticky_dir"), SyscallSucceeds());
  ASSERT_THAT(chmod(TestPath("sticky_dir").c_str(), S_ISVTX | 0777), SyscallSucceeds());
  ASSERT_THAT(MakeFile("sticky_dir/root_mounted_file").get(), SyscallSucceeds());
  ASSERT_THAT(MakeDir("sticky_dir/root_mounted_dir"), SyscallSucceeds());
  ASSERT_THAT(symlink("root_mounted_dir", TestPath("sticky_dir/root_link_to_dir").c_str()),
              SyscallSucceeds());
  ASSERT_THAT(symlink("root_mounted_file", TestPath("sticky_dir/root_link_to_file").c_str()),
              SyscallSucceeds());
  ASSERT_THAT(MakeFile("sticky_dir/user_mounted_file").get(), SyscallSucceeds());
  ASSERT_THAT(chown(TestPath("sticky_dir/user_mounted_file").c_str(), kNonOwnerUid, kNonOwnerGid),
              SyscallSucceeds());
  ASSERT_THAT(MakeDir("sticky_dir/user_mounted_dir"), SyscallSucceeds());
  ASSERT_THAT(chown(TestPath("sticky_dir/user_mounted_dir").c_str(), kNonOwnerUid, kNonOwnerGid),
              SyscallSucceeds());
  // Mount user-owned sources on root-owned mountpoints and root-owned sources on user-owned
  // mountpoints to confirm ownership is checked against the mountpoint node itself.
  auto st_root_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_file"), TestPath("sticky_dir/root_mounted_file"), "", MS_BIND));
  auto st_root_dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_dir"), TestPath("sticky_dir/root_mounted_dir"), "", MS_BIND));
  auto st_user_file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_file"), TestPath("sticky_dir/user_mounted_file"), "", MS_BIND));
  auto st_user_dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      TestPath("bind_src_root_dir"), TestPath("sticky_dir/user_mounted_dir"), "", MS_BIND));

  fbl::unique_fd ro_sb_fd(open(TestPath("ro_sb").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(ro_sb_fd.get(), SyscallSucceeds());
  fbl::unique_fd ro_sticky_fd(open(TestPath("ro_sb/sticky").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(ro_sticky_fd.get(), SyscallSucceeds());
  fbl::unique_fd ro_nosearch_fd(open(TestPath("ro_sb/nosearch").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(ro_nosearch_fd.get(), SyscallSucceeds());
  fbl::unique_fd nowrite_fd(open(TestPath("nowrite").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(nowrite_fd.get(), SyscallSucceeds());
  fbl::unique_fd nowrite_sticky_fd(
      open(TestPath("nowrite_sticky").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(nowrite_sticky_fd.get(), SyscallSucceeds());
  fbl::unique_fd sticky_fd(open(TestPath("sticky_dir").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(sticky_fd.get(), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kNonOwnerUid, kNonOwnerGid));

    // Read-only mount beats parent-write EACCES and sticky-bit EPERM, but missing search
    // permission on the parent directory returns EACCES first.
    EXPECT_THAT(unlinkat(ro_sb_fd.get(), "mounted_file", 0), SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(unlinkat(ro_sb_fd.get(), "mounted_dir", AT_REMOVEDIR),
                SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(unlinkat(ro_sticky_fd.get(), "mounted_file", 0), SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(unlinkat(ro_sticky_fd.get(), "mounted_dir", AT_REMOVEDIR),
                SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(unlinkat(ro_nosearch_fd.get(), "mounted_file", 0), SyscallFailsWithErrno(EACCES));

    // Non-writable parent directory on writable mount: EACCES beats EBUSY and entry-type
    // mismatches, while a trailing slash on `unlink` (without `AT_REMOVEDIR`) returns
    // ENOTDIR/EISDIR first and a missing entry returns ENOENT first.
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "mounted_file", 0), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "mounted_dir", AT_REMOVEDIR),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "mounted_file", AT_REMOVEDIR),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "mounted_file/", AT_REMOVEDIR),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "mounted_dir", 0), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "mounted_file/", 0), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "mounted_dir/", 0), SyscallFailsWithErrno(EISDIR));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "link_to_file/", 0), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "link_to_dir/", 0), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "link_to_dir/", AT_REMOVEDIR),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlinkat(nowrite_fd.get(), "missing", 0), SyscallFailsWithErrno(ENOENT));

    // Non-writable sticky directory: parent-write EACCES beats sticky-bit EPERM.
    EXPECT_THAT(unlinkat(nowrite_sticky_fd.get(), "mounted_file", 0),
                SyscallFailsWithErrno(EACCES));

    // Sticky directory on writable mount: EPERM beats EBUSY and entry-type mismatches, while a
    // trailing slash on `unlink` (without `AT_REMOVEDIR`) returns ENOTDIR/EISDIR first.
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_mounted_file", 0), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_mounted_dir", AT_REMOVEDIR),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_mounted_file", AT_REMOVEDIR),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_mounted_file/", AT_REMOVEDIR),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_mounted_dir", 0), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_mounted_file/", 0), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_mounted_dir/", 0), SyscallFailsWithErrno(EISDIR));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_link_to_file/", 0), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_link_to_dir/", 0), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "root_link_to_dir/", AT_REMOVEDIR),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "user_mounted_file", 0), SyscallFailsWithErrno(EBUSY));
    EXPECT_THAT(unlinkat(sticky_fd.get(), "user_mounted_dir", AT_REMOVEDIR),
                SyscallFailsWithErrno(EBUSY));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MountTest, ConcurrentRemountReadOnlyAndWriters) {
  ASSERT_SUCCESS(MakeDir("a"));
  ASSERT_SUCCESS(MakeDir("b"));
  auto base = TestPath("a");
  auto bind = TestPath("b");
  ASSERT_THAT(mount(nullptr, base.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_THAT(mount(base.c_str(), bind.c_str(), nullptr, MS_BIND, nullptr), SyscallSucceeds());

  ASSERT_THAT(MakeFile("a/existing").get(), SyscallSucceeds());

  const std::string writer_file = TestPath("b/file");
  const std::string existing_file = TestPath("b/existing");
  const std::string subdir = TestPath("b/dir");
  const std::string probe_file = TestPath("b/probe");

  std::latch ready(1);
  std::atomic<bool> stop{false};

  std::thread writer([&] {
    const char byte = 'x';
    ready.count_down();
    while (!stop.load(std::memory_order_relaxed)) {
      fbl::unique_fd fd(open(writer_file.c_str(), O_CREAT | O_RDWR | O_TRUNC, 0644));
      if (fd.is_valid()) {
        // Neither the bind mount nor its backing superblock may become read-only while `fd` holds
        // an active writer reference.
        struct statfs64 st{};
        ASSERT_THAT(fstatfs64(fd.get(), &st), SyscallSucceeds());
        ASSERT_EQ(static_cast<uint64_t>(st.f_flags) & ST_RDONLY, 0u);
        ASSERT_THAT(write(fd.get(), &byte, 1), SyscallSucceedsWithValue(1));
      } else {
        ASSERT_THAT(fd.get(), SyscallFailsWithErrno(EROFS));
      }

      ASSERT_THAT(chmod(existing_file.c_str(), 0644),
                  ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EROFS)));
      ASSERT_THAT(utimensat(AT_FDCWD, existing_file.c_str(), nullptr, 0),
                  ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EROFS)));
      ASSERT_THAT(mkdir(subdir.c_str(), 0755),
                  ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EROFS),
                                   SyscallFailsWithErrno(EEXIST)));
      ASSERT_THAT(rmdir(subdir.c_str()),
                  ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EROFS),
                                   SyscallFailsWithErrno(ENOENT)));

      fbl::unique_fd trunc_fd(open(existing_file.c_str(), O_RDONLY | O_TRUNC));
      ASSERT_THAT(trunc_fd.get(),
                  ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EROFS)));
    }
  });
  auto join_writer = fit::defer([&] {
    stop.store(true, std::memory_order_relaxed);
    writer.join();
  });

  ready.wait();

  for (int i = 0; i < 200; ++i) {
    const bool bind_only = (i % 2) == 0;
    const char *target = bind_only ? bind.c_str() : base.c_str();
    const uint64_t ro_flags =
        bind_only ? (MS_BIND | MS_REMOUNT | MS_RDONLY) : (MS_REMOUNT | MS_RDONLY);
    const uint64_t rw_flags = bind_only ? (MS_BIND | MS_REMOUNT) : MS_REMOUNT;

    if (int rc = mount(nullptr, target, nullptr, ro_flags, nullptr); rc == 0) {
      // Once read-only remount succeeds, no new writers may succeed until remounted read-write.
      EXPECT_THAT(fbl::unique_fd(open(probe_file.c_str(), O_CREAT | O_RDWR, 0644)).get(),
                  SyscallFailsWithErrno(EROFS));
      ASSERT_THAT(mount(nullptr, target, nullptr, rw_flags, nullptr), SyscallSucceeds());
    } else {
      EXPECT_THAT(rc, SyscallFailsWithErrno(EBUSY));
    }
  }

  join_writer.call();

  // Confirm no writer references leaked on either the bind mount or its backing superblock.
  ASSERT_THAT(mount(nullptr, bind.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, base.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
}

// Test that we can successfully mount ext4 images backed files in an fs that returns resizable
// VMOs.
TEST_F(MountTest, Ext4ReadOnlyInMutableStorageSmokeTest) {
  std::string expected_contents;
  ASSERT_TRUE(files::ReadFileToString("data/hello_world.txt", &expected_contents));

  // Copy the original ext4 image to a location in mutable storage.
  std::ifstream orig_image("data/mount_ext4.img", std::ios_base::in | std::ios::binary);
  std::string image_in_mut_storage_path =
      std::string(std::getenv("MUTABLE_STORAGE")) + "/mount_ext4_in_mut_storage.img";
  std::ofstream image_in_mut_storage(image_in_mut_storage_path,
                                     std::ios_base::out | std::ios::binary);
  ASSERT_TRUE(orig_image.good());
  ASSERT_TRUE(image_in_mut_storage.good());
  char buf[4096];
  do {
    orig_image.read(&buf[0], 4096);
    image_in_mut_storage.write(&buf[0], orig_image.gcount());
  } while (orig_image.gcount() > 0);
  orig_image.close();
  image_in_mut_storage.close();

  fbl::unique_fd ext_image(open(image_in_mut_storage_path.c_str(), O_RDONLY));
  ASSERT_TRUE(ext_image.is_valid());
  auto loop_res = test_helper::ScopedLoopDevice::Create(ext_image.get());
  ASSERT_THAT(loop_res, SyscallResultIsOk());
  auto scoped_loop_device = std::move(loop_res.value());

  ASSERT_SUCCESS(MakeDir("basic_ext4"));
  auto mount_res = test_helper::ScopedMount::Mount(
      scoped_loop_device.path(), TestPath("basic_ext4"), "ext4", MS_RDONLY, nullptr);
  ASSERT_THAT(mount_res, SyscallResultIsOk());
  auto scoped_mount = std::move(mount_res.value());

  std::string observed_contents;
  ASSERT_TRUE(files::ReadFileToString(TestPath("basic_ext4/hello_world.txt"), &observed_contents));

  ASSERT_EQ(expected_contents, observed_contents);
}

TEST_F(MountTest, BusyWithOpenFile) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  fbl::unique_fd foo = MakeFile("a/foo");
  ASSERT_TRUE(foo.is_valid());
  ASSERT_THAT(umount(dir.c_str()), SyscallFailsWithErrno(EBUSY));
  foo.reset();
  ASSERT_THAT(umount(dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, BusyWithCwd) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  char original_cwd[PATH_MAX] = {};
  getcwd(original_cwd, sizeof(original_cwd));
  ASSERT_THAT(chdir(dir.c_str()), SyscallSucceeds());
  ASSERT_THAT(umount(dir.c_str()), SyscallFailsWithErrno(EBUSY));
  ASSERT_THAT(chdir(original_cwd), SyscallSucceeds());
  ASSERT_THAT(umount(dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, BusyWithMmap) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  fbl::unique_fd foo = MakeFile("a/foo");
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void *mmap_addr = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, foo.get(), 0);
  foo.reset();
  ASSERT_THAT(umount(dir.c_str()), SyscallFailsWithErrno(EBUSY));
  SAFE_SYSCALL(munmap(mmap_addr, page_size));
  ASSERT_THAT(umount(dir.c_str()), SyscallSucceeds());
}

// Verifies that closing the main ptmx descriptor unlinks a devpts replica
// entry even when a single-file bind mount is attached to it so the old bind
// mount cannot shadow a subsequently reused replica index, while keeping the
// bind mount attached to the unlinked entry until the devpts mount is detached
// with MNT_DETACH.
TEST_F(MountTest, DevPtsReplicaBindMountPreservedUntilDetach) {
  ASSERT_SUCCESS(MakeDir("dev"));
  const std::string dev_dir = TestPath("dev");
  ASSERT_THAT(mount("tmpfs", dev_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_dev = fit::defer([&] { umount2(dev_dir.c_str(), MNT_DETACH); });

  ASSERT_SUCCESS(MakeDir("dev/pts"));
  const std::string pts_dir = TestPath("dev/pts");
  ASSERT_THAT(mount("devpts", pts_dir.c_str(), "devpts", 0, "newinstance,ptmxmode=0666"),
              SyscallSucceeds());
  auto cleanup_pts = fit::defer([&] { umount2(pts_dir.c_str(), MNT_DETACH); });

  const std::string backing_path = TestPath("dev/backing");
  {
    fbl::unique_fd backing_fd = MakeFile("dev/backing");
    ASSERT_THAT(backing_fd.get(), SyscallSucceeds());
  }
  struct stat backing_st = {};
  ASSERT_THAT(stat(backing_path.c_str(), &backing_st), SyscallSucceeds());

  fbl::unique_fd ptmx(open((pts_dir + "/ptmx").c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(ptmx.get(), SyscallSucceeds());
  int pty_id = -1;
  ASSERT_THAT(ioctl(ptmx.get(), TIOCGPTN, &pty_id), SyscallSucceeds());
  const std::string replica_path = pts_dir + "/" + std::to_string(pty_id);

  ASSERT_THAT(mount(backing_path.c_str(), replica_path.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());

  const std::string deleted_path = replica_path + "\\040(deleted)";
  auto expect_mountinfo_replica = [&](bool expected) {
    auto mounts = test_helper::ReadMountInfo();
    ASSERT_THAT(mounts, SyscallResultIsOk());
    bool found_exact = false;
    bool found_deleted = false;
    for (const auto &entry : mounts.value()) {
      if (entry.mount_point == replica_path) {
        found_exact = true;
      }
      if (entry.mount_point == deleted_path) {
        found_deleted = true;
      }
    }
    EXPECT_EQ(found_exact, expected);
    // On Linux, /proc/<pid>/mountinfo omits the "(deleted)" suffix even after
    // the underlying devpts entry is unlinked.
    EXPECT_FALSE(found_deleted);
  };

  struct stat mounted_st = {};
  ASSERT_THAT(stat(replica_path.c_str(), &mounted_st), SyscallSucceeds());
  EXPECT_TRUE(S_ISREG(mounted_st.st_mode));
  EXPECT_EQ(mounted_st.st_dev, backing_st.st_dev);
  EXPECT_EQ(mounted_st.st_ino, backing_st.st_ino);
  ASSERT_NO_FATAL_FAILURE(expect_mountinfo_replica(true));

  ptmx.reset();

  struct stat after_close_st = {};
  EXPECT_THAT(stat(replica_path.c_str(), &after_close_st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(umount2(replica_path.c_str(), 0), SyscallFailsWithErrno(ENOENT));

  {
    fbl::unique_fd reused_ptmx(open((pts_dir + "/ptmx").c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(reused_ptmx.get(), SyscallSucceeds());
    int reused_id = -1;
    ASSERT_THAT(ioctl(reused_ptmx.get(), TIOCGPTN, &reused_id), SyscallSucceeds());
    EXPECT_EQ(reused_id, pty_id);
    struct stat reused_st = {};
    ASSERT_THAT(stat(replica_path.c_str(), &reused_st), SyscallSucceeds());
    EXPECT_TRUE(S_ISCHR(reused_st.st_mode));
  }
  EXPECT_THAT(stat(replica_path.c_str(), &after_close_st), SyscallFailsWithErrno(ENOENT));

  ASSERT_NO_FATAL_FAILURE(expect_mountinfo_replica(true));
  EXPECT_THAT(umount2(pts_dir.c_str(), 0), SyscallFailsWithErrno(EBUSY));
  ASSERT_THAT(umount2(pts_dir.c_str(), MNT_DETACH), SyscallSucceeds());
  cleanup_pts.cancel();
  ASSERT_NO_FATAL_FAILURE(expect_mountinfo_replica(false));
}

// Verifies that after the main ptmx descriptor closes, reopening a single-file
// bind mount or O_PATH handle of /dev/pts/<id> fails with EIO (while an
// existing replica descriptor keeps the terminal alive, after it closes, and
// after a new ptmx reuses the same PTY index), and TIOCSCTTY on an existing
// replica descriptor fails with EIO.
TEST_F(MountTest, DevPtsBindMountedReplicaRejectsOpenAndTiocscttyAfterPtmxClose) {
  ASSERT_SUCCESS(MakeDir("dev"));
  const std::string dev_dir = TestPath("dev");
  ASSERT_THAT(mount("tmpfs", dev_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_dev = fit::defer([&] { umount2(dev_dir.c_str(), MNT_DETACH); });

  ASSERT_SUCCESS(MakeDir("dev/pts"));
  const std::string pts_dir = TestPath("dev/pts");
  ASSERT_THAT(mount("devpts", pts_dir.c_str(), "devpts", 0, "newinstance,ptmxmode=0666"),
              SyscallSucceeds());
  auto cleanup_pts = fit::defer([&] { umount2(pts_dir.c_str(), MNT_DETACH); });

  const std::string bound_path = TestPath("dev/bound_replica");
  {
    fbl::unique_fd target_fd = MakeFile("dev/bound_replica");
    ASSERT_THAT(target_fd.get(), SyscallSucceeds());
  }

  fbl::unique_fd ptmx(open((pts_dir + "/ptmx").c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(ptmx.get(), SyscallSucceeds());
  int unlock = 0;
  ASSERT_THAT(ioctl(ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
  int pty_id = -1;
  ASSERT_THAT(ioctl(ptmx.get(), TIOCGPTN, &pty_id), SyscallSucceeds());
  const std::string replica_path = pts_dir + "/" + std::to_string(pty_id);

  ASSERT_THAT(mount(replica_path.c_str(), bound_path.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  auto cleanup_bind = fit::defer([&] { umount2(bound_path.c_str(), MNT_DETACH); });

  fbl::unique_fd replica_fd(open(replica_path.c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(replica_fd.get(), SyscallSucceeds());
  fbl::unique_fd replica_path_fd(open(replica_path.c_str(), O_PATH | O_NOCTTY));
  ASSERT_THAT(replica_path_fd.get(), SyscallSucceeds());
  const std::string reopen_opath = "/proc/self/fd/" + std::to_string(replica_path_fd.get());
  {
    fbl::unique_fd bound_open(open(bound_path.c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(bound_open.get(), SyscallSucceeds());
    fbl::unique_fd opath_open(open(reopen_opath.c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(opath_open.get(), SyscallSucceeds());
  }

  ptmx.reset();

  {
    fbl::unique_fd post_close_fd(open(bound_path.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(post_close_fd.get(), SyscallFailsWithErrno(EIO));
  }
  // Both session leaders and non-leaders must fail with EIO when attaching a
  // closed terminal via TIOCSCTTY.
  for (bool become_session_leader : {true, false}) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      if (become_session_leader) {
        ASSERT_THAT(setsid(), SyscallSucceeds());
      }
      EXPECT_THAT(ioctl(replica_fd.get(), TIOCSCTTY, 0), SyscallFailsWithErrno(EIO));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  replica_fd.reset();
  {
    fbl::unique_fd post_close_fd(open(bound_path.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(post_close_fd.get(), SyscallFailsWithErrno(EIO));
  }

  {
    fbl::unique_fd reused_ptmx(open((pts_dir + "/ptmx").c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(reused_ptmx.get(), SyscallSucceeds());
    ASSERT_THAT(ioctl(reused_ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
    int reused_id = -1;
    ASSERT_THAT(ioctl(reused_ptmx.get(), TIOCGPTN, &reused_id), SyscallSucceeds());
    ASSERT_EQ(reused_id, pty_id);

    fbl::unique_fd stale_bound_fd(open(bound_path.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(stale_bound_fd.get(), SyscallFailsWithErrno(EIO));
    fbl::unique_fd stale_opath_fd(open(reopen_opath.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(stale_opath_fd.get(), SyscallFailsWithErrno(EIO));
    fbl::unique_fd fresh_replica_fd(open(replica_path.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(fresh_replica_fd.get(), SyscallSucceeds());
  }
}

TEST_F(MountTest, DevPtsUnmountWithOpenPtmx) {
  ASSERT_SUCCESS(MakeDir("dev"));
  auto dev_dir = TestPath("dev");
  ASSERT_THAT(mount("tmpfs", dev_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_dev = fit::defer([&] { umount2(dev_dir.c_str(), MNT_DETACH); });
  ASSERT_SUCCESS(MakeDir("dev/pts"));
  auto pts_dir = TestPath("dev/pts");
  ASSERT_THAT(mount("devpts", pts_dir.c_str(), "devpts", 0, "newinstance,ptmxmode=0666"),
              SyscallSucceeds());

  // Opening `dev/pts/ptmx` directly reuses its `devpts` mount for `TIOCGPTPEER` and pins it
  // until closed.
  fbl::unique_fd direct_ptmx(open((pts_dir + "/ptmx").c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(direct_ptmx.get(), SyscallSucceeds());
  int unlock = 0;
  ASSERT_THAT(ioctl(direct_ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
  fbl::unique_fd direct_peer(ioctl(direct_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
  ASSERT_THAT(direct_peer.get(), SyscallSucceeds());
  EXPECT_THAT(umount2(pts_dir.c_str(), 0), SyscallFailsWithErrno(EBUSY));
  direct_peer.reset();
  EXPECT_THAT(umount2(pts_dir.c_str(), 0), SyscallFailsWithErrno(EBUSY));
  direct_ptmx.reset();

  // Bind-mounting `dev/pts/ptmx` onto itself escapes the file bind mount and reuses the enclosing
  // `devpts` mount at `TIOCGPTPEER` time.
  {
    const std::string direct_ptmx_path = pts_dir + "/ptmx";
    ASSERT_THAT(
        mount(direct_ptmx_path.c_str(), direct_ptmx_path.c_str(), nullptr, MS_BIND, nullptr),
        SyscallSucceeds());
    auto cleanup_self_bind = fit::defer([&] { umount2(direct_ptmx_path.c_str(), MNT_DETACH); });
    fbl::unique_fd self_bind_ptmx(open(direct_ptmx_path.c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(self_bind_ptmx.get(), SyscallSucceeds());
    ASSERT_THAT(ioctl(self_bind_ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
    fbl::unique_fd self_bind_peer(ioctl(self_bind_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
    ASSERT_THAT(self_bind_peer.get(), SyscallSucceeds());
    self_bind_peer.reset();
    self_bind_ptmx.reset();
    ASSERT_THAT(umount2(direct_ptmx_path.c_str(), 0), SyscallSucceeds());
    cleanup_self_bind.cancel();
  }

  // Bind-mounting `dev/pts/ptmx` onto `dev/bind_ptmx` neither pins `dev/pts` nor reuses the file
  // bind mount at `TIOCGPTPEER` time.
  auto bind_ptmx_path = TestPath("dev/bind_ptmx");
  {
    fbl::unique_fd placeholder = MakeFile("dev/bind_ptmx");
    ASSERT_THAT(placeholder.get(), SyscallSucceeds());
  }
  ASSERT_THAT(mount((pts_dir + "/ptmx").c_str(), bind_ptmx_path.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  auto cleanup_bind = fit::defer([&] { umount2(bind_ptmx_path.c_str(), MNT_DETACH); });
  fbl::unique_fd bind_ptmx(open(bind_ptmx_path.c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(bind_ptmx.get(), SyscallSucceeds());
  ASSERT_THAT(ioctl(bind_ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
  fbl::unique_fd bind_peer(ioctl(bind_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
  ASSERT_THAT(bind_peer.get(), SyscallSucceeds());
  bind_peer.reset();
  ASSERT_THAT(umount2(pts_dir.c_str(), 0), SyscallSucceeds());
  {
    fbl::unique_fd unexpected_peer(ioctl(bind_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
    EXPECT_THAT(unexpected_peer.get(), SyscallFailsWithErrno(ENODEV));
  }
  bind_ptmx.reset();
  ASSERT_THAT(umount2(bind_ptmx_path.c_str(), 0), SyscallSucceeds());
  cleanup_bind.cancel();

  // Opening a sibling `dev/ptmx` character device (major 5, minor 2) does not pin `dev/pts`,
  // though an open peer replica FD obtained via `TIOCGPTPEER` does. Once the peer is closed,
  // `dev/pts` unmounts cleanly and subsequent `TIOCGPTPEER` fails with `ENODEV` even if a fresh
  // `devpts` instance is mounted at `dev/pts`.
  ASSERT_THAT(mount("devpts", pts_dir.c_str(), "devpts", 0, "newinstance,ptmxmode=0666"),
              SyscallSucceeds());
  auto ptmx_path = TestPath("dev/ptmx");
  ASSERT_THAT(mknod(ptmx_path.c_str(), S_IFCHR | 0666, makedev(5, 2)), SyscallSucceeds());
  fbl::unique_fd sibling_ptmx(open(ptmx_path.c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(sibling_ptmx.get(), SyscallSucceeds());

  ASSERT_THAT(ioctl(sibling_ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
  fbl::unique_fd peer_fd(ioctl(sibling_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
  ASSERT_THAT(peer_fd.get(), SyscallSucceeds());
  EXPECT_THAT(umount2(pts_dir.c_str(), 0), SyscallFailsWithErrno(EBUSY));

  peer_fd.reset();
  ASSERT_THAT(umount2(pts_dir.c_str(), 0), SyscallSucceeds());
  {
    fbl::unique_fd unexpected_peer(ioctl(sibling_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
    EXPECT_THAT(unexpected_peer.get(), SyscallFailsWithErrno(ENODEV));
  }

  ASSERT_THAT(mount("devpts", pts_dir.c_str(), "devpts", 0, "newinstance,ptmxmode=0666"),
              SyscallSucceeds());
  {
    fbl::unique_fd unexpected_peer(ioctl(sibling_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
    EXPECT_THAT(unexpected_peer.get(), SyscallFailsWithErrno(ENODEV));
  }
  ASSERT_THAT(umount2(pts_dir.c_str(), 0), SyscallSucceeds());

  sibling_ptmx.reset();
  ASSERT_THAT(umount2(dev_dir.c_str(), 0), SyscallSucceeds());
  cleanup_dev.cancel();
}

TEST_F(MountTest, DevPtsPeerLookupSemantics) {
  ASSERT_SUCCESS(MakeDir("dev"));
  auto dev_dir = TestPath("dev");
  ASSERT_THAT(mount("tmpfs", dev_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_dev = fit::defer([&] { umount2(dev_dir.c_str(), MNT_DETACH); });
  ASSERT_SUCCESS(MakeDir("dev/pts"));
  auto pts_dir = TestPath("dev/pts");
  ASSERT_THAT(mount("devpts", pts_dir.c_str(), "devpts", 0, "newinstance,ptmxmode=0666,mode=0666"),
              SyscallSucceeds());
  auto ptmx_path = TestPath("dev/ptmx");
  ASSERT_THAT(mknod(ptmx_path.c_str(), S_IFCHR | 0666, makedev(5, 2)), SyscallSucceeds());

  fbl::unique_fd sibling_ptmx(open(ptmx_path.c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(sibling_ptmx.get(), SyscallSucceeds());
  int unlock = 0;
  ASSERT_THAT(ioctl(sibling_ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());

  // `TIOCGPTPEER` does not require search permission on the parent directory of `ptmx`.
  {
    fbl::unique_fd dev_fd(open(dev_dir.c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(dev_fd.get(), SyscallSucceeds());
    ASSERT_THAT(chmod(dev_dir.c_str(), 0000), SyscallSucceeds());
    auto restore_mode = fit::defer([&] { chmod(dev_dir.c_str(), 0755); });
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(65534, 65534));
      EXPECT_THAT(faccessat(dev_fd.get(), "pts", X_OK, 0), SyscallFailsWithErrno(EACCES));
      fbl::unique_fd peer(ioctl(sibling_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
      ASSERT_THAT(peer.get(), SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  // Opening a single-file bind mount of a non-`devpts` `/dev/ptmx` node fails with `ENOENT` even
  // when a sibling `pts` mount exists next to the bind target.
  {
    ASSERT_SUCCESS(MakeDir("file_bind_target"));
    ASSERT_SUCCESS(MakeDir("file_bind_target/pts"));
    auto target_pts = TestPath("file_bind_target/pts");
    ASSERT_THAT(mount(pts_dir.c_str(), target_pts.c_str(), nullptr, MS_BIND, nullptr),
                SyscallSucceeds());
    auto cleanup_target_pts = fit::defer([&] { umount2(target_pts.c_str(), MNT_DETACH); });
    auto file_bind = TestPath("file_bind_target/ptmx");
    {
      fbl::unique_fd placeholder = MakeFile("file_bind_target/ptmx");
      ASSERT_THAT(placeholder.get(), SyscallSucceeds());
    }
    ASSERT_THAT(mount(ptmx_path.c_str(), file_bind.c_str(), nullptr, MS_BIND, nullptr),
                SyscallSucceeds());
    auto cleanup_file_bind = fit::defer([&] { umount2(file_bind.c_str(), MNT_DETACH); });
    fbl::unique_fd bind_ptmx_open(open(file_bind.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(bind_ptmx_open.get(), SyscallFailsWithErrno(ENOENT));
    ASSERT_THAT(umount2(file_bind.c_str(), MNT_DETACH), SyscallSucceeds());
    cleanup_file_bind.cancel();
    ASSERT_THAT(umount2(target_pts.c_str(), MNT_DETACH), SyscallSucceeds());
    cleanup_target_pts.cancel();
  }

  // Renaming a directory holding `ptmx` and `pts` outside a directory bind mount's root prevents
  // `TIOCGPTPEER` from escaping the bind root and returns `ENOENT`.
  {
    ASSERT_SUCCESS(MakeDir("dev/sub"));
    ASSERT_SUCCESS(MakeDir("dev/sub/box"));
    ASSERT_THAT(mknod(TestPath("dev/sub/box/ptmx").c_str(), S_IFCHR | 0666, makedev(5, 2)),
                SyscallSucceeds());
    ASSERT_SUCCESS(MakeDir("dev/sub/box/pts"));
    auto box_pts = TestPath("dev/sub/box/pts");
    ASSERT_THAT(mount(pts_dir.c_str(), box_pts.c_str(), nullptr, MS_BIND, nullptr),
                SyscallSucceeds());
    auto cleanup_box_pts = fit::defer([&] {
      umount2(TestPath("dev/sub/box/pts").c_str(), MNT_DETACH);
      umount2(TestPath("dev/escaped_box/pts").c_str(), MNT_DETACH);
    });
    ASSERT_SUCCESS(MakeDir("dev/bind_sub"));
    auto bind_sub = TestPath("dev/bind_sub");
    ASSERT_THAT(
        mount(TestPath("dev/sub").c_str(), bind_sub.c_str(), nullptr, MS_BIND | MS_REC, nullptr),
        SyscallSucceeds());
    auto cleanup_bind_sub = fit::defer([&] { umount2(bind_sub.c_str(), MNT_DETACH); });
    fbl::unique_fd bound_ptmx(open((bind_sub + "/box/ptmx").c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(bound_ptmx.get(), SyscallSucceeds());
    ASSERT_THAT(ioctl(bound_ptmx.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
    {
      fbl::unique_fd peer(ioctl(bound_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
      ASSERT_THAT(peer.get(), SyscallSucceeds());
    }
    ASSERT_THAT(rename(TestPath("dev/sub/box").c_str(), TestPath("dev/escaped_box").c_str()),
                SyscallSucceeds());
    fbl::unique_fd unexpected_peer(ioctl(bound_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
    EXPECT_THAT(unexpected_peer.get(), SyscallFailsWithErrno(ENOENT));
    ASSERT_THAT(umount2(bind_sub.c_str(), MNT_DETACH), SyscallSucceeds());
    cleanup_bind_sub.cancel();
    ASSERT_THAT(umount2(TestPath("dev/escaped_box/pts").c_str(), MNT_DETACH), SyscallSucceeds());
    cleanup_box_pts.cancel();
  }

  // Move the same `devpts` superblock to `dev/real_pts` and remove `dev/pts`.
  ASSERT_SUCCESS(MakeDir("dev/real_pts"));
  auto real_pts_dir = TestPath("dev/real_pts");
  ASSERT_THAT(mount(pts_dir.c_str(), real_pts_dir.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  ASSERT_THAT(umount2(pts_dir.c_str(), 0), SyscallSucceeds());
  ASSERT_THAT(rmdir(pts_dir.c_str()), SyscallSucceeds());

  auto expect_ptmx_fails = [&](const char *label, int expected_errno) {
    SCOPED_TRACE(label);
    fbl::unique_fd unexpected_peer(ioctl(sibling_ptmx.get(), TIOCGPTPEER, O_RDWR | O_NOCTTY));
    EXPECT_THAT(unexpected_peer.get(), SyscallFailsWithErrno(expected_errno));
    fbl::unique_fd failed_open(open(ptmx_path.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(failed_open.get(), SyscallFailsWithErrno(expected_errno));
  };

  // Missing sibling `pts` returns `ENOENT`.
  expect_ptmx_fails("missing pts", ENOENT);

  // Unmounted sibling directory `pts` is rejected with `ENODEV`.
  ASSERT_SUCCESS(MakeDir("dev/pts"));
  expect_ptmx_fails("unmounted pts dir", ENODEV);
  ASSERT_THAT(rmdir(pts_dir.c_str()), SyscallSucceeds());

  // Symlink sibling `pts` pointing to the same `devpts` mount is not followed and returns `ENODEV`.
  ASSERT_THAT(symlink("real_pts", pts_dir.c_str()), SyscallSucceeds());
  expect_ptmx_fails("symlink pts", ENODEV);

  ASSERT_THAT(unlink(pts_dir.c_str()), SyscallSucceeds());

  // Non-root single-file `devpts` bind mount at `pts` is rejected with `ENODEV`.
  {
    fbl::unique_fd placeholder = MakeFile("dev/pts");
    ASSERT_THAT(placeholder.get(), SyscallSucceeds());
  }
  ASSERT_THAT(mount((real_pts_dir + "/ptmx").c_str(), pts_dir.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  auto cleanup_file_pts = fit::defer([&] { umount2(pts_dir.c_str(), MNT_DETACH); });
  expect_ptmx_fails("non-root file bind mount at pts", ENODEV);
  ASSERT_THAT(umount2(pts_dir.c_str(), 0), SyscallSucceeds());
  cleanup_file_pts.cancel();
  ASSERT_THAT(unlink(pts_dir.c_str()), SyscallSucceeds());
  ASSERT_THAT(umount2(real_pts_dir.c_str(), 0), SyscallSucceeds());
  sibling_ptmx.reset();
  ASSERT_THAT(umount2(dev_dir.c_str(), 0), SyscallSucceeds());
  cleanup_dev.cancel();
}

TEST_F(MountTest, PropagatedUnmountFailsWhenPeerBusy) {
  ASSERT_SUCCESS(MakeDir("peer_a"));
  ASSERT_SUCCESS(MakeDir("peer_b"));
  ASSERT_SUCCESS(MakeDir("peer_c"));
  ASSERT_SUCCESS(MakeDir("slave_d"));
  ASSERT_THAT(mount("tmpfs", TestPath("peer_a").c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_mounts = fit::defer([&] {
    umount2(TestPath("slave_d").c_str(), MNT_DETACH);
    umount2(TestPath("peer_c").c_str(), MNT_DETACH);
    umount2(TestPath("peer_b").c_str(), MNT_DETACH);
    umount2(TestPath("peer_a").c_str(), MNT_DETACH);
  });
  ASSERT_SUCCESS(Mount(nullptr, "peer_a", MS_SHARED));
  ASSERT_SUCCESS(Mount("peer_a", "peer_b", MS_BIND));
  ASSERT_SUCCESS(Mount("peer_a", "peer_c", MS_BIND));
  ASSERT_SUCCESS(Mount("peer_a", "slave_d", MS_BIND));
  ASSERT_SUCCESS(Mount(nullptr, "slave_d", MS_SLAVE));

  ASSERT_SUCCESS(MakeDir("peer_a/sub"));
  auto expect_all_mounted = [&](bool expected) {
    for (const char *path : {"peer_a/sub", "peer_b/sub", "peer_c/sub", "slave_d/sub"}) {
      EXPECT_EQ(test_helper::ReadMountInfoLine(TestPath(path)).has_value(), expected) << path;
    }
  };

  ASSERT_THAT(mount("tmpfs", TestPath("peer_a/sub").c_str(), "tmpfs", 0, nullptr),
              SyscallSucceeds());
  expect_all_mounted(true);

  // Hold an open file on one peer while others stay idle, testing peers and the downstream mount
  // in turn so rollback of already-sealed peers is exercised regardless of iteration order.
  fbl::unique_fd peer_b_file = MakeFile("peer_b/sub/file");
  ASSERT_THAT(peer_b_file.get(), SyscallSucceeds());

  EXPECT_THAT(Unmount("peer_a/sub", 0), SyscallFailsWithErrno(EBUSY));
  expect_all_mounted(true);
  EXPECT_TRUE(FileExists("peer_a/sub/file"));
  EXPECT_TRUE(FileExists("peer_b/sub/file"));
  EXPECT_TRUE(FileExists("peer_c/sub/file"));
  EXPECT_TRUE(FileExists("slave_d/sub/file"));

  // Verify idle `peer_c/sub` was rolled back and remains accessible, then flip which peer is busy.
  fbl::unique_fd peer_c_file(open(TestPath("peer_c/sub/file").c_str(), O_RDONLY));
  ASSERT_THAT(peer_c_file.get(), SyscallSucceeds());

  peer_b_file.reset();
  EXPECT_THAT(Unmount("peer_a/sub", 0), SyscallFailsWithErrno(EBUSY));
  expect_all_mounted(true);

  // A busy downstream mount also blocks non-lazy unmount and rolls back peers.
  fbl::unique_fd slave_d_file(open(TestPath("slave_d/sub/file").c_str(), O_RDONLY));
  ASSERT_THAT(slave_d_file.get(), SyscallSucceeds());
  peer_c_file.reset();
  EXPECT_THAT(Unmount("peer_a/sub", 0), SyscallFailsWithErrno(EBUSY));
  expect_all_mounted(true);

  fbl::unique_fd reopened_b(open(TestPath("peer_b/sub/file").c_str(), O_RDONLY));
  ASSERT_THAT(reopened_b.get(), SyscallSucceeds());
  reopened_b.reset();

  slave_d_file.reset();
  ASSERT_SUCCESS(Unmount("peer_a/sub", 0));
  expect_all_mounted(false);

  // `MNT_DETACH` detaches all peers and downstream mounts even while peer files remain open.
  ASSERT_THAT(mount("tmpfs", TestPath("peer_a/sub").c_str(), "tmpfs", 0, nullptr),
              SyscallSucceeds());
  fbl::unique_fd detached_peer_file = MakeFile("peer_b/sub/file");
  ASSERT_THAT(detached_peer_file.get(), SyscallSucceeds());
  fbl::unique_fd detached_slave_file(open(TestPath("slave_d/sub/file").c_str(), O_RDONLY));
  ASSERT_THAT(detached_slave_file.get(), SyscallSucceeds());

  ASSERT_SUCCESS(Unmount("peer_a/sub", MNT_DETACH));
  expect_all_mounted(false);
}

TEST_F(MountTest, ConcurrentUnmountAndMountInfo) {
  ASSERT_SUCCESS(MakeDir("mountinfo_race"));
  auto dir = TestPath("mountinfo_race");
  auto cleanup_dir = fit::defer([&] { umount2(dir.c_str(), MNT_DETACH); });

  std::latch ready(1);
  std::atomic<bool> stop{false};
  std::atomic<size_t> read_count{0};
  std::atomic<int> read_errno{0};
  std::thread reader([&] {
    ready.count_down();
    while (!stop.load(std::memory_order_relaxed)) {
      auto read_proc_file = [](const char *path, std::string *out) -> int {
        fbl::unique_fd fd(open(path, O_RDONLY));
        if (!fd.is_valid()) {
          return errno != 0 ? errno : EIO;
        }
        if (!files::ReadFileDescriptorToString(fd.get(), out)) {
          return errno != 0 ? errno : EIO;
        }
        return out->empty() ? EIO : 0;
      };
      std::string mountinfo;
      std::string mounts;
      int err = read_proc_file("/proc/self/mountinfo", &mountinfo);
      if (err == 0) {
        err = read_proc_file("/proc/self/mounts", &mounts);
      }
      if (err != 0) {
        read_errno.store(err, std::memory_order_relaxed);
      }
      read_count.fetch_add(1, std::memory_order_relaxed);
    }
  });
  auto join_reader = fit::defer([&] {
    stop.store(true, std::memory_order_relaxed);
    reader.join();
  });

  ready.wait();

  // Reading `/proc/self/mountinfo` or `/proc/self/mounts` must never pin mounts or cause `EBUSY`.
  for (int i = 0; i < 50 || read_count.load(std::memory_order_relaxed) == 0; ++i) {
    ASSERT_THAT(mount("tmpfs", dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    ASSERT_THAT(umount2(dir.c_str(), 0), SyscallSucceeds());
    if (i >= 50) {
      std::this_thread::yield();
    }
  }

  join_reader.call();
  int err = read_errno.load(std::memory_order_relaxed);
  EXPECT_EQ(err, 0) << "procfs read failed: " << strerror(err);
}

TEST_F(MountTest, ConcurrentUnmountAndPathOps) {
  ASSERT_SUCCESS(MakeDir("path_race"));
  auto dir = TestPath("path_race");
  auto mounted_subdir = dir + "/mounted";
  auto cleanup_dir = fit::defer([&] { umount2(dir.c_str(), MNT_DETACH); });

  for (int iter = 0; iter < 15; ++iter) {
    ASSERT_THAT(mount("tmpfs", dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    ASSERT_THAT(mkdir(mounted_subdir.c_str(), 0755), SyscallSucceeds());
    fbl::unique_fd seed(open((mounted_subdir + "/seed").c_str(), O_CREAT | O_RDWR, 0644));
    ASSERT_THAT(seed.get(), SyscallSucceeds());
    seed.reset();

    std::latch ready(2);
    std::atomic<bool> stop{false};
    std::atomic<size_t> op_count{0};
    std::atomic<int> unexpected_errno{0};
    auto worker_fn = [&](int id) {
      std::string seed_path = mounted_subdir + "/seed";
      std::string file_path = mounted_subdir + "/f" + std::to_string(id);
      std::string sub_path = mounted_subdir + "/d" + std::to_string(id);
      ready.count_down();
      while (!stop.load(std::memory_order_relaxed)) {
        struct stat st;
        if (stat(seed_path.c_str(), &st) != 0 && errno != ENOENT) {
          unexpected_errno.store(errno, std::memory_order_relaxed);
        }
        int fd = open(file_path.c_str(), O_CREAT | O_RDWR, 0644);
        if (fd >= 0) {
          close(fd);
          if (unlink(file_path.c_str()) != 0 && errno != ENOENT) {
            unexpected_errno.store(errno, std::memory_order_relaxed);
          }
        } else if (errno != ENOENT) {
          unexpected_errno.store(errno, std::memory_order_relaxed);
        }
        if (mkdir(sub_path.c_str(), 0755) == 0) {
          if (rmdir(sub_path.c_str()) != 0 && errno != ENOENT) {
            unexpected_errno.store(errno, std::memory_order_relaxed);
          }
        } else if (errno != ENOENT) {
          unexpected_errno.store(errno, std::memory_order_relaxed);
        }
        op_count.fetch_add(1, std::memory_order_relaxed);
      }
    };

    std::thread w0(worker_fn, 0);
    std::thread w1(worker_fn, 1);
    auto join_workers = fit::defer([&] {
      stop.store(true, std::memory_order_relaxed);
      w0.join();
      w1.join();
    });

    ready.wait();
    while (op_count.load(std::memory_order_relaxed) == 0) {
      std::this_thread::yield();
    }

    // Hammer `umount2(dir, 0)` concurrently with active lookups, opens, creates, and unlinks.
    bool unmounted = false;
    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(15);
    while (std::chrono::steady_clock::now() < deadline) {
      int rc = umount2(dir.c_str(), 0);
      if (rc == 0) {
        unmounted = true;
        break;
      }
      ASSERT_THAT(rc, SyscallFailsWithErrno(EBUSY));
    }

    join_workers.call();

    EXPECT_EQ(unexpected_errno.load(std::memory_order_relaxed), 0)
        << "unexpected errno: " << strerror(unexpected_errno.load(std::memory_order_relaxed));
    if (!unmounted) {
      ASSERT_THAT(umount2(dir.c_str(), 0), SyscallSucceeds());
    }
    EXPECT_THAT(access(mounted_subdir.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  }
}

TEST_F(MountTest, NoDev) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", MS_NODEV, nullptr), SyscallSucceeds());
  auto path = TestPath("a/foo");
  ASSERT_THAT(mknod(path.c_str(), S_IFCHR | 0777, makedev(1, 3)), SyscallSucceeds());
  ASSERT_THAT(open(path.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  ASSERT_THAT(umount(dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, CannotExecFromNoexecMount) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", MS_NOEXEC, nullptr), SyscallSucceeds());

  auto path = dir + "/exe";
  // Copy /proc/self/exe to the new mount.
  std::string self_exe_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/exe", &self_exe_contents));
  ASSERT_TRUE(files::WriteFile(path, self_exe_contents));
  ASSERT_THAT(chmod(path.c_str(), 0755), SyscallSucceeds());

  // We should still be able to open the file for reading.
  ASSERT_THAT(fbl::unique_fd(open(path.c_str(), O_RDONLY)).get(), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&path] {
    char *const argv[] = {const_cast<char *>(path.c_str()), nullptr};
    EXPECT_THAT(execve(path.c_str(), argv, nullptr), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(umount(dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, CannotExecScriptFromNoexecMount) {
  ASSERT_SUCCESS(MakeDir("noexec_mount"));
  auto noexec_dir = TestPath("noexec_mount");
  ASSERT_THAT(mount(nullptr, noexec_dir.c_str(), "tmpfs", MS_NOEXEC, nullptr), SyscallSucceeds());

  const std::string exit_zero_path = test_helper::GetTestResourcePath("exit_zero");
  std::string exit_zero_content;
  ASSERT_TRUE(files::ReadFileToString(exit_zero_path, &exit_zero_content)) << exit_zero_path;

  // Regular interpreter on normal filesystem
  ASSERT_SUCCESS(MakeDir("exec_mount"));
  auto exec_dir = TestPath("exec_mount");
  const std::string interp_path = exec_dir + "/interpreter";
  ASSERT_TRUE(files::WriteFile(interp_path, exit_zero_content));
  ASSERT_THAT(chmod(interp_path.c_str(), 0755), SyscallSucceeds());

  // Script on noexec mount
  const std::string script_path = noexec_dir + "/script";
  ASSERT_TRUE(files::WriteFile(script_path, "#!" + interp_path + "\n"));
  ASSERT_THAT(chmod(script_path.c_str(), 0755), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    char *const argv[] = {const_cast<char *>(script_path.c_str()), nullptr};
    char *const envp[] = {nullptr};
    EXPECT_THAT(execve(script_path.c_str(), argv, envp), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(umount(noexec_dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, CannotExecScriptWithInterpFromNoexecMount) {
  ASSERT_SUCCESS(MakeDir("noexec_mount"));
  auto noexec_dir = TestPath("noexec_mount");
  ASSERT_THAT(mount(nullptr, noexec_dir.c_str(), "tmpfs", MS_NOEXEC, nullptr), SyscallSucceeds());

  const std::string exit_zero_path = test_helper::GetTestResourcePath("exit_zero");
  std::string exit_zero_content;
  ASSERT_TRUE(files::ReadFileToString(exit_zero_path, &exit_zero_content)) << exit_zero_path;

  // Interpreter on noexec mount
  const std::string interp_path = noexec_dir + "/interpreter";
  ASSERT_TRUE(files::WriteFile(interp_path, exit_zero_content));
  ASSERT_THAT(chmod(interp_path.c_str(), 0755), SyscallSucceeds());

  // Script on normal filesystem
  ASSERT_SUCCESS(MakeDir("exec_mount"));
  auto exec_dir = TestPath("exec_mount");
  const std::string script_path = exec_dir + "/script";
  ASSERT_TRUE(files::WriteFile(script_path, "#!" + interp_path + "\n"));
  ASSERT_THAT(chmod(script_path.c_str(), 0755), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    char *const argv[] = {const_cast<char *>(script_path.c_str()), nullptr};
    char *const envp[] = {nullptr};
    EXPECT_THAT(execve(script_path.c_str(), argv, envp), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(umount(noexec_dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, CannotExecElfWithPtInterpFromNoexecMount) {
  ASSERT_SUCCESS(MakeDir("noexec_mount"));
  auto noexec_dir = TestPath("noexec_mount");
  ASSERT_THAT(mount(nullptr, noexec_dir.c_str(), "tmpfs", MS_NOEXEC, nullptr), SyscallSucceeds());

  const std::string dynamic_linker_path = test_helper::GetSystemDynamicLinkerPath();
  ASSERT_FALSE(dynamic_linker_path.empty());
  std::string dynamic_linker_content;
  ASSERT_TRUE(files::ReadFileToString(dynamic_linker_path, &dynamic_linker_content))
      << dynamic_linker_path;

  // Interpreter on noexec mount at ./test_interp
  const std::string interp_path = noexec_dir + "/test_interp";
  ASSERT_TRUE(files::WriteFile(interp_path, dynamic_linker_content));
  ASSERT_THAT(chmod(interp_path.c_str(), 0755), SyscallSucceeds());

  const std::string custom_pt_interp_child =
      files::AbsolutePath(test_helper::GetTestResourcePath("custom_pt_interp_child"));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(chdir(noexec_dir.c_str()));
    char *const argv[] = {const_cast<char *>(custom_pt_interp_child.c_str()), nullptr};
    char *const envp[] = {nullptr};
    EXPECT_THAT(execve(custom_pt_interp_child.c_str(), argv, envp), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(umount(noexec_dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, UmountIsNotRecursive) {
  // Test that by itself, umount should not umount nested mounts.
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_SUCCESS(MakeDir("a/b"));
  auto nested_dir = TestPath("a/b");
  ASSERT_THAT(mount(nullptr, nested_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  EXPECT_THAT(umount(dir.c_str()), SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(umount(nested_dir.c_str()), SyscallSucceeds());
  EXPECT_THAT(umount(dir.c_str()), SyscallSucceeds());
}

TEST_F(MountTest, UmountWithMntAttachIsRecursive) {
  // Test that when umount is called with `MNT_DETACH` it will umount nested
  // mounts and remove them from /proc/self/mountinfo.
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_SUCCESS(MakeDir("a/b"));
  auto nested_dir = TestPath("a/b");
  ASSERT_THAT(mount(nullptr, nested_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

  // Verify both dir and nested_dir appear in /proc/self/mountinfo before unmounting.
  EXPECT_TRUE(test_helper::ReadMountInfoLine(dir).has_value());
  EXPECT_TRUE(test_helper::ReadMountInfoLine(nested_dir).has_value());

  EXPECT_THAT(umount2(dir.c_str(), MNT_DETACH), SyscallSucceeds());

  // Verify both dir and nested_dir are removed from /proc/self/mountinfo after MNT_DETACH.
  EXPECT_FALSE(test_helper::ReadMountInfoLine(dir).has_value());
  EXPECT_FALSE(test_helper::ReadMountInfoLine(nested_dir).has_value());
}

TEST_F(MountTest, BasicRemotefsMount) {
  // Basic remotefs mounting of a `/data/basic` container namespace subdirectory.
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.BasicRemotefsMount cannot be run on Linux, skipping.";
  }

  // Validate that `/data/basic` is correctly mounted and serviced by creating a file through one
  // mount, unmounting it, and opening it via a second mount of the same subdirectory.
  ASSERT_SUCCESS(MakeDir("first_target"));
  auto first_target_dir = TestPath("first_target");
  auto first_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      "/data/basic", first_target_dir, "remotefs", MS_SYNCHRONOUS, nullptr));

  ASSERT_SUCCESS(MakeDir("second_target"));
  auto second_target_dir = TestPath("second_target");
  auto new_file = first_target_dir + "/foo.txt";
  auto previously_created_file = second_target_dir + "/foo.txt";
  unlink(new_file.c_str());

  // Create a file in the first mounted directory, then unmount before mounting the second.
  auto new_fd =
      fbl::unique_fd(open(new_file.c_str(), O_CREAT | O_EXCL | O_RDWR, S_IRUSR | S_IWUSR));
  ASSERT_TRUE(new_fd.is_valid());
  new_fd.reset();
  first_mount.Unmount();
  EXPECT_FALSE(test_helper::ReadMountInfoLine(first_target_dir).has_value());

  // Confirm that we can find, open, and remove the file via the second mount.
  auto second_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      "/data/basic", second_target_dir, "remotefs", MS_SYNCHRONOUS, nullptr));
  auto cleanup_file = fit::defer([&] { unlink(previously_created_file.c_str()); });
  auto previously_created_fd = fbl::unique_fd(open(previously_created_file.c_str(), O_RDONLY));
  ASSERT_TRUE(previously_created_fd.is_valid());
  previously_created_fd.reset();

  cleanup_file.cancel();
  ASSERT_THAT(unlink(previously_created_file.c_str()), SyscallSucceeds());
  second_mount.Unmount();
  EXPECT_FALSE(test_helper::ReadMountInfoLine(second_target_dir).has_value());
}

TEST_F(MountTest, RemotefsSubdirMount) {
  // Requested mounts of a nested path (e.g. /data/foo) with a valid namespace
  // in the ancestor path (e.g. /data) will be mounted. A read-write remotefs
  // mount transparently creates missing subdir nodes, while a read-only mount
  // requires the subdir to exist.
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsSubdirMount cannot be run on Linux, skipping.";
  }
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  auto cleanup_subdir = fit::defer([&] {
    auto cleanup_parent =
        test_helper::ScopedMount::Mount("/data/subdir_test", dir, "remotefs", 0, nullptr);
    if (cleanup_parent.is_ok()) {
      rmdir((dir + "/foo").c_str());
    }
  });
  {
    auto setup_parent =
        test_helper::ScopedMount::Mount("/data/subdir_test", dir, "remotefs", 0, nullptr);
    if (setup_parent.is_ok()) {
      rmdir((dir + "/foo").c_str());
    }
  }
  EXPECT_THAT(
      test_helper::ScopedMount::Mount("/data/subdir_test/foo", dir, "remotefs", MS_RDONLY, nullptr),
      SyscallResultIsErrno(ENOENT));
  auto rw_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("/data/subdir_test/foo", dir, "remotefs", 0, nullptr));
  rw_mount.Unmount();
  ASSERT_FALSE(test_helper::ReadMountInfoLine(dir).has_value());
  auto ro_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      "/data/subdir_test/foo", dir, "remotefs", MS_RDONLY, nullptr));
  ro_mount.Unmount();
  EXPECT_FALSE(test_helper::ReadMountInfoLine(dir).has_value());
}

TEST_F(MountTest, RemotefsInvalidPath) {
  // Remotefs should not mount if it's not provided a valid namespace path
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsInvalidPath cannot be run on Linux, skipping.";
  }
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount("/foo", dir.c_str(), "remotefs", MS_RDONLY, nullptr),
              SyscallFailsWithErrno(ENOENT));
}

TEST_F(MountTest, RemotefsRelativePath) {
  // Remotefs requires absolute paths, which correspond to a namespace entry.
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsNoPathProvided cannot be run on Linux, skipping.";
  }
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");
  ASSERT_THAT(mount(".", dir.c_str(), "remotefs", MS_RDONLY, nullptr), SyscallFailsWithErrno(2));
  ASSERT_THAT(mount("/", dir.c_str(), "remotefs", MS_RDONLY, nullptr), SyscallFailsWithErrno(2));
  ASSERT_THAT(mount("", dir.c_str(), "remotefs", MS_RDONLY, nullptr), SyscallFailsWithErrno(2));
  ASSERT_THAT(mount("/data/", dir.c_str(), "remotefs", MS_RDONLY, nullptr),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("//data", dir.c_str(), "remotefs", MS_RDONLY, nullptr),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("/data/.", dir.c_str(), "remotefs", MS_RDONLY, nullptr),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("/data/..", dir.c_str(), "remotefs", MS_RDONLY, nullptr),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("/data/../pkg", dir.c_str(), "remotefs", MS_RDONLY, nullptr),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("/data/foo/../fbe_keys", dir.c_str(), "remotefs", 0, nullptr),
              SyscallFailsWithErrno(ENOENT));
}

TEST_F(MountTest, RemotefsRestrictedNamespacePaths) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsRestrictedNamespacePaths cannot be run on Linux, skipping.";
  }
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");

  for (const char *fs_type : {"remotefs", "remote_bundle"}) {
    // Service and lifecycle capabilities cannot be mounted as directory trees.
    ASSERT_THAT(mount("/svc", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallFailsWithErrno(ENOENT));
    ASSERT_THAT(mount("/svc/fuchsia.logger.LogSink", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallFailsWithErrno(ENOENT));
    ASSERT_THAT(mount("/tmp_lifecycle", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallFailsWithErrno(ENOENT));
    ASSERT_THAT(mount("/tmp_lifecycle/sub", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallFailsWithErrno(ENOENT));

    // Bare storage roots and volume encryption key directories cannot be mounted as directory
    // trees (neither read-write nor read-only).
    for (uint32_t flags : {uint32_t{0}, uint32_t{MS_RDONLY}}) {
      ASSERT_THAT(mount("/data", dir.c_str(), fs_type, flags, nullptr),
                  SyscallFailsWithErrno(EACCES));
      ASSERT_THAT(mount("/data/fbe_keys", dir.c_str(), fs_type, flags, nullptr),
                  SyscallFailsWithErrno(EACCES));
      ASSERT_THAT(mount("/data/fbe_keys/sub", dir.c_str(), fs_type, flags, nullptr),
                  SyscallFailsWithErrno(EACCES));
      ASSERT_THAT(mount("/data/foo/fbe_keys", dir.c_str(), fs_type, flags, nullptr),
                  SyscallFailsWithErrno(EACCES));
    }
  }
}

TEST_F(MountTest, RemotefsPkgNamespacePaths) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsPkgNamespacePaths cannot be run on Linux, skipping.";
  }
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");

  // Package paths outside read-only `/pkg/data/<subdir>` mounts are denied.
  for (const char *fs_type : {"remotefs", "remote_bundle"}) {
    ASSERT_THAT(mount("/pkg", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallFailsWithErrno(EACCES));
    ASSERT_THAT(mount("/pkg/data", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallFailsWithErrno(EACCES));
    ASSERT_THAT(mount("/pkg/meta", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallFailsWithErrno(EACCES));
    ASSERT_THAT(mount("/pkg/data/system", dir.c_str(), fs_type, MS_RDONLY, nullptr),
                SyscallSucceeds());
    ASSERT_THAT(umount(dir.c_str()), SyscallSucceeds());
  }
  ASSERT_THAT(mount("/pkg/data/system", dir.c_str(), "remotefs", 0, nullptr),
              SyscallFailsWithErrno(EACCES));
}

TEST_F(MountTest, RemotevolRestrictedKeylocation) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotevolRestrictedKeylocation cannot be run on Linux, skipping.";
  }
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");

  // `remotevol` requires `keylocation=` and rejects non-canonical, disallowed, `/pkg`, bare storage
  // root, and non-`fbe_keys` paths.
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, nullptr), SyscallFailsWithErrno(EINVAL));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/svc"),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/svc/fuchsia.logger.LogSink"),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/tmp_lifecycle"),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/tmp_lifecycle/sub"),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/data/../pkg"),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/pkg"),
              SyscallFailsWithErrno(EACCES));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/pkg/data/foo"),
              SyscallFailsWithErrno(EACCES));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/data"),
              SyscallFailsWithErrno(EACCES));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/data/foo"),
              SyscallFailsWithErrno(EACCES));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/data/fbe_keys/sub"),
              SyscallFailsWithErrno(EACCES));
  ASSERT_THAT(mount("none", dir.c_str(), "remotevol", 0, "keylocation=/data/foo/fbe_keys"),
              SyscallFailsWithErrno(EACCES));
}

TEST_F(MountTest, RemotevolCasefoldDisabledByDefault) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotevolCasefoldDisabledByDefault is Starnix-specific.";
  }
  const char *mutable_storage = getenv("MUTABLE_STORAGE");
  if (mutable_storage == nullptr) {
    GTEST_SKIP() << "MUTABLE_STORAGE environment variable is not set.";
  }
  auto mount_info = test_helper::ReadMountInfoLine(mutable_storage);
  if (!mount_info.has_value() || mount_info->fs_type != "remotevol") {
    GTEST_SKIP() << mutable_storage << " is not a remotevol mount.";
  }
  test_helper::ScopedTempDir data_temp_dir(mutable_storage);
  ASSERT_FALSE(data_temp_dir.path().empty());
  EXPECT_THAT(test_helper::SetCasefold(data_temp_dir.path(), /* enable = */ true),
              SyscallResultIsErrno(EOPNOTSUPP));
}

TEST_F(MountTest, RemotefsCasefoldInvalidMountOptions) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsCasefoldInvalidMountOptions is Starnix-specific.";
  }
  auto mount_dir = TestPath("casefold_opt_mount");
  ASSERT_SUCCESS(MakeDir("casefold_opt_mount"));

  // Invalid `casefold=<value>` (rejected before namespace lookup for both `remotefs` and
  // `remotevol`) and `casefold` on non-Fxfs `/pkg` mounts fail with `EINVAL`.
  EXPECT_THAT(test_helper::ScopedMount::Mount("/data/casefold_invalid_opt", mount_dir, "remotefs",
                                              0, "casefold=1"),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMount::Mount("/svc", mount_dir, "remotefs", 0, "casefold=1"),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMount::Mount("none", mount_dir, "remotevol", 0,
                                              "keylocation=/svc,casefold=1"),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMount::Mount("/pkg/data/system", mount_dir, "remotefs", MS_RDONLY,
                                              "casefold"),
              SyscallResultIsErrno(EINVAL));
}

TEST_F(MountTest, RemotefsCasefoldDisabledByDefault) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsCasefoldDisabledByDefault is Starnix-specific.";
  }
  auto mount_dir = TestPath("casefold_opt_mount");
  auto default_mount = test_helper::ScopedMount::CreateDirAndMount(
      "/data/casefold_disabled", mount_dir, "remotefs", 0, nullptr);
  ASSERT_THAT(default_mount, SyscallResultIsOk());
  test_helper::ScopedTempDir subdir(mount_dir);
  ASSERT_FALSE(subdir.path().empty());
  EXPECT_THAT(test_helper::SetCasefold(subdir.path(), /* enable = */ true),
              SyscallResultIsErrno(EOPNOTSUPP));
}

TEST_F(MountTest, RemotefsWithoutCasefoldRejectsPreexistingCasefoldDirectory) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP()
        << "MountTest.RemotefsWithoutCasefoldRejectsPreexistingCasefoldDirectory is Starnix-specific.";
  }

  const std::string base_remote_dir = "/data/casefold_preexisting";
  auto mount_dir = TestPath("preexisting_mount");
  ASSERT_SUCCESS(MakeDir("preexisting_mount"));
  std::string work_dirname;

  // Unwinds only after inner `ScopedMount` blocks unmount `mount_dir`, so `base_remote_dir` is
  // never mounted concurrently under multiple writable `remotefs` mounts.
  auto cleanup = fit::defer([&] {
    if (work_dirname.empty()) {
      return;
    }
    auto cf_mount =
        test_helper::ScopedMount::Mount(base_remote_dir, mount_dir, "remotefs", 0, "casefold");
    if (cf_mount.is_ok()) {
      files::DeletePath(mount_dir + "/" + work_dirname, /* recursive = */ true);
    }
  });

  // Populate a `+F` directory and a normal directory via a `casefold`-enabled mount.
  {
    auto cf_mount =
        test_helper::ScopedMount::Mount(base_remote_dir, mount_dir, "remotefs", 0, "casefold");
    ASSERT_THAT(cf_mount, SyscallResultIsOk());
    std::string work_path = mount_dir + "/casefold_preexisting_XXXXXX";
    ASSERT_NE(mkdtemp(work_path.data()), nullptr) << strerror(errno);
    work_dirname = files::GetBaseName(work_path);
    ASSERT_THAT(mkdir((work_path + "/cf_dir").c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(test_helper::SetCasefold(work_path + "/cf_dir", /* enable = */ true),
                SyscallResultIsOk());
    ASSERT_TRUE(files::WriteFile(work_path + "/cf_dir/file.txt", "hello"));
    ASSERT_THAT(mkdir((work_path + "/normal_dir").c_str(), 0755), SyscallSucceeds());
  }

  std::string remote_work_dir = base_remote_dir + "/" + work_dirname;

  // Mounting the `+F` directory directly as root without `casefold` fails with `EUCLEAN`.
  EXPECT_THAT(test_helper::ScopedMount::Mount(remote_work_dir + "/cf_dir", mount_dir, "remotefs", 0,
                                              nullptr),
              SyscallResultIsErrno(EUCLEAN));

  // Mounting the parent without `casefold` succeeds for normal directories, while looking up or
  // traversing through the `+F` subdirectory fails with `EUCLEAN`.
  {
    auto default_mount =
        test_helper::ScopedMount::Mount(remote_work_dir, mount_dir, "remotefs", 0, nullptr);
    ASSERT_THAT(default_mount, SyscallResultIsOk());
    EXPECT_THAT(access((mount_dir + "/normal_dir").c_str(), F_OK), SyscallSucceeds());
    EXPECT_THAT(access((mount_dir + "/cf_dir").c_str(), F_OK), SyscallFailsWithErrno(EUCLEAN));
    EXPECT_THAT(access((mount_dir + "/cf_dir/file.txt").c_str(), F_OK),
                SyscallFailsWithErrno(EUCLEAN));
    EXPECT_THAT(access((mount_dir + "/cf_dir/FILE.TXT").c_str(), F_OK),
                SyscallFailsWithErrno(EUCLEAN));
  }
}

// Verifies that permissions changed via `chmod` on a special file (like a socket) in a remote
// filesystem persist across mounts. This addresses an issue where such changes were only stored
// in-memory and lost when the node was re-read from the backing store after a cache clear.
TEST_F(MountTest, RemotefsSocketPermissionsPersist) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsSocketPermissionsPersist cannot be run on Linux, skipping.";
  }

  ASSERT_SUCCESS(MakeDir("remotefs_mount"));
  auto mount_dir = TestPath("remotefs_mount");
  std::string socket_path = mount_dir + "/test_socket";

  {
    auto first_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
        "/data/socket_persist", mount_dir, "remotefs", MS_SYNCHRONOUS, nullptr));
    unlink(socket_path.c_str());
    auto cleanup_socket = fit::defer([&] { unlink(socket_path.c_str()); });

    // Create a UNIX domain socket.
    fbl::unique_fd sock(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(sock.is_valid());

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, socket_path.c_str(), sizeof(addr.sun_path) - 1);

    ASSERT_THAT(bind(sock.get(), (struct sockaddr *)&addr, sizeof(addr)), SyscallSucceeds());

    // Verify file exists and is a socket.
    struct stat st;
    ASSERT_THAT(stat(socket_path.c_str(), &st), SyscallSucceeds());
    ASSERT_TRUE(S_ISSOCK(st.st_mode));

    // Change permissions to 0777.
    ASSERT_THAT(chmod(socket_path.c_str(), 0777), SyscallSucceeds());

    // Verify permissions in-memory.
    ASSERT_THAT(stat(socket_path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(static_cast<int>(st.st_mode & 0777), 0777);
    cleanup_socket.cancel();
  }
  ASSERT_FALSE(test_helper::ReadMountInfoLine(mount_dir).has_value());

  // Mount again and verify permissions persist after re-fetch from remote filesystem.
  auto second_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      "/data/socket_persist", mount_dir, "remotefs", MS_SYNCHRONOUS, nullptr));
  auto cleanup_socket = fit::defer([&] { unlink(socket_path.c_str()); });

  struct stat st;
  ASSERT_THAT(stat(socket_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(static_cast<int>(st.st_mode & 0777), 0777);

  cleanup_socket.cancel();
  ASSERT_THAT(unlink(socket_path.c_str()), SyscallSucceeds());
  second_mount.Unmount();
  EXPECT_FALSE(test_helper::ReadMountInfoLine(mount_dir).has_value());
}

class ProcMountsTest : public ProcTestBase {
  // Note that these tests can be affected by those in other suites e.g. a
  // MountTest above that doesn't clean up its mounts may change the value of
  // /proc/mounts observed by these tests. Ideally, we'd run a each suite in a
  // different process (and mount namespace, as is already the case) to minimise
  // the blast radius.

 public:
  std::vector<std::string> read_mounts() {
    std::vector<std::string> ret;

    std::ifstream ifs(proc_path() + "/mounts");
    std::string s;
    while (getline(ifs, s)) {
      ret.push_back(s);
    }
    return ret;
  }

  std::string MountOptionsFor(std::string_view mount_path) {
    FILE *mounts = setmntent("/proc/mounts", "r");
    std::string result;
    for (struct mntent *entry = 0; (entry = getmntent(mounts));) {
      if (mount_path == entry->mnt_dir) {
        result = entry->mnt_opts;
        break;
      }
    }
    endmntent(mounts);
    return result;
  }
};

TEST_F(ProcMountsTest, Basic) {
  // This test assumes the mounts are very specific, so is too brittle to run on Linux.
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "ProcMountsTest::Basic can not be run on Linux, skipping.";
  }
  EXPECT_THAT(read_mounts(), IsSupersetOf({
                                 "data/system / remote_bundle ro,nosuid,nodev,relatime 0 0",
                                 "none /dev devtmpfs rw,nosuid,relatime 0 0",
                                 ". /tmp tmpfs rw,relatime 0 0",
                             }));
}

TEST_F(ProcMountsTest, MountAdded) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  auto before_mounts = read_mounts();

  std::optional<test_helper::ScopedTempDir> temp_dir;
  temp_dir.emplace();

  ASSERT_THAT(chmod(temp_dir->path().c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(mount("testtmp", temp_dir->path().c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

  auto expected_mounts = before_mounts;
  std::string mount = "testtmp " + temp_dir->path() + " tmpfs rw,relatime 0 0";
  expected_mounts.push_back(mount);
  EXPECT_THAT(read_mounts(), UnorderedElementsAreArray(expected_mounts));

  // Clean-up.
  temp_dir.reset();

  EXPECT_THAT(read_mounts(), UnorderedElementsAreArray(before_mounts));
}

TEST_F(ProcMountsTest, FilesystemMountOptions) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  std::optional<test_helper::ScopedTempDir> temp_dir;
  temp_dir.emplace();

  ASSERT_THAT(chmod(temp_dir->path().c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(mount("none", temp_dir->path().c_str(), "proc", 0, "hidepid=2,gid=3009"),
              SyscallSucceeds());

  std::string opts = MountOptionsFor(temp_dir->path());
  EXPECT_TRUE(cpp23::contains(opts, "hidepid=2") || cpp23::contains(opts, "hidepid=invisible"))
      << "opts: " << opts;
  EXPECT_TRUE(cpp23::contains(opts, "gid=3009")) << "opts: " << opts;

  std::optional<test_helper::MountInfo> mount_info =
      test_helper::ReadMountInfoLine(temp_dir->path());
  ASSERT_TRUE(mount_info.has_value());
  EXPECT_TRUE(cpp23::contains(mount_info->super_options, "hidepid=2") ||
              cpp23::contains(mount_info->super_options, "hidepid=invisible"))
      << "super_options: " << mount_info->super_options;
  EXPECT_TRUE(cpp23::contains(mount_info->super_options, "gid=3009"))
      << "super_options: " << mount_info->super_options;

  // Clean-up.
  ASSERT_THAT(umount(temp_dir->path().c_str()), SyscallSucceeds());
  temp_dir.reset();
}

// Linux procfs `gid=` mount option accepts a single leading `'+'` and rejects double `'+'` or
// negative values with EINVAL.
TEST_F(ProcMountsTest, ProcMountAcceptsLeadingPlusGid) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  test_helper::ScopedTempDir temp_dir;
  auto expect_gid_option = [&](std::optional<std::string_view> expected_gid) {
    std::string opts = MountOptionsFor(temp_dir.path());
    std::optional<test_helper::MountInfo> mount_info =
        test_helper::ReadMountInfoLine(temp_dir.path());
    ASSERT_TRUE(mount_info.has_value());

    if (expected_gid.has_value()) {
      EXPECT_TRUE(cpp23::contains(opts, *expected_gid)) << "opts: " << opts;
      EXPECT_TRUE(cpp23::contains(mount_info->super_options, *expected_gid))
          << "super_options: " << mount_info->super_options;
    } else {
      EXPECT_FALSE(opts.empty());
      EXPECT_FALSE(cpp23::contains(opts, "gid=")) << "opts: " << opts;
      EXPECT_FALSE(cpp23::contains(mount_info->super_options, "gid="))
          << "super_options: " << mount_info->super_options;
    }
  };

  {
    auto proc_mount = test_helper::ScopedMount::Mount("none", temp_dir.path(), "proc", 0, "gid=+0");
    ASSERT_THAT(proc_mount, SyscallResultIsOk());
    ASSERT_NO_FATAL_FAILURE(expect_gid_option(std::nullopt));
  }

  {
    auto proc_mount =
        test_helper::ScopedMount::Mount("none", temp_dir.path(), "proc", 0, "gid=+3009");
    ASSERT_THAT(proc_mount, SyscallResultIsOk());
    ASSERT_NO_FATAL_FAILURE(expect_gid_option("gid=3009"));

    ASSERT_THAT(mount("none", temp_dir.path().c_str(), "proc", MS_REMOUNT, "gid=+0"),
                SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(expect_gid_option(std::nullopt));
  }

  for (const char *invalid : {"gid=++0", "gid=-1"}) {
    EXPECT_THAT(test_helper::ScopedMount::Mount("none", temp_dir.path(), "proc", 0, invalid),
                SyscallResultIsErrno(EINVAL))
        << "option: " << invalid;
  }
}

TEST_F(ProcMountsTest, RemountBindReadOnlyFlagInheritance) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  test_helper::ScopedTempDir base;
  ASSERT_THAT(mount(nullptr, base.path().c_str(), "tmpfs", MS_RDONLY, nullptr), SyscallSucceeds());

  test_helper::ScopedTempDir bind;
  ASSERT_THAT(mount(base.path().c_str(), bind.path().c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());

  // Verify that both base and bind mounts are read-only initially.
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(base.path()), "ro"));
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(bind.path()), "ro"));

  // Remount "bind" read-write and verify that that has no effect on the flags reported.
  ASSERT_THAT(mount(nullptr, bind.path().c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());

  // Verify that both base and bind mounts are still reported as read-only.
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(base.path()), "ro"));
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(bind.path()), "ro"));

  // Remount "base" read-write and verify that both mounts are now read-write.
  ASSERT_THAT(mount(nullptr, base.path().c_str(), nullptr, MS_REMOUNT, nullptr), SyscallSucceeds());
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(base.path()), "rw"));
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(bind.path()), "rw"));
}

// Validates that remote_bundle instances cannot be re-mounted read/write.
TEST_F(ProcMountsTest, RemoteBundleRemountReadOnlyToReadWrite) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "RemoteBundle only exists on Starnix, skipping.";
  }
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  // Identify a remote_bundle mount. In the Starnix test environment, "/" is typically a
  // remote_bundle mount.
  std::string remote_bundle_path;
  {
    auto mounts = test_helper::ReadMountInfo();
    ASSERT_THAT(mounts, SyscallResultIsOk());
    for (const auto &info : mounts.value()) {
      remote_bundle_path = info.mount_point;
      break;
    }
  }

  if (remote_bundle_path.empty()) {
    GTEST_SKIP() << "No remote_bundle mount found, skipping.";
  }

  // Verify that the remote_bundle mount has the readonly flag set.
  ASSERT_TRUE(cpp23::contains(MountOptionsFor(remote_bundle_path), "ro"));

  // Create a bind mount of the remote bundle on a temporary directory, to avoid side-effects of
  // the root filesystem being overlaid with a LayeredFS during tests.
  test_helper::ScopedTempDir bind_dir;
  ASSERT_THAT(mount(remote_bundle_path.c_str(), bind_dir.path().c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());

  // Attempt to remount as read-write (per-mount flag). This will succeed.
  ASSERT_THAT(mount(nullptr, bind_dir.path().c_str(), nullptr, MS_BIND | MS_REMOUNT, nullptr),
              SyscallSucceeds());

  // Because the superblock is read-only, the bind mount will remain reported readonly.
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(bind_dir.path()), "ro"));
}

// Validates that a remote_bundle mount at the root of the container is read-only even when
// container features using `LayeredFS` are enabled, which is always the case in userspace tests.
TEST_F(ProcMountsTest, RemoteBundleAtRootIsReadOnly) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "RemoteBundle only exists on Starnix, skipping.";
  }
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  auto mount_info = test_helper::ReadMountInfoLine("/");
  if (mount_info->fs_type != "remote_bundle") {
    GTEST_SKIP() << "Not running with remote_bundle mounted at /, skipping.";
  }

  // Verify that the root (remote_bundle) filesystem is reported as readonly.
  EXPECT_TRUE(cpp23::contains(MountOptionsFor("/"), "ro"));

  // Attempt to remount as read-write (per-mount flag). This will succeed.
  ASSERT_THAT(mount(nullptr, "/", nullptr, MS_BIND | MS_REMOUNT | MS_NOSUID | MS_NODEV, nullptr),
              SyscallSucceeds());

  // Because the superblock is read-only, the bind mount will remain reported readonly.
  EXPECT_TRUE(cpp23::contains(MountOptionsFor("/"), "ro"));

  // Restore the mount to read-only to satisfy `ProcMountsTest.Basic` expectations. This will
  // succeed.
  ASSERT_THAT(mount(nullptr, "/", nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV,
                    nullptr),
              SyscallSucceeds());
}

TEST_F(MountTest, RecFlagIsNotStored) {
  ASSERT_SUCCESS(MakeDir("a"));
  auto dir = TestPath("a");

  ASSERT_THAT(mount(nullptr, dir.c_str(), "tmpfs", MS_REC, nullptr), SyscallSucceeds());

  struct statfs64 fs_stat{};
  ASSERT_THAT(statfs64(dir.c_str(), &fs_stat), SyscallSucceeds());
  // There is no ST_* flag for this, since it should not be returned here, so use the MS_* version.
  EXPECT_FALSE(fs_stat.f_flags & MS_REC);

  ASSERT_THAT(umount(dir.c_str()), SyscallSucceeds());
}

struct ProcMountinfoTestParams {
  int flag;
  std::vector<std::string> expected_options;
};

const char *MountFlagName(int flag) {
  switch (flag) {
    case MS_RDONLY:
      return "MS_RDONLY";
    case MS_NOSUID:
      return "MS_NOSUID";
    case MS_NODEV:
      return "MS_NODEV";
    case MS_NOEXEC:
      return "MS_NOEXEC";
    case MS_NOATIME:
      return "MS_NOATIME";
    case MS_NODIRATIME:
      return "MS_NODIRATIME";
    case MS_LAZYTIME:
      return "MS_LAZYTIME";
    case MS_RELATIME:
      return "MS_RELATIME";
    case MS_STRICTATIME:
      return "MS_STRICTATIME";
    case MS_SYNCHRONOUS:
      return "MS_SYNCHRONOUS";
    case MS_DIRSYNC:
      return "MS_DIRSYNC";
    case MS_MANDLOCK:
      return "MS_MANDLOCK";
    case MS_SILENT:
      return "MS_SILENT";
    default:
      return "UNKNOWN";
  }
}

class ProcMountinfoPerMountFlagsTest
    : public ProcMountsTest,
      public ::testing::WithParamInterface<ProcMountinfoTestParams> {};

TEST_P(ProcMountinfoPerMountFlagsTest, FlagReporting) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  test_helper::ScopedTempDir temp_dir;
  ASSERT_THAT(mount("none", temp_dir.path().c_str(), "tmpfs", GetParam().flag, nullptr),
              SyscallSucceeds());

  auto info = test_helper::ReadMountInfoLine(temp_dir.path());
  ASSERT_TRUE(info.has_value());

  auto mount_options =
      fxl::SplitString(info->mount_options, ",", fxl::kKeepWhitespace, fxl::kSplitWantAll);
  EXPECT_THAT(mount_options, UnorderedElementsAreArray(GetParam().expected_options));
}

INSTANTIATE_TEST_SUITE_P(
    MountTest, ProcMountinfoPerMountFlagsTest,
    ::testing::Values(ProcMountinfoTestParams{MS_RDONLY, {"ro", "relatime"}},
                      ProcMountinfoTestParams{MS_NOSUID, {"rw", "nosuid", "relatime"}},
                      ProcMountinfoTestParams{MS_NODEV, {"rw", "nodev", "relatime"}},
                      ProcMountinfoTestParams{MS_NOEXEC, {"rw", "noexec", "relatime"}},
                      ProcMountinfoTestParams{MS_NOATIME, {"rw", "noatime"}},
                      ProcMountinfoTestParams{MS_NODIRATIME, {"rw", "nodiratime", "relatime"}},
                      ProcMountinfoTestParams{MS_RELATIME, {"rw", "relatime"}},
                      ProcMountinfoTestParams{MS_STRICTATIME, {"rw"}}),
    [](const ::testing::TestParamInfo<ProcMountinfoTestParams> &info) {
      return MountFlagName(info.param.flag);
    });

class ProcMountinfoSuperblockFlagsTest
    : public ProcMountsTest,
      public ::testing::WithParamInterface<ProcMountinfoTestParams> {};

TEST_P(ProcMountinfoSuperblockFlagsTest, FlagReporting) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  test_helper::ScopedTempDir temp_dir;
  ASSERT_THAT(mount("none", temp_dir.path().c_str(), "tmpfs", GetParam().flag, nullptr),
              SyscallSucceeds());

  auto info = test_helper::ReadMountInfoLine(temp_dir.path());
  ASSERT_TRUE(info.has_value());

  auto super_options_vec =
      fxl::SplitString(info->super_options, ",", fxl::kKeepWhitespace, fxl::kSplitWantAll);
  std::set<std::string_view> super_options(super_options_vec.begin(), super_options_vec.end());
  super_options.erase("inode64");

  EXPECT_THAT(super_options, UnorderedElementsAreArray(GetParam().expected_options));
}

INSTANTIATE_TEST_SUITE_P(MountTest, ProcMountinfoSuperblockFlagsTest,
                         ::testing::Values(ProcMountinfoTestParams{MS_RDONLY, {"ro"}},
                                           ProcMountinfoTestParams{MS_SYNCHRONOUS, {"rw", "sync"}},
                                           ProcMountinfoTestParams{MS_DIRSYNC, {"rw", "dirsync"}},
                                           ProcMountinfoTestParams{MS_MANDLOCK, {"rw", "mand"}},
                                           ProcMountinfoTestParams{MS_SILENT, {"rw"}},
                                           ProcMountinfoTestParams{MS_LAZYTIME,
                                                                   {"rw", "lazytime"}}),
                         [](const ::testing::TestParamInfo<ProcMountinfoTestParams> &info) {
                           return MountFlagName(info.param.flag);
                         });

TEST_F(MountTest, RelatimeIsDefault) {
  test_helper::ScopedTempDir atime_default;
  auto dir = atime_default.path();

  // Mount with no explicit access-time flags (flags = 0).
  auto mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("none", dir, "tmpfs", 0, nullptr));

  // Use the helper to read mount info for this path.
  auto info = test_helper::ReadMountInfoLine(dir);
  ASSERT_TRUE(info.has_value());

  // Check that "relatime" is in the mount options.
  EXPECT_TRUE(cpp23::contains(info->mount_options, "relatime")) << info->mount_options;

  // Also verify that conflicting flags like "noatime" or "strictatime" are NOT present.
  EXPECT_FALSE(cpp23::contains(info->mount_options, "noatime"));
  EXPECT_FALSE(cpp23::contains(info->mount_options, "strictatime"));
}

TEST_F(MountTest, BindMountInheritsAtimeFlags) {
  // Create a base mount with an explicit non-default exclusive flag MS_STRICTATIME, plus the
  // MS_NODIRATIME modifier flag.
  test_helper::ScopedTempDir base;
  auto base_dir = base.path();
  ASSERT_THAT(mount("tmpfs", base_dir.c_str(), "tmpfs", MS_STRICTATIME | MS_NODIRATIME, nullptr),
              SyscallSucceeds());

  // Create a bind mount from that base.
  test_helper::ScopedTempDir bind;
  auto bind_dir = bind.path();
  ASSERT_THAT(mount(base_dir.c_str(), bind_dir.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());

  // Verify that both the base and the bind mount report "nodiratime", and neither "relatime" nor
  // "noatime" (which implies strict atime).
  auto base_info = test_helper::ReadMountInfoLine(base_dir);
  ASSERT_TRUE(base_info.has_value());
  EXPECT_TRUE(cpp23::contains(base_info->mount_options, "nodiratime"));
  EXPECT_FALSE(cpp23::contains(base_info->mount_options, "noatime"));
  EXPECT_FALSE(cpp23::contains(base_info->mount_options, "relatime"));

  auto bind_info = test_helper::ReadMountInfoLine(bind_dir);
  ASSERT_TRUE(bind_info.has_value());
  EXPECT_TRUE(cpp23::contains(bind_info->mount_options, "nodiratime"));
  EXPECT_FALSE(cpp23::contains(bind_info->mount_options, "noatime"));
  EXPECT_FALSE(cpp23::contains(bind_info->mount_options, "relatime"));

  // Bind remounting with only MS_NODIRATIME should also implicitly switch to MS_RELATIME.
  ASSERT_THAT(
      mount(nullptr, bind_dir.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_NODIRATIME, nullptr),
      SyscallSucceeds());
  bind_info = test_helper::ReadMountInfoLine(bind_dir);
  ASSERT_TRUE(bind_info.has_value());
  EXPECT_TRUE(cpp23::contains(bind_info->mount_options, "nodiratime"));
  EXPECT_TRUE(cpp23::contains(bind_info->mount_options, "relatime"));
  EXPECT_FALSE(cpp23::contains(bind_info->mount_options, "noatime"));

  // Bind remounting with only MS_STRICTATIME should now clear both MS_RELATIME and MS_NODIRATIME.
  ASSERT_THAT(
      mount(nullptr, bind_dir.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_STRICTATIME, nullptr),
      SyscallSucceeds());
  bind_info = test_helper::ReadMountInfoLine(bind_dir);
  ASSERT_TRUE(bind_info.has_value());
  EXPECT_FALSE(cpp23::contains(bind_info->mount_options, "nodiratime"));
  EXPECT_FALSE(cpp23::contains(bind_info->mount_options, "relatime"));
  EXPECT_FALSE(cpp23::contains(bind_info->mount_options, "noatime"));
}

inline int sys_pivot_root(const char *new_root, const char *put_old) {
  return static_cast<int>(syscall(SYS_pivot_root, new_root, put_old));
}

TEST_F(MountTest, PivotRootSuccess) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  test_helper::ScopedTempDir temp_dir;
  std::string root = temp_dir.path() + "/root";
  std::string new_root = root + "/new_root";
  std::string put_old = new_root + "/put_old";
  std::string file_in_old = root + "/file_in_old";

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(new_root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", new_root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    ASSERT_THAT(mkdir(put_old.c_str(), 0777), SyscallSucceeds());

    ASSERT_TRUE(files::WriteFile(new_root + "/file_in_new", "new_content"));
    ASSERT_TRUE(files::WriteFile(file_in_old, "old_content"));

    ASSERT_THAT(chroot(root.c_str()), SyscallSucceeds());
    ASSERT_THAT(chdir("/"), SyscallSucceeds());

    ASSERT_THAT(sys_pivot_root("/new_root", "/new_root/put_old"), SyscallSucceeds());

    // Calling process began with CWD == "/", so pivot_root must have updated CWD to "/".
    char cwd_buf[PATH_MAX];
    ASSERT_NE(getcwd(cwd_buf, sizeof(cwd_buf)), nullptr);
    EXPECT_STREQ(cwd_buf, "/");

    // Relative file lookup from CWD should find file in new root.
    std::string content;
    EXPECT_TRUE(files::ReadFileToString("file_in_new", &content));
    EXPECT_EQ(content, "new_content");

    EXPECT_TRUE(files::ReadFileToString("/file_in_new", &content));
    EXPECT_EQ(content, "new_content");

    EXPECT_TRUE(files::ReadFileToString("/put_old/file_in_old", &content));
    EXPECT_EQ(content, "old_content");

    // Unmount the old root.
    EXPECT_THAT(umount2("/put_old", MNT_DETACH), SyscallSucceeds());
    EXPECT_FALSE(files::ReadFileToString("/put_old/file_in_old", &content));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MountTest, PivotRootDotDot) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  test_helper::ScopedTempDir temp_dir;
  std::string root = temp_dir.path() + "/root";
  std::string new_root = root + "/new_root";

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(new_root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", new_root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

    ASSERT_TRUE(files::WriteFile(new_root + "/dot_dot_marker", "marker_data"));

    ASSERT_THAT(chroot(root.c_str()), SyscallSucceeds());
    ASSERT_THAT(chdir("/new_root"), SyscallSucceeds());
    ASSERT_THAT(sys_pivot_root(".", "."), SyscallSucceeds());

    // Old root is now mounted over ".". Unmount it.
    ASSERT_THAT(umount2(".", MNT_DETACH), SyscallSucceeds());

    ASSERT_THAT(chdir("/"), SyscallSucceeds());
    std::string content;
    EXPECT_TRUE(files::ReadFileToString("/dot_dot_marker", &content));
    EXPECT_EQ(content, "marker_data");
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MountTest, PivotRootErrors) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  test_helper::ScopedTempDir temp_dir;
  std::string root = temp_dir.path() + "/root";
  std::string dir = root + "/dir";
  std::string put_old = dir + "/old";
  std::string other_dir = root + "/other";

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(dir.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mkdir(put_old.c_str(), 0777), SyscallSucceeds());

    // EINVAL: current root has no parent mount (is rootfs).
    EXPECT_THAT(sys_pivot_root(dir.c_str(), put_old.c_str()), SyscallFailsWithErrno(EINVAL));

    ASSERT_THAT(chroot(root.c_str()), SyscallSucceeds());
    ASSERT_THAT(chdir("/"), SyscallSucceeds());

    // EBUSY: /dir is on the current root mount.
    EXPECT_THAT(sys_pivot_root("/dir", "/dir/old"), SyscallFailsWithErrno(EBUSY));

    // Mount tmpfs on /dir so it is a mount root.
    ASSERT_THAT(mount("tmpfs", "/dir", "tmpfs", 0, nullptr), SyscallSucceeds());
    ASSERT_THAT(mkdir("/dir/old", 0777), SyscallSucceeds());

    // EINVAL: subdir is on a separate mount, but is not itself a mountpoint.
    std::string not_mountpoint = "/dir/sub";
    std::string sub_put_old = not_mountpoint + "/old";
    ASSERT_THAT(mkdir(not_mountpoint.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mkdir(sub_put_old.c_str(), 0777), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root(not_mountpoint.c_str(), sub_put_old.c_str()),
                SyscallFailsWithErrno(EINVAL));

    // ENOTDIR: not a directory.
    std::string file = "/dir/file";
    ASSERT_TRUE(files::WriteFile(file, "content"));
    EXPECT_THAT(sys_pivot_root(file.c_str(), "/dir/old"), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(sys_pivot_root("/dir", file.c_str()), SyscallFailsWithErrno(ENOTDIR));
    // ENOTDIR for new_root takes precedence over ENOENT for put_old.
    EXPECT_THAT(sys_pivot_root(file.c_str(), "/nonexistent"), SyscallFailsWithErrno(ENOTDIR));
    // ENOENT for new_root takes precedence over ENOTDIR for put_old.
    EXPECT_THAT(sys_pivot_root("/nonexistent", file.c_str()), SyscallFailsWithErrno(ENOENT));

    // EBUSY: put_old is on the current root mount (takes precedence over EINVAL for not under
    // new_root).
    ASSERT_THAT(mkdir("/other", 0777), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root("/dir", "/other"), SyscallFailsWithErrno(EBUSY));

    // EINVAL: put_old not under new_root (when put_old is on a separate mount from root).
    ASSERT_THAT(mount("tmpfs", "/other", "tmpfs", 0, nullptr), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root("/dir", "/other"), SyscallFailsWithErrno(EINVAL));
    ASSERT_THAT(umount2("/other", MNT_DETACH), SyscallSucceeds());

    // EBUSY: new_root is on the same mount as current root (takes precedence over EINVAL for not a
    // mountpoint).
    EXPECT_THAT(sys_pivot_root("/other", "/dir/old"), SyscallFailsWithErrno(EBUSY));
    EXPECT_THAT(sys_pivot_root("/", "/dir/old"), SyscallFailsWithErrno(EBUSY));

    // EINVAL: new_root has propagation type shared.
    ASSERT_THAT(mount(nullptr, "/dir", nullptr, MS_SHARED, nullptr), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root("/dir", "/dir/old"), SyscallFailsWithErrno(EINVAL));
    ASSERT_THAT(mount(nullptr, "/dir", nullptr, MS_PRIVATE, nullptr), SyscallSucceeds());

    // EINVAL: current root has propagation type shared.
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_SHARED | MS_REC, nullptr), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root("/dir", "/dir/old"), SyscallFailsWithErrno(EINVAL));
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());

    // ENOENT: put_old has been removed (leaves / and /dir mounts intact).
    fbl::unique_fd dead_old_fd(open("/dir/old", O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(dead_old_fd.get(), SyscallSucceeds());
    ASSERT_THAT(rmdir("/dir/old"), SyscallSucceeds());
    ASSERT_THAT(fchdir(dead_old_fd.get()), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root("/dir", "."), SyscallFailsWithErrno(ENOENT));
    ASSERT_THAT(chdir("/"), SyscallSucceeds());
    EXPECT_THAT(access("/dir/file", F_OK), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MountTest, PivotRootUpdatesOtherTasksInNamespace) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  test_helper::ScopedTempDir temp_dir;
  std::string root = temp_dir.path() + "/root";
  std::string new_root = root + "/new_root";
  std::string put_old = new_root + "/put_old";
  std::string sub_dir = root + "/sub";

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(new_root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", new_root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    ASSERT_THAT(mkdir(put_old.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mkdir(sub_dir.c_str(), 0777), SyscallSucceeds());

    ASSERT_TRUE(files::WriteFile(new_root + "/file_in_new", "new_content"));
    ASSERT_TRUE(files::WriteFile(sub_dir + "/file_in_sub", "sub_content"));

    ASSERT_THAT(chroot(root.c_str()), SyscallSucceeds());
    ASSERT_THAT(chdir("/"), SyscallSucceeds());

    test_helper::Rendezvous child_ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous parent_done = test_helper::MakeRendezvous();

    test_helper::ForkHelper inner_helper;
    inner_helper.RunInForkedProcess([&] {
      // Child changes CWD to /sub (not root).
      ASSERT_THAT(chdir("/sub"), SyscallSucceeds());

      // Signal parent that child is ready.
      child_ready.poker.poke();

      // Wait for parent to pivot_root.
      parent_done.holder.hold();

      // Child's root should have been updated to /new_root.
      std::string content;
      EXPECT_TRUE(files::ReadFileToString("/file_in_new", &content));
      EXPECT_EQ(content, "new_content");

      // Child's CWD should NOT have been changed because it was at /sub, not old root.
      EXPECT_TRUE(files::ReadFileToString("file_in_sub", &content));
      EXPECT_EQ(content, "sub_content");
    });

    // Wait for child to change CWD.
    child_ready.holder.hold();

    // Parent performs pivot_root.
    ASSERT_THAT(sys_pivot_root("/new_root", "/new_root/put_old"), SyscallSucceeds());

    // Signal child to check its root and CWD.
    parent_done.poker.poke();

    ASSERT_TRUE(inner_helper.WaitForChildren());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MountTest, PivotRootWithoutCapability) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  test_helper::ScopedTempDir temp_dir;
  std::string root = temp_dir.path() + "/root";
  std::string new_root = root + "/new_root";
  std::string put_old = new_root + "/put_old";

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());

    ASSERT_THAT(mkdir(new_root.c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(mount("tmpfs", new_root.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    ASSERT_THAT(mkdir(put_old.c_str(), 0777), SyscallSucceeds());

    ASSERT_THAT(chroot(root.c_str()), SyscallSucceeds());
    ASSERT_THAT(chdir("/"), SyscallSucceeds());

    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    EXPECT_THAT(sys_pivot_root("/new_root", "/new_root/put_old"), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

class DetachedMountTest : public MountTest {
 public:
  void SetUp() override {
    MountTest::SetUp();
    if (IsSkipped() || HasFatalFailure()) {
      return;
    }

    ASSERT_SUCCESS(MakeDir("mnt"));
    ASSERT_SUCCESS(mount("tmpfs", TestPath("mnt").c_str(), "tmpfs", 0, nullptr));
    ASSERT_SUCCESS(MakeDir("mnt/sub"));
    ASSERT_SUCCESS(mount("tmpfs", TestPath("mnt/sub").c_str(), "tmpfs", 0, nullptr));
    ASSERT_SUCCESS(MakeDir("mnt/sub/put_old"));
    ASSERT_SUCCESS(MakeDir("target"));

    parent_fd_ = fbl::unique_fd(open(TestPath("mnt").c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_SUCCESS(parent_fd_.get());
    child_fd_ = fbl::unique_fd(open(TestPath("mnt/sub").c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_SUCCESS(child_fd_.get());

    parent_path_ = "/proc/self/fd/" + std::to_string(parent_fd_.get());
    child_path_ = "/proc/self/fd/" + std::to_string(child_fd_.get());

    // Lazily unmount `mnt` so both `mnt` and its submounts are detached from the mount
    // namespace and from each other while `parent_fd_` and `child_fd_` continue referencing them.
    ASSERT_SUCCESS(Unmount("mnt", MNT_DETACH));
  }

 protected:
  fbl::unique_fd parent_fd_;
  fbl::unique_fd child_fd_;
  std::string parent_path_;
  std::string child_path_;
};

TEST_F(DetachedMountTest, SubmountDisconnectedFromParent) {
  EXPECT_THAT(access((child_path_ + "/put_old").c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access((parent_path_ + "/sub/put_old").c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
}

TEST_F(DetachedMountTest, BindFails) {
  EXPECT_THAT(mount(parent_path_.c_str(), TestPath("target").c_str(), nullptr, MS_BIND, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount(child_path_.c_str(), TestPath("target").c_str(), nullptr, MS_BIND, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount(TestPath("1").c_str(), parent_path_.c_str(), nullptr, MS_BIND, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount(TestPath("1").c_str(), child_path_.c_str(), nullptr, MS_BIND, nullptr),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(DetachedMountTest, SubmountFails) {
  EXPECT_THAT(mount("tmpfs", parent_path_.c_str(), "tmpfs", 0, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount("tmpfs", child_path_.c_str(), "tmpfs", 0, nullptr),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(DetachedMountTest, MoveFails) {
  EXPECT_THAT(mount(parent_path_.c_str(), TestPath("target").c_str(), nullptr, MS_MOVE, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount(child_path_.c_str(), TestPath("target").c_str(), nullptr, MS_MOVE, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount(TestPath("1").c_str(), parent_path_.c_str(), nullptr, MS_MOVE, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount(TestPath("1").c_str(), child_path_.c_str(), nullptr, MS_MOVE, nullptr),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(DetachedMountTest, RemountFails) {
  EXPECT_THAT(mount(nullptr, parent_path_.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount(nullptr, child_path_.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(
      mount(nullptr, parent_path_.c_str(), nullptr, MS_REMOUNT | MS_BIND | MS_RDONLY, nullptr),
      SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(
      mount(nullptr, child_path_.c_str(), nullptr, MS_REMOUNT | MS_BIND | MS_RDONLY, nullptr),
      SyscallFailsWithErrno(EINVAL));
}

TEST_F(DetachedMountTest, ChangePropagationSucceeds) {
  EXPECT_THAT(mount(nullptr, parent_path_.c_str(), nullptr, MS_SHARED, nullptr), SyscallSucceeds());
  EXPECT_THAT(mount(nullptr, child_path_.c_str(), nullptr, MS_SHARED, nullptr), SyscallSucceeds());
  EXPECT_THAT(mount(nullptr, parent_path_.c_str(), nullptr, MS_PRIVATE, nullptr),
              SyscallSucceeds());
  EXPECT_THAT(mount(nullptr, child_path_.c_str(), nullptr, MS_PRIVATE, nullptr), SyscallSucceeds());
}

TEST_F(DetachedMountTest, UnmountFails) {
  EXPECT_THAT(umount2(parent_path_.c_str(), 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(umount2(child_path_.c_str(), 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(umount2(parent_path_.c_str(), MNT_DETACH), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(umount2(child_path_.c_str(), MNT_DETACH), SyscallFailsWithErrno(EINVAL));
}

TEST_F(DetachedMountTest, PivotRootFails) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  EXPECT_THAT(sys_pivot_root(parent_path_.c_str(), (parent_path_ + "/sub").c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(sys_pivot_root(child_path_.c_str(), (child_path_ + "/put_old").c_str()),
              SyscallFailsWithErrno(EINVAL));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(fchdir(parent_fd_.get()), SyscallSucceeds());
    ASSERT_THAT(chroot("."), SyscallSucceeds());
    ASSERT_THAT(fchdir(child_fd_.get()), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root(".", "./put_old"), SyscallFailsWithErrno(EINVAL));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(fchdir(child_fd_.get()), SyscallSucceeds());
    ASSERT_THAT(chroot("."), SyscallSucceeds());
    ASSERT_THAT(fchdir(parent_fd_.get()), SyscallSucceeds());
    EXPECT_THAT(sys_pivot_root(".", "./sub"), SyscallFailsWithErrno(EINVAL));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(DetachedMountTest, UnsharePreservesDetachedState) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(fchdir(parent_fd_.get()), SyscallSucceeds());
    ASSERT_THAT(chroot("."), SyscallSucceeds());
    ASSERT_THAT(fchdir(child_fd_.get()), SyscallSucceeds());

    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());

    EXPECT_THAT(mount(".", "/", nullptr, MS_BIND, nullptr), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(mount("/", "./put_old", nullptr, MS_BIND, nullptr), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(mount("tmpfs", ".", "tmpfs", 0, nullptr), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(mount("tmpfs", "/", "tmpfs", 0, nullptr), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(umount2(".", MNT_DETACH), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(umount2("/", MNT_DETACH), SyscallFailsWithErrno(EINVAL));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(DetachedMountTest, NoPropagationToDetachedMount) {
  ASSERT_SUCCESS(MakeDir("peer"));
  ASSERT_SUCCESS(mount("tmpfs", TestPath("peer").c_str(), "tmpfs", 0, nullptr));
  ASSERT_SUCCESS(Mount(nullptr, "peer", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("peer/dir"));

  ASSERT_SUCCESS(MakeDir("sub_peer"));
  ASSERT_SUCCESS(mount("tmpfs", TestPath("sub_peer").c_str(), "tmpfs", 0, nullptr));
  ASSERT_SUCCESS(Mount(nullptr, "sub_peer", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("sub_peer/dir"));

  ASSERT_SUCCESS(MakeDir("detached"));
  ASSERT_SUCCESS(Mount("peer", "detached", MS_BIND));
  ASSERT_SUCCESS(MakeDir("detached/sub"));
  ASSERT_SUCCESS(Mount("sub_peer", "detached/sub", MS_BIND));

  fbl::unique_fd detached_fd(open(TestPath("detached").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_SUCCESS(detached_fd.get());
  fbl::unique_fd detached_sub_fd(open(TestPath("detached/sub").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_SUCCESS(detached_sub_fd.get());

  std::string detached_path = "/proc/self/fd/" + std::to_string(detached_fd.get());
  std::string detached_sub_path = "/proc/self/fd/" + std::to_string(detached_sub_fd.get());

  ASSERT_SUCCESS(Unmount("detached", MNT_DETACH));

  // Mounting under the live peers must not propagate new submounts onto the detached mounts.
  ASSERT_SUCCESS(Mount("2", "peer/dir", MS_BIND));
  ASSERT_SUCCESS(Mount("2", "sub_peer/dir", MS_BIND));
  ASSERT_TRUE(FileExists("peer/dir/2"));
  ASSERT_TRUE(FileExists("sub_peer/dir/2"));

  EXPECT_THAT(access((detached_path + "/dir/2").c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access((detached_sub_path + "/dir/2").c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(mount((detached_path + "/dir").c_str(), TestPath("target").c_str(), nullptr, MS_BIND,
                    nullptr),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount((detached_sub_path + "/dir").c_str(), TestPath("target").c_str(), nullptr,
                    MS_BIND, nullptr),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(DetachedMountTest, BindMountSubdirReadlink) {
  ASSERT_SUCCESS(MakeDir("src"));
  ASSERT_SUCCESS(MakeDir("src/sub"));
  ASSERT_SUCCESS(MakeDir("src/sub/leaf"));
  ASSERT_SUCCESS(MakeDir("bind_root"));
  std::string bind_root = TestPath("bind_root");
  ASSERT_THAT(mount(TestPath("src/sub").c_str(), bind_root.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  auto cleanup = fit::defer([&] { umount2(bind_root.c_str(), MNT_DETACH); });

  fbl::unique_fd root_fd(open(bind_root.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(root_fd.get(), SyscallSucceeds());
  fbl::unique_fd leaf_fd(openat(root_fd.get(), "leaf", O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(leaf_fd.get(), SyscallSucceeds());

  ASSERT_SUCCESS(Unmount("bind_root", MNT_DETACH));
  cleanup.cancel();

  const struct {
    int fd;
    const char *expected;
  } kCases[] = {
      {.fd = root_fd.get(), .expected = "/"},
      {.fd = leaf_fd.get(), .expected = "/leaf"},
  };
  for (const auto &test_case : kCases) {
    char buf[PATH_MAX];
    std::string proc_path = "/proc/self/fd/" + std::to_string(test_case.fd);
    ssize_t len = readlink(proc_path.c_str(), buf, sizeof(buf));
    ASSERT_THAT(len, SyscallSucceeds()) << proc_path;
    EXPECT_EQ(std::string_view(buf, static_cast<size_t>(len)), test_case.expected);
  }
}

TEST_F(DetachedMountTest, BindMountDotDotStaysAtRoot) {
  ASSERT_SUCCESS(MakeDir("src"));
  ASSERT_SUCCESS(MakeDir("src/sub"));
  ASSERT_SUCCESS(MakeDir("src/sub/child"));
  ASSERT_SUCCESS(MakeDir("src/sibling"));
  ASSERT_SUCCESS(MakeDir("bind_root"));
  std::string bind_root = TestPath("bind_root");
  ASSERT_THAT(mount(TestPath("src/sub").c_str(), bind_root.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  auto cleanup = fit::defer([&] { umount2(bind_root.c_str(), MNT_DETACH); });

  fbl::unique_fd fd(open(bind_root.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  fbl::unique_fd child_fd(openat(fd.get(), "child", O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(child_fd.get(), SyscallSucceeds());

  ASSERT_SUCCESS(Unmount("bind_root", MNT_DETACH));
  cleanup.cancel();

  struct stat self_stat = {};
  struct stat dotdot_stat = {};
  struct stat child_dotdot_stat = {};
  ASSERT_THAT(fstat(fd.get(), &self_stat), SyscallSucceeds());
  ASSERT_THAT(fstatat(fd.get(), "..", &dotdot_stat, 0), SyscallSucceeds());
  EXPECT_EQ(dotdot_stat.st_dev, self_stat.st_dev);
  EXPECT_EQ(dotdot_stat.st_ino, self_stat.st_ino);
  ASSERT_THAT(fstatat(child_fd.get(), "../..", &child_dotdot_stat, 0), SyscallSucceeds());
  EXPECT_EQ(child_dotdot_stat.st_dev, self_stat.st_dev);
  EXPECT_EQ(child_dotdot_stat.st_ino, self_stat.st_ino);

  EXPECT_THAT(fbl::unique_fd(openat(fd.get(), "../sibling", O_RDONLY)).get(),
              SyscallFailsWithErrno(ENOENT));
}

TEST_F(MountTest, RemotefsNamespaceExclusiveLease) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsNamespaceExclusiveLease cannot be run on Linux, skipping.";
  }

  ASSERT_SUCCESS(MakeDir("mount_a"));
  ASSERT_SUCCESS(MakeDir("mount_b"));
  ASSERT_SUCCESS(MakeDir("mount_bind"));
  std::string mount_a = TestPath("mount_a");
  std::string mount_b = TestPath("mount_b");
  std::string mount_bind = TestPath("mount_bind");

  {
    test_helper::ScopedMount m_bind;
    {
      auto m_a =
          test_helper::ScopedMount::Mount("/data/ns_excl_a", mount_a, "remotefs", 0, nullptr);
      ASSERT_THAT(m_a, SyscallResultIsOk());

      // Exact cross-type and descendant namespace overlaps are rejected with EBUSY.
      EXPECT_THAT(test_helper::ScopedMount::Mount("/data/ns_excl_a", mount_b, "remote_bundle",
                                                  MS_RDONLY, nullptr),
                  SyscallResultIsErrno(EBUSY));
      EXPECT_THAT(
          test_helper::ScopedMount::Mount("/data/ns_excl_a/sub", mount_b, "remotefs", 0, nullptr),
          SyscallResultIsErrno(EBUSY));

      // Component-wise non-overlapping sibling paths can be mounted concurrently.
      auto m_sibling =
          test_helper::ScopedMount::Mount("/data/ns_excl_ab", mount_b, "remotefs", 0, nullptr);
      ASSERT_THAT(m_sibling, SyscallResultIsOk());

      // Bind-mounting `mount_a` shares the underlying filesystem and succeeds.
      m_bind = ASSERT_RESULT_SUCCESS_AND_RETURN(
          test_helper::ScopedMount::Mount(mount_a, mount_bind, "", MS_BIND, nullptr));
    }

    ASSERT_FALSE(test_helper::ReadMountInfoLine(mount_a).has_value());
    ASSERT_FALSE(test_helper::ReadMountInfoLine(mount_b).has_value());

    // Unmounting `mount_a` keeps the lease active until the bind mount is also unmounted.
    EXPECT_THAT(test_helper::ScopedMount::Mount("/data/ns_excl_a", mount_a, "remotefs", 0, nullptr),
                SyscallResultIsErrno(EBUSY));
  }

  ASSERT_FALSE(test_helper::ReadMountInfoLine(mount_bind).has_value());

  // Releasing the final mount allows `/data/ns_excl_a` to be mounted again.
  auto m_reacquired =
      test_helper::ScopedMount::Mount("/data/ns_excl_a", mount_a, "remotefs", 0, nullptr);
  ASSERT_THAT(m_reacquired, SyscallResultIsOk());
}

TEST_F(MountTest, RemotefsNamespaceLeaseBlocksAncestorForDescendant) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsNamespaceLeaseBlocksAncestorForDescendant cannot be run on "
                    "Linux, skipping.";
  }

  ASSERT_SUCCESS(MakeDir("mount_a"));
  ASSERT_SUCCESS(MakeDir("mount_sub"));
  std::string mount_a = TestPath("mount_a");
  std::string mount_sub = TestPath("mount_sub");

  auto cleanup_sub = fit::defer([&] {
    auto m_cleanup =
        test_helper::ScopedMount::Mount("/data/ns_desc_test", mount_a, "remotefs", 0, nullptr);
    if (m_cleanup.is_ok()) {
      rmdir((mount_a + "/sub").c_str());
    }
  });
  {
    auto m_parent =
        test_helper::ScopedMount::Mount("/data/ns_desc_test", mount_a, "remotefs", 0, nullptr);
    ASSERT_THAT(m_parent, SyscallResultIsOk());
  }
  ASSERT_FALSE(test_helper::ReadMountInfoLine(mount_a).has_value());

  // Mounting a descendant blocks mounting the ancestor until the descendant is unmounted.
  {
    auto m_sub = test_helper::ScopedMount::Mount("/data/ns_desc_test/sub", mount_sub, "remotefs", 0,
                                                 nullptr);
    ASSERT_THAT(m_sub, SyscallResultIsOk());
    EXPECT_THAT(
        test_helper::ScopedMount::Mount("/data/ns_desc_test", mount_a, "remotefs", 0, nullptr),
        SyscallResultIsErrno(EBUSY));
  }
  ASSERT_FALSE(test_helper::ReadMountInfoLine(mount_sub).has_value());

  // Releasing the descendant allows the ancestor to be mounted again.
  auto m_a = test_helper::ScopedMount::Mount("/data/ns_desc_test", mount_a, "remotefs", 0, nullptr);
  ASSERT_THAT(m_a, SyscallResultIsOk());
  EXPECT_THAT(rmdir((mount_a + "/sub").c_str()), SyscallSucceeds());
  cleanup_sub.cancel();
}

TEST_F(MountTest, RemotefsNamespaceLeaseCasefold) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsNamespaceLeaseCasefold cannot be run on Linux, skipping.";
  }

  const std::string base_remote_dir = "/data/ns_casefold_lease";
  ASSERT_SUCCESS(MakeDir("mount_a"));
  ASSERT_SUCCESS(MakeDir("mount_b"));
  std::string mount_a = TestPath("mount_a");
  std::string mount_b = TestPath("mount_b");
  std::string work_dirname;

  auto cleanup = fit::defer([&] {
    if (work_dirname.empty()) {
      return;
    }
    auto cf_mount =
        test_helper::ScopedMount::Mount(base_remote_dir, mount_a, "remotefs", 0, "casefold");
    if (cf_mount.is_ok()) {
      files::DeletePath(mount_a + "/" + work_dirname, /* recursive = */ true);
    }
  });

  // Create a `+F` casefolded directory with ASCII and Unicode subdirectories.
  {
    auto cf_mount =
        test_helper::ScopedMount::Mount(base_remote_dir, mount_a, "remotefs", 0, "casefold");
    ASSERT_THAT(cf_mount, SyscallResultIsOk());
    std::string work_path = mount_a + "/cf_lease_XXXXXX";
    ASSERT_NE(mkdtemp(work_path.data()), nullptr) << strerror(errno);
    work_dirname = files::GetBaseName(work_path);
    ASSERT_THAT(mkdir((work_path + "/cf_dir").c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(test_helper::SetCasefold(work_path + "/cf_dir", /* enable = */ true),
                SyscallResultIsOk());
    ASSERT_THAT(mkdir((work_path + "/cf_dir/sub").c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(mkdir((work_path + "/cf_dir/sub/child").c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(mkdir((work_path + "/cf_dir/caf\xc3\xa9").c_str(), 0755), SyscallSucceeds());
  }

  const std::string remote_cf_dir = base_remote_dir + "/" + work_dirname + "/cf_dir";

  // Mounting under a `+F` directory blocks differently-cased exact, descendant, and ancestor
  // paths with EBUSY until unmounted.
  {
    auto m_sub =
        test_helper::ScopedMount::Mount(remote_cf_dir + "/Sub", mount_a, "remotefs", 0, "casefold");
    ASSERT_THAT(m_sub, SyscallResultIsOk());
    EXPECT_THAT(
        test_helper::ScopedMount::Mount(remote_cf_dir + "/sub", mount_b, "remotefs", 0, "casefold"),
        SyscallResultIsErrno(EBUSY));
    EXPECT_THAT(test_helper::ScopedMount::Mount(remote_cf_dir + "/SUB/child", mount_b, "remotefs",
                                                0, "casefold"),
                SyscallResultIsErrno(EBUSY));
  }
  {
    auto m_child = test_helper::ScopedMount::Mount(remote_cf_dir + "/sub/child", mount_a,
                                                   "remotefs", 0, "casefold");
    ASSERT_THAT(m_child, SyscallResultIsOk());
    EXPECT_THAT(
        test_helper::ScopedMount::Mount(remote_cf_dir + "/SUB", mount_b, "remotefs", 0, "casefold"),
        SyscallResultIsErrno(EBUSY));
  }

  // Unicode casefold + NFD normalization equivalents also collide with EBUSY.
  {
    auto m_nfc = test_helper::ScopedMount::Mount(remote_cf_dir + "/caf\xc3\xa9", mount_a,
                                                 "remotefs", 0, "casefold");
    ASSERT_THAT(m_nfc, SyscallResultIsOk());
    EXPECT_THAT(test_helper::ScopedMount::Mount(remote_cf_dir + "/CAFE\xcc\x81", mount_b,
                                                "remotefs", 0, "casefold"),
                SyscallResultIsErrno(EBUSY));
  }
}

TEST_F(MountTest, PkgNamespaceMountsExemptFromLease) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.PkgNamespaceMountsExemptFromLease cannot be run on Linux, skipping.";
  }

  ASSERT_SUCCESS(MakeDir("pkg_remote"));
  ASSERT_SUCCESS(MakeDir("pkg_bundle"));
  std::string pkg_remote = TestPath("pkg_remote");
  std::string pkg_bundle = TestPath("pkg_bundle");

  // `/pkg/...` is exempt from exclusive namespace leases, even across filesystem types.
  auto m_pkg_remote = test_helper::ScopedMount::Mount("/pkg/data/system", pkg_remote, "remotefs",
                                                      MS_RDONLY, nullptr);
  ASSERT_THAT(m_pkg_remote, SyscallResultIsOk());
  auto m_pkg_bundle = test_helper::ScopedMount::Mount("/pkg/data/system", pkg_bundle,
                                                      "remote_bundle", MS_RDONLY, nullptr);
  ASSERT_THAT(m_pkg_bundle, SyscallResultIsOk());
}

TEST_F(MountTest, RemotevolNamespaceLease) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotevolNamespaceLease cannot be run on Linux, skipping.";
  }

  ASSERT_SUCCESS(MakeDir("vol_mount"));
  std::string vol_mount = TestPath("vol_mount");

  // The test container's `/data` mount holds an active lease on `/data/fbe_keys`.
  EXPECT_THAT(test_helper::ScopedMount::Mount("none", vol_mount, "remotevol", 0,
                                              "keylocation=/data/fbe_keys"),
              SyscallResultIsErrno(EBUSY));
}

TEST_F(MountTest, RemoteBundleFailedMountReleasesLease) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemoteBundleFailedMountReleasesLease cannot be run on Linux, "
                    "skipping.";
  }

  ASSERT_SUCCESS(MakeDir("mount_a"));
  ASSERT_SUCCESS(MakeDir("mount_b"));
  std::string mount_a = TestPath("mount_a");
  std::string mount_b = TestPath("mount_b");

  // Ensure `/data/ns_bundle_missing` exists as an empty directory without `metadata.v1`.
  {
    auto m_setup =
        test_helper::ScopedMount::Mount("/data/ns_bundle_missing", mount_a, "remotefs", 0, nullptr);
    ASSERT_THAT(m_setup, SyscallResultIsOk());
  }
  ASSERT_FALSE(test_helper::ReadMountInfoLine(mount_a).has_value());

  // A failed `remote_bundle` mount must release its lease so a later `remotefs` mount succeeds.
  EXPECT_THAT(test_helper::ScopedMount::Mount("/data/ns_bundle_missing", mount_b, "remote_bundle",
                                              MS_RDONLY, nullptr),
              SyscallResultIsErrno(EIO));
  auto m_retry =
      test_helper::ScopedMount::Mount("/data/ns_bundle_missing", mount_b, "remotefs", 0, nullptr);
  ASSERT_THAT(m_retry, SyscallResultIsOk());
}

TEST_F(MountTest, RemotefsMntDetachKeepsLeaseUntilFdClosed) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "MountTest.RemotefsMntDetachKeepsLeaseUntilFdClosed cannot be run on Linux, "
                    "skipping.";
  }

  ASSERT_SUCCESS(MakeDir("detached"));
  ASSERT_SUCCESS(MakeDir("other"));
  std::string detached = TestPath("detached");
  std::string other = TestPath("other");

  ASSERT_THAT(mount("/data/ns_detach_test", detached.c_str(), "remotefs", 0, nullptr),
              SyscallSucceeds());
  auto cleanup_detached = fit::defer([&] { umount2(detached.c_str(), MNT_DETACH); });

  fbl::unique_fd held_fd(open(detached.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(held_fd.is_valid()) << strerror(errno);

  ASSERT_THAT(umount2(detached.c_str(), MNT_DETACH), SyscallSucceeds());
  cleanup_detached.cancel();
  ASSERT_FALSE(test_helper::ReadMountInfoLine(detached).has_value());

  // While the open FD keeps the detached mount's filesystem alive, the exclusive namespace
  // lease remains held: mounting a descendant or remounting the same path fails with EBUSY.
  EXPECT_THAT(
      test_helper::ScopedMount::Mount("/data/ns_detach_test/sub", other, "remotefs", 0, nullptr),
      SyscallResultIsErrno(EBUSY));
  EXPECT_THAT(test_helper::ScopedMount::Mount("/data/ns_detach_test", other, "remotefs", MS_RDONLY,
                                              nullptr),
              SyscallResultIsErrno(EBUSY));

  // Closing the last FD drops the detached mount and filesystem, releasing the lease.
  held_fd.reset();
  auto m_remounted = test_helper::ScopedMount::Mount("/data/ns_detach_test", other, "remotefs",
                                                     MS_RDONLY, nullptr);
  ASSERT_THAT(m_remounted, SyscallResultIsOk());
}

// Covers recursive bind, unshare(CLONE_NEWNS), unmount + replacement submount propagation, and
// non-propagation back upstream (beyond gVisor's mountinfo-only BindSlaveToSlave test).
TEST_F(MountTest, ClonedDownstreamPreservesUpstreamPropagation) {
  ASSERT_SUCCESS(MakeDir("shared"));
  ASSERT_SUCCESS(MakeDir("downstream"));
  ASSERT_SUCCESS(MakeDir("downstream_bind"));

  std::string shared = TestPath("shared");
  ASSERT_THAT(mount(nullptr, shared.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_THAT(Mount(nullptr, "shared", MS_SHARED), SyscallSucceeds());
  ASSERT_SUCCESS(MakeDir("shared/sub"));

  ASSERT_THAT(Mount("shared", "downstream", MS_BIND), SyscallSucceeds());
  ASSERT_THAT(Mount(nullptr, "downstream", MS_SLAVE), SyscallSucceeds());

  // Bind-mounting a downstream mount (and unsharing into a child mount namespace) must keep
  // receiving upstream mount/unmount propagation without propagating back upstream.
  ASSERT_THAT(Mount("downstream", "downstream_bind", MS_BIND | MS_REC), SyscallSucceeds());

  // Declare pipes after `helper` so write ends close before `~ForkHelper()` waits on failure.
  test_helper::ForkHelper helper;
  test_helper::ScopedPipe to_child;
  test_helper::ScopedPipe to_parent;
  helper.RunInForkedProcess([&] {
    to_child.WriteSide().reset();
    to_parent.ReadSide().reset();
    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
    char token = 'r';
    ASSERT_EQ(write(to_parent.WriteSide().get(), &token, 1), 1);

    // Phase 1: first submount propagated.
    ASSERT_EQ(read(to_child.ReadSide().get(), &token, 1), 1);
    EXPECT_TRUE(FileExists("downstream/sub/v1"));
    EXPECT_TRUE(FileExists("downstream_bind/sub/v1"));
    ASSERT_EQ(write(to_parent.WriteSide().get(), &token, 1), 1);

    // Phase 2: unmount and replacement submount propagated.
    ASSERT_EQ(read(to_child.ReadSide().get(), &token, 1), 1);
    EXPECT_THAT(access(TestPath("downstream/sub/v1").c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
    EXPECT_TRUE(FileExists("downstream/sub/v2"));
    EXPECT_THAT(access(TestPath("downstream_bind/sub/v1").c_str(), F_OK),
                SyscallFailsWithErrno(ENOENT));
    EXPECT_TRUE(FileExists("downstream_bind/sub/v2"));
  });
  to_child.ReadSide().reset();
  to_parent.WriteSide().reset();

  char token = 0;
  ASSERT_EQ(read(to_parent.ReadSide().get(), &token, 1), 1);

  // Phase 1: mount initial submount upstream and verify propagation to bind and child namespace.
  std::string shared_sub = TestPath("shared/sub");
  ASSERT_THAT(mount(nullptr, shared_sub.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_TRUE(MakeFile("shared/sub/v1").is_valid()) << strerror(errno);
  EXPECT_TRUE(FileExists("downstream_bind/sub/v1"));
  ASSERT_EQ(write(to_child.WriteSide().get(), &token, 1), 1);
  ASSERT_EQ(read(to_parent.ReadSide().get(), &token, 1), 1);

  // Phase 2: unmount and mount a fresh filesystem at the same mountpoint.
  ASSERT_THAT(Unmount("shared/sub", MNT_DETACH), SyscallSucceeds());
  EXPECT_THAT(access(TestPath("downstream_bind/sub/v1").c_str(), F_OK),
              SyscallFailsWithErrno(ENOENT));

  ASSERT_THAT(mount(nullptr, shared_sub.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_TRUE(MakeFile("shared/sub/v2").is_valid()) << strerror(errno);
  EXPECT_TRUE(FileExists("downstream_bind/sub/v2"));
  ASSERT_EQ(write(to_child.WriteSide().get(), &token, 1), 1);

  ASSERT_TRUE(helper.WaitForChildren());

  // Unmounting the cloned downstream's submount must not propagate back upstream.
  ASSERT_THAT(Unmount("downstream_bind/sub", MNT_DETACH), SyscallSucceeds());
  EXPECT_TRUE(FileExists("shared/sub/v2"));
}

TEST_F(MountTest, UnlinkAndRenameBindMountedFile) {
  constexpr char kBindContent[] = "bind-content";
  ASSERT_TRUE(files::WriteFile(TestPath("src"), kBindContent));

  ASSERT_TRUE(MakeFile("mounted").is_valid()) << strerror(errno);
  ASSERT_TRUE(MakeFile("other").is_valid()) << strerror(errno);
  ASSERT_SUCCESS(MakeDir("dir"));
  ASSERT_SUCCESS(MakeDir("mounted_dir"));

  std::string mounted = TestPath("mounted");
  std::string mounted_link = TestPath("mounted_link");
  std::string other = TestPath("other");
  std::string dir = TestPath("dir");
  std::string mounted_dir = TestPath("mounted_dir");
  std::string missing = TestPath("missing");

  // Create a hard link to the underlying file before bind-mounting over `mounted`.
  ASSERT_THAT(link(mounted.c_str(), mounted_link.c_str()), SyscallSucceeds());

  ASSERT_SUCCESS(Mount("src", "mounted", MS_BIND));
  ASSERT_SUCCESS(Mount("dir", "mounted_dir", MS_BIND));

  // Unlinking or rmdir-ing a bind-mounted entry checks entry type before returning EBUSY.
  EXPECT_THAT(unlink(mounted.c_str()), SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(unlink((mounted + "/").c_str()), SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(rmdir(mounted.c_str()), SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(unlink(mounted_dir.c_str()), SyscallFailsWithErrno(EISDIR));

  // Renaming or exchanging a bind-mounted regular file fails with EBUSY.
  EXPECT_THAT(rename(other.c_str(), mounted.c_str()), SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(rename(mounted.c_str(), other.c_str()), SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(renameat2(AT_FDCWD, other.c_str(), AT_FDCWD, mounted.c_str(), RENAME_EXCHANGE),
              SyscallFailsWithErrno(EBUSY));
  EXPECT_THAT(renameat2(AT_FDCWD, mounted.c_str(), AT_FDCWD, other.c_str(), RENAME_EXCHANGE),
              SyscallFailsWithErrno(EBUSY));

  // Type mismatches, RENAME_NOREPLACE, missing RENAME_EXCHANGE target, and same-inode hard links
  // all take precedence over EBUSY on both source and destination mountpoints.
  EXPECT_THAT(rename(dir.c_str(), mounted.c_str()), SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(rename(mounted_dir.c_str(), other.c_str()), SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(rename(other.c_str(), mounted_dir.c_str()), SyscallFailsWithErrno(EISDIR));
  EXPECT_THAT(rename(mounted.c_str(), dir.c_str()), SyscallFailsWithErrno(EISDIR));
  EXPECT_THAT(renameat2(AT_FDCWD, mounted.c_str(), AT_FDCWD, other.c_str(), RENAME_NOREPLACE),
              SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(renameat2(AT_FDCWD, other.c_str(), AT_FDCWD, mounted.c_str(), RENAME_NOREPLACE),
              SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(renameat2(AT_FDCWD, mounted.c_str(), AT_FDCWD, missing.c_str(), RENAME_EXCHANGE),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(rename(mounted_link.c_str(), mounted.c_str()), SyscallSucceeds());
  EXPECT_THAT(rename(mounted.c_str(), mounted_link.c_str()), SyscallSucceeds());

  // Verify the file bind mount is still intact.
  std::string content;
  ASSERT_TRUE(files::ReadFileToString(mounted, &content));
  EXPECT_EQ(content, kBindContent);

  ASSERT_SUCCESS(Unmount("mounted", 0));
  ASSERT_SUCCESS(Unmount("mounted_dir", 0));
  EXPECT_THAT(unlink(mounted.c_str()), SyscallSucceeds());

  // In a sticky directory, an unprivileged overwrite of a root-owned bind-mounted file fails with
  // EPERM rather than EBUSY.
  constexpr uid_t kNonOwnerUid = 1000;
  SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids(kNonOwnerUid))
      << "Cannot switch UIDs in this environment.";
  ASSERT_SUCCESS(MakeDir("sticky"));
  ASSERT_THAT(chmod(TestPath("sticky").c_str(), S_ISVTX | S_IRWXU | S_IRWXG | S_IRWXO),
              SyscallSucceeds());
  ASSERT_THAT(MakeFile("sticky/mounted").get(), SyscallSucceeds());
  ASSERT_SUCCESS(Mount("src", "sticky/mounted", MS_BIND));
  auto unmount_sticky = fit::defer([&] { Unmount("sticky/mounted", 0); });
  fbl::unique_fd sticky_fd(open(TestPath("sticky").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(sticky_fd.get(), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kNonOwnerUid, kNonOwnerUid, kNonOwnerUid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kNonOwnerUid, kNonOwnerUid), SyscallSucceeds());
    fbl::unique_fd owned_fd(openat(sticky_fd.get(), "owned", O_CREAT | O_RDWR, 0644));
    ASSERT_THAT(owned_fd.get(), SyscallSucceeds());
    EXPECT_THAT(renameat(sticky_fd.get(), "owned", sticky_fd.get(), "mounted"),
                SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MountTest, FailedMountPreservesSiblingMount) {
  ASSERT_SUCCESS(MakeOwnMount("sibling_a"));
  ASSERT_SUCCESS(MakeDir("sibling_a/mp"));
  ASSERT_SUCCESS(MakeDir("sibling_b"));
  ASSERT_SUCCESS(Mount("sibling_a", "sibling_b", MS_BIND));
  ASSERT_THAT(mount("none", TestPath("sibling_a/mp").c_str(), "tmpfs", 0, nullptr),
              SyscallSucceeds());
  ASSERT_SUCCESS(MakeOwnMount("shared_parent"));
  ASSERT_SUCCESS(Mount(nullptr, "shared_parent", MS_SHARED));
  ASSERT_SUCCESS(MakeDir("shared_parent/src"));
  ASSERT_THAT(mount("none", TestPath("shared_parent/src").c_str(), "tmpfs", 0, nullptr),
              SyscallSucceeds());

  ASSERT_TRUE(files::WriteFile(TestPath("sibling_a/mp/marker"), "present"));
  ASSERT_THAT(MakeFile("file").get(), SyscallSucceeds());

  // Failing mounts against the shared target entry through a sibling bind mount must not hide the
  // existing submount attached on `sibling_a/mp`.
  EXPECT_THAT(Mount("file", "sibling_b/mp", MS_BIND), SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(Mount("shared_parent/src", "sibling_b/mp", MS_MOVE), SyscallFailsWithErrno(EINVAL));

  std::string content;
  ASSERT_TRUE(files::ReadFileToString(TestPath("sibling_a/mp/marker"), &content));
  EXPECT_EQ(content, "present");
  EXPECT_FALSE(FileExists("sibling_b/mp/marker"));
  EXPECT_THAT(Unmount("sibling_a/mp", 0), SyscallSucceeds());
}

TEST_F(MountTest, ProcMountsSnapshotOnOpen) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  ASSERT_SUCCESS(MakeDir("proc_chroot"));
  std::string chroot_dir = TestPath("proc_chroot");
  ASSERT_THAT(mount("tmpfs", chroot_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_chroot = fit::defer([&] { umount2(chroot_dir.c_str(), MNT_DETACH); });

  ASSERT_THAT(mkdir((chroot_dir + "/sub").c_str(), 0755), SyscallSucceeds());
  std::string sub_dir = chroot_dir + "/sub";
  ASSERT_THAT(mount("tmpfs", sub_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_sub = fit::defer([&] { umount2(sub_dir.c_str(), MNT_DETACH); });

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  test_helper::Rendezvous child_ready = test_helper::MakeRendezvous();
  test_helper::Rendezvous allow_mutate = test_helper::MakeRendezvous();
  test_helper::Rendezvous child_mutated = test_helper::MakeRendezvous();
  test_helper::Rendezvous allow_exit = test_helper::MakeRendezvous();

  pid_t child_pid = helper.RunInForkedProcess(
      [ready = std::move(child_ready.poker), allow_mutate = std::move(allow_mutate.holder),
       mutated = std::move(child_mutated.poker), allow_exit = std::move(allow_exit.holder),
       chroot_dir] mutable {
        ASSERT_THAT(chroot(chroot_dir.c_str()), SyscallSucceeds());
        ASSERT_THAT(chdir("/"), SyscallSucceeds());
        ready.poke();
        allow_mutate.hold();

        // Mutate both mount namespace and chroot root while parent holds open `/proc` descriptors.
        ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
        ASSERT_THAT(mkdir("/sub/extra", 0755), SyscallSucceeds());
        ASSERT_THAT(mount("tmpfs", "/sub/extra", "tmpfs", 0, nullptr), SyscallSucceeds());
        ASSERT_THAT(chroot("/sub"), SyscallSucceeds());
        ASSERT_THAT(chdir("/"), SyscallSucceeds());
        mutated.poke();
        allow_exit.hold();
      });

  child_ready.holder.hold();

  // Opening `/proc/<child>/mounts` and `/proc/<child>/mountinfo` snapshots and pins the target's
  // root mount and mount namespace for the lifetime of the open file description. Also hold
  // `O_PATH` descriptors so we can verify reopening them after the child is reaped.
  std::string child_mounts_path = "/proc/" + std::to_string(child_pid) + "/mounts";
  std::string child_mountinfo_path = "/proc/" + std::to_string(child_pid) + "/mountinfo";
  fbl::unique_fd mounts_fd(open(child_mounts_path.c_str(), O_RDONLY));
  ASSERT_THAT(mounts_fd.get(), SyscallSucceeds());
  fbl::unique_fd mountinfo_fd(open(child_mountinfo_path.c_str(), O_RDONLY));
  ASSERT_THAT(mountinfo_fd.get(), SyscallSucceeds());
  fbl::unique_fd mounts_path_fd(open(child_mounts_path.c_str(), O_PATH));
  ASSERT_THAT(mounts_path_fd.get(), SyscallSucceeds());
  fbl::unique_fd mountinfo_path_fd(open(child_mountinfo_path.c_str(), O_PATH));
  ASSERT_THAT(mountinfo_path_fd.get(), SyscallSucceeds());

  // Have the live child switch to a new mount namespace, mount `/sub/extra`, and chroot into
  // `/sub`. Fresh opens reflect the mutated view, while the already-open descriptors retain their
  // open-time snapshot.
  allow_mutate.poker.poke();
  child_mutated.holder.hold();
  {
    std::string live_mounts;
    ASSERT_TRUE(files::ReadFileToString(child_mounts_path, &live_mounts)) << strerror(errno);
    EXPECT_THAT(live_mounts, testing::HasSubstr(" /extra "));
    EXPECT_THAT(live_mounts, testing::Not(testing::HasSubstr(" /sub ")));

    std::string snap_mounts;
    ASSERT_TRUE(files::ReadFileDescriptorToString(mounts_fd.get(), &snap_mounts))
        << strerror(errno);
    EXPECT_THAT(snap_mounts, testing::HasSubstr(" /sub "));
    EXPECT_THAT(snap_mounts, testing::Not(testing::HasSubstr(" /extra ")));
    ASSERT_THAT(lseek(mounts_fd.get(), 0, SEEK_SET), SyscallSucceeds());

    std::string snap_mountinfo;
    ASSERT_TRUE(files::ReadFileDescriptorToString(mountinfo_fd.get(), &snap_mountinfo))
        << strerror(errno);
    EXPECT_THAT(snap_mountinfo, testing::HasSubstr(" /sub "));
    EXPECT_THAT(snap_mountinfo, testing::Not(testing::HasSubstr(" /extra ")));
    ASSERT_THAT(lseek(mountinfo_fd.get(), 0, SEEK_SET), SyscallSucceeds());
  }

  // Let the child exit into zombie state before reaping.
  allow_exit.poker.poke();
  siginfo_t info = {};
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PID, child_pid, &info, WEXITED | WNOWAIT)), SyscallSucceeds());

  // Opening `/proc/<zombie>/mounts` or `/proc/<zombie>/mountinfo` fails with `EINVAL`.
  {
    fbl::unique_fd zombie_mounts(open(child_mounts_path.c_str(), O_RDONLY));
    EXPECT_THAT(zombie_mounts.get(), SyscallFailsWithErrno(EINVAL));
  }
  {
    fbl::unique_fd zombie_mountinfo(open(child_mountinfo_path.c_str(), O_RDONLY));
    EXPECT_THAT(zombie_mountinfo.get(), SyscallFailsWithErrno(EINVAL));
  }

  // Reap the zombie child before verifying post-reap `O_PATH` reopens below.
  ASSERT_TRUE(helper.WaitForChildren());

  // Reopening previously resolved `/proc/<reaped>/mounts` or `/proc/<reaped>/mountinfo` nodes via
  // `/proc/self/fd/<fd>` fails with `EINVAL` rather than `ESRCH`.
  {
    std::string reopen_mounts = "/proc/self/fd/" + std::to_string(mounts_path_fd.get());
    fbl::unique_fd reaped_mounts(open(reopen_mounts.c_str(), O_RDONLY));
    EXPECT_THAT(reaped_mounts.get(), SyscallFailsWithErrno(EINVAL));
  }
  {
    std::string reopen_mountinfo = "/proc/self/fd/" + std::to_string(mountinfo_path_fd.get());
    fbl::unique_fd reaped_mountinfo(open(reopen_mountinfo.c_str(), O_RDONLY));
    EXPECT_THAT(reaped_mountinfo.get(), SyscallFailsWithErrno(EINVAL));
  }

  // Already-open `/proc` descriptors remain readable with the snapshotted chroot view.
  std::string mounts_contents;
  ASSERT_TRUE(files::ReadFileDescriptorToString(mounts_fd.get(), &mounts_contents))
      << strerror(errno);
  EXPECT_THAT(mounts_contents, testing::HasSubstr(" /sub "));
  std::string mountinfo_contents;
  ASSERT_TRUE(files::ReadFileDescriptorToString(mountinfo_fd.get(), &mountinfo_contents))
      << strerror(errno);
  EXPECT_THAT(mountinfo_contents, testing::HasSubstr(" /sub "));

  // Visited submounts are not pinned by the open `/proc` descriptors.
  ASSERT_THAT(umount2(sub_dir.c_str(), 0), SyscallSucceeds());
  cleanup_sub.cancel();

  // Both `mounts_fd` and `mountinfo_fd` independently pin `chroot_dir` until closed.
  EXPECT_THAT(umount2(chroot_dir.c_str(), 0), SyscallFailsWithErrno(EBUSY));
  mounts_fd.reset();
  EXPECT_THAT(umount2(chroot_dir.c_str(), 0), SyscallFailsWithErrno(EBUSY));
  mountinfo_fd.reset();
  ASSERT_THAT(umount2(chroot_dir.c_str(), 0), SyscallSucceeds());
  cleanup_chroot.cancel();
}

TEST_F(MountTest, ProcMountsEscapesWhitespaceAndBackslash) {
  constexpr char kRawSuffix[] = "space tab\tnl\nend\\slash#hash";
  constexpr char kEscapedSuffix[] = "space\\040tab\\011nl\\012end\\134slash#hash";
  constexpr char kRawSource[] = "#src space\ttab\nnl\\slash";
  constexpr char kEscapedSource[] = "\\043src\\040space\\011tab\\012nl\\134slash";

  ASSERT_SUCCESS(MakeDir("escape_tmpfs"));
  ASSERT_SUCCESS(MakeDir("escape_src"));
  std::string src_subdir = std::string("escape_src/root_") + kRawSuffix;
  std::string dst_dir = std::string("escape_dst_") + kRawSuffix;
  ASSERT_SUCCESS(MakeDir(src_subdir.c_str()));
  ASSERT_SUCCESS(MakeDir(dst_dir.c_str()));

  std::string tmpfs_target = TestPath("escape_tmpfs");
  std::string bind_source = TestPath(src_subdir.c_str());
  std::string bind_target = TestPath(dst_dir.c_str());
  ASSERT_THAT(mount(kRawSource, tmpfs_target.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_tmpfs = fit::defer([&] { umount2(tmpfs_target.c_str(), MNT_DETACH); });
  ASSERT_THAT(mount(bind_source.c_str(), bind_target.c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  auto cleanup_bind = fit::defer([&] { umount2(bind_target.c_str(), MNT_DETACH); });

  std::string escaped_dst_dir = std::string("escape_dst_") + kEscapedSuffix;
  std::string escaped_bind_target = TestPath(escaped_dst_dir.c_str());
  std::string escaped_bind_root = std::string("/escape_src/root_") + kEscapedSuffix;

  auto tmpfs_info = test_helper::ReadMountInfoLine(tmpfs_target);
  ASSERT_TRUE(tmpfs_info.has_value());
  EXPECT_EQ(tmpfs_info->mount_source, kEscapedSource);
  EXPECT_EQ(tmpfs_info->fs_type, "tmpfs");

  auto bind_info = test_helper::ReadMountInfoLine(escaped_bind_target);
  ASSERT_TRUE(bind_info.has_value());
  EXPECT_EQ(bind_info->mount_point, escaped_bind_target);
  EXPECT_EQ(bind_info->root, escaped_bind_root);

  std::string mounts_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/mounts", &mounts_contents)) << strerror(errno);
  EXPECT_THAT(mounts_contents,
              testing::HasSubstr(std::string(kEscapedSource) + " " + tmpfs_target));
  EXPECT_THAT(mounts_contents, testing::HasSubstr(" " + escaped_bind_target + " "));

  FILE *mounts = setmntent("/proc/self/mounts", "r");
  ASSERT_NE(mounts, nullptr);
  auto close_mounts = fit::defer([&] { endmntent(mounts); });
  bool found_tmpfs = false;
  bool found_bind = false;
  for (struct mntent *entry = nullptr; (entry = getmntent(mounts)) != nullptr;) {
    if (entry->mnt_dir == tmpfs_target) {
      // `getmntent(3)` decodes `\040`, `\011`, `\012`, and `\134`, leaving `\043` raw so a
      // `#`-prefixed mount source is not treated as an `fstab(5)` comment.
      EXPECT_STREQ(entry->mnt_fsname, "\\043src space\ttab\nnl\\slash");
      found_tmpfs = true;
    } else if (entry->mnt_dir == bind_target) {
      found_bind = true;
    }
  }
  EXPECT_TRUE(found_tmpfs);
  EXPECT_TRUE(found_bind);
}

TEST_F(MountTest, ProcMountsEscapesOverlayOptions) {
  constexpr char kRawDirSuffix[] = "space tab\tnl\n#hash";
  constexpr char kEscapedDirSuffix[] = "space\\040tab\\011nl\\012#hash";

  std::string lower_dir = TestPath((std::string("ovl_lower_") + kRawDirSuffix).c_str());
  std::string upper_root = TestPath("ovl_upper_root");
  std::string upper_dir = upper_root + "/upper_" + kRawDirSuffix;
  std::string work_dir = upper_root + "/work_" + kRawDirSuffix;
  std::string merged_dir = TestPath("ovl_merged");
  ASSERT_SUCCESS(mkdir(lower_dir.c_str(), 0755));
  ASSERT_SUCCESS(mkdir(upper_root.c_str(), 0755));
  ASSERT_SUCCESS(mount("tmpfs", upper_root.c_str(), "tmpfs", 0, nullptr));
  auto cleanup_upper = fit::defer([&] { umount2(upper_root.c_str(), MNT_DETACH); });
  ASSERT_SUCCESS(mkdir(upper_dir.c_str(), 0755));
  ASSERT_SUCCESS(mkdir(work_dir.c_str(), 0755));
  ASSERT_SUCCESS(mkdir(merged_dir.c_str(), 0755));

  std::string options = "lowerdir=" + lower_dir + ",upperdir=" + upper_dir + ",workdir=" + work_dir;
  ASSERT_THAT(mount("overlay", merged_dir.c_str(), "overlay", 0, options.c_str()),
              SyscallSucceeds());
  auto cleanup_merged = fit::defer([&] { umount2(merged_dir.c_str(), MNT_DETACH); });

  std::string expected_lower = TestPath((std::string("ovl_lower_") + kEscapedDirSuffix).c_str());
  std::string expected_upper = upper_root + "/upper_" + kEscapedDirSuffix;
  std::string expected_work = upper_root + "/work_" + kEscapedDirSuffix;

  auto info = test_helper::ReadMountInfoLine(merged_dir);
  ASSERT_TRUE(info.has_value());
  EXPECT_EQ(info->fs_type, "overlay");
  EXPECT_THAT(info->super_options, testing::HasSubstr("lowerdir=" + expected_lower));
  EXPECT_THAT(info->super_options, testing::HasSubstr("upperdir=" + expected_upper));
  EXPECT_THAT(info->super_options, testing::HasSubstr("workdir=" + expected_work));

  std::string mounts_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/mounts", &mounts_contents)) << strerror(errno);
  EXPECT_THAT(mounts_contents, testing::HasSubstr("lowerdir=" + expected_lower));
  EXPECT_THAT(mounts_contents, testing::HasSubstr("upperdir=" + expected_upper));
  EXPECT_THAT(mounts_contents, testing::HasSubstr("workdir=" + expected_work));
}

}  // namespace
