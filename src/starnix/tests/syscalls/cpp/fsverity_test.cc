// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/vfs.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <string>
#include <utility>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/fs.h>
#include <linux/fsverity.h>

#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

constexpr uint32_t kMinfs = 0x6e694d21;

// Check that the previous constant has the correct value.
#include "fidl/fuchsia.fs/cpp/common_types.h"
#include "fidl/fuchsia.fs/cpp/wire.h"

static_assert(kMinfs == static_cast<uint32_t>(fuchsia_fs::VfsType::kMinfs));

#ifndef FS_VERITY_METADATA_TYPE_MERKLE_TREE

// Assume we are targeting an older sysroot without these symbols
// and define them ourselves.

struct fsverity_descriptor {
  uint8_t version;          /* must be 1 */
  uint8_t hash_algorithm;   /* Merkle tree hash algorithm */
  uint8_t log_blocksize;    /* log2 of size of data and tree blocks */
  uint8_t salt_size;        /* size of salt in bytes; 0 if none */
  uint32_t __reserved_0x04; /* must be 0 */
  uint64_t data_size;       /* size of file the Merkle tree is built over */
  uint8_t root_hash[64];    /* Merkle tree root hash */
  uint8_t salt[32];         /* salt prepended to each hashed block */
  uint8_t __reserved[144];  /* must be 0's */
};

#define FS_VERITY_METADATA_TYPE_MERKLE_TREE 1
#define FS_VERITY_METADATA_TYPE_DESCRIPTOR 2
#define FS_VERITY_METADATA_TYPE_SIGNATURE 3

struct fsverity_read_metadata_arg {
  uint64_t metadata_type;
  uint64_t offset;
  uint64_t length;
  uint64_t buf_ptr;
  uint64_t __reserved;
};

#define FS_IOC_ENABLE_VERITY _IOW('f', 133, struct fsverity_enable_arg)
#define FS_IOC_MEASURE_VERITY _IOWR('f', 134, struct fsverity_digest)
#define FS_IOC_READ_VERITY_METADATA _IOWR('f', 135, struct fsverity_read_metadata_arg)

#endif  // FS_VERITY_METADATA_TYPE_MERKLE_TREE

namespace {

class FsverityTest : public ::testing::Test {
 public:
  void SetUp() override {
    if (!test_helper::IsStarnix()) {
      // TODO(https://fxbug.dev/302596745): Find a way to support this.
      GTEST_SKIP()
          << "This test does not generally work on Linux as it requires a kernel with fsverity.";
    }

    const char *tmpdir = getenv("MUTABLE_STORAGE");
    test_filename_ = std::string(tmpdir) + "/fsverity";

    int fd = open(test_filename_.c_str(), O_CREAT | O_RDWR, S_IRUSR | S_IWUSR);
    ASSERT_GT(fd, 0) << fd << " errno:" << errno;
    write(fd, "foo", 3);
    close(fd);
  }

  void TearDown() override { unlink(test_filename_.c_str()); }

 protected:
  const char *fname() const { return test_filename_.c_str(); }

 private:
  std::string test_filename_;
};

TEST(FsverityUnitTest, OriginalFileHandle) {
  if (!test_helper::IsStarnix()) {
    // TODO(https://fxbug.dev/302596745): Find a way to support this.
    GTEST_SKIP()
        << "This test does not generally work on Linux as it requires a kernel with fsverity.";
  }

  const char *tmpdir = getenv("MUTABLE_STORAGE");
  std::string filename = std::string(tmpdir) + "/fsverity";
  int fd = open(filename.c_str(), O_CREAT | O_RDWR);
  ASSERT_GT(fd, 0) << fd << " errno:" << errno;
  write(fd, "foo", 3);

  // Can't enable fsverity using original writable file handle.
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, ETXTBSY);
  }

  // Can't enable if we still have the a writable file handle open.
  {
    int fd2 = open(filename.c_str(), O_RDONLY);
    ASSERT_GT(fd2, 0) << fd2;
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    ASSERT_EQ(ioctl(fd2, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, ETXTBSY);
    close(fd2);
  }
  close(fd);
}

TEST_F(FsverityTest, Version) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  fsverity_enable_arg arg = {
      .version = 2, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
  ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
  ASSERT_EQ(errno, EINVAL);
  close(fd);
}

TEST_F(FsverityTest, BlockSize) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 512};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, EINVAL);
  }
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 1025};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, EINVAL);
  }
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 16384};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, EINVAL);
  }
  close(fd);
}

TEST_F(FsverityTest, HashAlgorithm) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  // Unsupported/invalid algorithm.
  {
    fsverity_enable_arg arg = {.version = 1, .hash_algorithm = 9, .block_size = 4096};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, ENOTSUP);
  }
  close(fd);
}
TEST_F(FsverityTest, Salt) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  // Very long salt is not supported.
  {
    char salt[64] = "1234";
    fsverity_enable_arg arg = {.version = 1,
                               .hash_algorithm = FS_VERITY_HASH_ALG_SHA256,
                               .block_size = 4096,
                               .salt_size = 48,
                               .salt_ptr = reinterpret_cast<uint64_t>(&salt[0])};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, EINVAL);
  }
  close(fd);
}

TEST_F(FsverityTest, Signatures) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  // Signatures not yet supported.
  {
    fsverity_enable_arg arg = {.version = 1,
                               .hash_algorithm = FS_VERITY_HASH_ALG_SHA256,
                               .block_size = 4096,
                               .sig_size = 1};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, ENOTSUP);
  }
  close(fd);
}

TEST_F(FsverityTest, MeasureVerityWhenNotVerity) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  // We should get ENODATA if we ask for the digest.
  char buf[64];
  struct fsverity_digest *arg = reinterpret_cast<struct fsverity_digest *>(&buf);
  arg->digest_size = 32;
  ASSERT_EQ(ioctl(fd, FS_IOC_MEASURE_VERITY, arg), -1);
  ASSERT_EQ(errno, ENODATA);
  close(fd);
}

TEST_F(FsverityTest, MeasureVerityOverflowDigestSize) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  bool is_minfs;
  {
    struct statfs64 fs;
    SAFE_SYSCALL(statfs64(fname(), &fs));
    is_minfs = fs.f_type == kMinfs;
  }

  // Valid enable request, no salt, no sig.
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    if (is_minfs) {
      ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1) << errno;
      ASSERT_EQ(errno, EOPNOTSUPP);
      close(fd);
      return;
    }
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), 0) << errno;
  }

  {
    char buf[64];
    struct fsverity_digest *arg = reinterpret_cast<struct fsverity_digest *>(&buf);
    arg->digest_size = 31;
    // Ugly polling wait for fsverity to build.
    for (int i = 0; i < 10000; i++) {
      if (ioctl(fd, FS_IOC_MEASURE_VERITY, arg) == -1 && errno == EOVERFLOW) {
        return;
      }
      ASSERT_EQ(errno, ENODATA);
      usleep(10000);
    }
    ASSERT_TRUE(false) << "fsverity did not finish building after 10000 loop iterations";
  }
}

TEST_F(FsverityTest, MeasureVeritySetDigestAlgorithm) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  bool is_minfs;
  {
    struct statfs64 fs;
    ASSERT_EQ(statfs64(fname(), &fs), 0);
    is_minfs = fs.f_type == kMinfs;
  }

  // Valid enable request, no salt, no sig.
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    if (is_minfs) {
      ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1) << errno;
      ASSERT_EQ(errno, EOPNOTSUPP);
      close(fd);
      return;
    }
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), 0) << errno;
  }

  // Now we should get back a digest for the data once fsverity has finished building.
  {
    char buf[64];
    struct fsverity_digest *arg = reinterpret_cast<struct fsverity_digest *>(&buf);
    arg->digest_size = 32;
    // 3 is an invalid digest algorithm. Test that FS_IOC_MEASURE_VERITY ignores values set
    // on an output field.
    arg->digest_algorithm = 3;
    // Ugly polling wait for fsverity to build.
    for (int i = 0; i < 10000; i++) {
      if (ioctl(fd, FS_IOC_MEASURE_VERITY, arg) == 0) {
        break;
      }
      ASSERT_EQ(errno, ENODATA);
      usleep(10000);
    }
    ASSERT_EQ(ioctl(fd, FS_IOC_MEASURE_VERITY, arg), 0) << errno;
    ASSERT_EQ(arg->digest_algorithm, FS_VERITY_HASH_ALG_SHA256);
    ASSERT_EQ(arg->digest_size, 32);

    // Obtained via:
    // ```
    // $ echo -ne "foo" > /tmp/foo.txt
    // $ fsverity digest /tmp/foo.txt
    // sha256:84c7384b3239274691380d7042dc3d8c13f9e606ef546544fe9e348afb0e8af5 /tmp/foo.txt
    // ```
    uint8_t expected_digest[32] = {0x84, 0xc7, 0x38, 0x4b, 0x32, 0x39, 0x27, 0x46, 0x91, 0x38, 0x0d,
                                   0x70, 0x42, 0xdc, 0x3d, 0x8c, 0x13, 0xf9, 0xe6, 0x06, 0xef, 0x54,
                                   0x65, 0x44, 0xfe, 0x9e, 0x34, 0x8a, 0xfb, 0x0e, 0x8a, 0xf5

    };
    ASSERT_TRUE(memcmp(&expected_digest[0], arg->digest, 32) == 0);
  }
}

TEST_F(FsverityTest, EnableVerity) {
  int fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);
  // TODO(https://fxbug.dev/300003181): Replace this when we switch to native support.
  // We are currently storing these ioctls in extended attributes which minfs
  // does not support. Minfs here acts as a test of the "ENOTSUP" case.
  bool is_minfs;
  {
    struct statfs64 fs;
    SAFE_SYSCALL(statfs64(fname(), &fs));
    is_minfs = fs.f_type == kMinfs;
  }

  // Enabling when there is an open write handle should fail with ETXTBSY
  {
    int fd = open(fname(), O_RDWR);
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1) << errno;
    ASSERT_EQ(errno, ETXTBSY);
    close(fd);
  }

  // Valid enable request, no salt, no sig.
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    if (is_minfs) {
      ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1) << errno;
      ASSERT_EQ(errno, EOPNOTSUPP);
      close(fd);
      return;
    }
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), 0) << errno;
  }
  // A second attempt should return EBUSY (if building) or EEXIST (if done).
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_TRUE(errno == EBUSY || errno == EEXIST);
  }

  // Now we should get back a digest for the data once fsverity has finished building.
  {
    char buf[64];
    struct fsverity_digest *arg = reinterpret_cast<struct fsverity_digest *>(&buf);
    arg->digest_size = 32;
    // Ugly polling wait for fsverity to build.
    for (int i = 0; i < 10000; i++) {
      if (ioctl(fd, FS_IOC_MEASURE_VERITY, arg) == 0) {
        break;
      }
      ASSERT_EQ(errno, ENODATA);
      usleep(10000);
    }
    ASSERT_EQ(ioctl(fd, FS_IOC_MEASURE_VERITY, arg), 0) << errno;
    ASSERT_EQ(arg->digest_algorithm, FS_VERITY_HASH_ALG_SHA256);
    ASSERT_EQ(arg->digest_size, 32);

    // Obtained via:
    // ```
    // $ echo -ne "foo" > /tmp/foo.txt
    // $ fsverity digest /tmp/foo.txt
    // sha256:84c7384b3239274691380d7042dc3d8c13f9e606ef546544fe9e348afb0e8af5 /tmp/foo.txt
    // ```
    uint8_t expected_digest[32] = {0x84, 0xc7, 0x38, 0x4b, 0x32, 0x39, 0x27, 0x46, 0x91, 0x38, 0x0d,
                                   0x70, 0x42, 0xdc, 0x3d, 0x8c, 0x13, 0xf9, 0xe6, 0x06, 0xef, 0x54,
                                   0x65, 0x44, 0xfe, 0x9e, 0x34, 0x8a, 0xfb, 0x0e, 0x8a, 0xf5

    };
    ASSERT_TRUE(memcmp(&expected_digest[0], arg->digest, 32) == 0);
  }
  // Enabling now should return EEXIST
  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, EEXIST);
  }

  close(fd);

  // The file is now using fsverity. Check that it persists across a fresh file handle.
  fd = open(fname(), O_RDONLY);
  ASSERT_GT(fd, 0);

  {
    fsverity_enable_arg arg = {
        .version = 1, .hash_algorithm = FS_VERITY_HASH_ALG_SHA256, .block_size = 4096};
    ASSERT_EQ(ioctl(fd, FS_IOC_ENABLE_VERITY, &arg), -1);
    ASSERT_EQ(errno, EEXIST);
  }
  // TODO(https://fxbug.dev/300003181): Test FS_IOC_READ_VERITY_METADATA -- Merkle Tree (not
  // supported)
  {
    uint8_t buf[64];
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_MERKLE_TREE,
        .offset = 0,
        .length = sizeof(buf),
        .buf_ptr = reinterpret_cast<__u64>(&buf),
    };
    ASSERT_EQ(ioctl(fd, FS_IOC_READ_VERITY_METADATA, &arg), -1);
    ASSERT_EQ(errno, ENOTSUP);
  }
  // Test FS_IOC_READ_VERITY_METADATA -- Descriptor
  {
    fsverity_descriptor descriptor = {};
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        .offset = 0,
        .length = sizeof(descriptor),
        .buf_ptr = reinterpret_cast<__u64>(&descriptor),
    };
    ASSERT_THAT(ioctl(fd, FS_IOC_READ_VERITY_METADATA, &arg),
                SyscallSucceedsWithValue(static_cast<int>(sizeof(descriptor))));
    // Obtained via:
    // ```
    // $ echo -ne "foo" > /tmp/foo.txt
    // $ fsverity digest /tmp/foo.txt --out-descriptor=/tmp/descr
    // $ hexdump /tmp/descr -e "16/1 \"0x%02x,\" \"\n\"" -v
    uint8_t expected_descriptor[] = {
        0x01, 0x01, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xdf, 0xfd, 0xd9, 0x7c, 0xfb, 0xf2, 0x88, 0xa7, 0x29, 0xf6,
        0xaf, 0x66, 0xf1, 0x2a, 0xc8, 0x88, 0x4f, 0xd7, 0x8d, 0xf3, 0xf1, 0x87, 0x6d,
        0xcc, 0xc5, 0x8b, 0x5a, 0xb2, 0x36, 0x83, 0x9b, 0x49, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00};
    ASSERT_TRUE(memcmp(&expected_descriptor[0], &descriptor, sizeof(expected_descriptor)) == 0);
  }
  // Test FS_IOC_READ_VERITY_METADATA -- Signature (not supported)
  {
    char buf[1024];
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_SIGNATURE,
        .offset = 0,
        .length = sizeof(buf),
        .buf_ptr = reinterpret_cast<__u64>(&buf),
    };
    ASSERT_EQ(ioctl(fd, FS_IOC_READ_VERITY_METADATA, &arg), -1);
    ASSERT_EQ(errno, ENOTSUP);
  }

  // Test FS_IOC_GETFLAGS for FS_VERITY_FL.
  {
    // Regression test for https://fxbug.dev/421907931
    // FS_IOC_GETFLAGS should retrieve a 32 bit value in both 32 and 64 bit modes.
    // Pass a pointer to the middle of an array to verify that this is true.
    uint32_t flags[] = {0xabababab, 0xcdcdcdcd, 0xdededede};
    SAFE_SYSCALL(ioctl(fd, FS_IOC_GETFLAGS, &flags[1]));
    EXPECT_EQ(flags[0], 0xabababab);
    EXPECT_NE(flags[1] & FS_VERITY_FL, 0u);
    EXPECT_EQ(flags[2], 0xdededede);
  }
  close(fd);

  // The file is now using fsverity. We can't open it in write mode.
  {
    int fd = open(fname(), O_RDWR);
    ASSERT_EQ(fd, -1);
    ASSERT_EQ(errno, EACCES);
  }
}

constexpr uid_t kUnprivilegedUid = 1000;
constexpr gid_t kUnprivilegedGid = 1000;
constexpr uid_t kGroupReaderUid = 2000;

fsverity_enable_arg DefaultEnableArg() {
  return fsverity_enable_arg{
      .version = 1,
      .hash_algorithm = FS_VERITY_HASH_ALG_SHA256,
      .block_size = 4096,
  };
}

std::string GetFsverityTestBaseDir() {
  const char *mutable_storage = getenv("MUTABLE_STORAGE");
  if (mutable_storage != nullptr && *mutable_storage != '\0') {
    return mutable_storage;
  }
  return test_helper::get_tmp_path();
}

class FsverityAccessTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_THAT(chmod(temp_dir_.path().c_str(), 0755), SyscallSucceeds());

    // Probe whether the test filesystem supports FS_IOC_ENABLE_VERITY.
    std::string probe_path = temp_dir_.path() + "/probe";
    ASSERT_NO_FATAL_FAILURE(CreateRegularFile(probe_path));

    struct statfs64 fs = {};
    ASSERT_THAT(statfs64(probe_path.c_str(), &fs), SyscallSucceeds());
    bool is_minfs = std::cmp_equal(fs.f_type, kMinfs);

    fbl::unique_fd probe_fd(open(probe_path.c_str(), O_RDONLY));
    ASSERT_TRUE(probe_fd.is_valid()) << strerror(errno);
    fsverity_enable_arg arg = DefaultEnableArg();
    int res = ioctl(probe_fd.get(), FS_IOC_ENABLE_VERITY, &arg);
    int saved_errno = errno;
    probe_fd.reset();
    ASSERT_THAT(unlink(probe_path.c_str()), SyscallSucceeds());

    if (res == 0) {
      supports_fsverity_ = true;
    } else if (!test_helper::IsStarnix() && (saved_errno == ENOTTY || saved_errno == EOPNOTSUPP)) {
      GTEST_SKIP() << "Filesystem does not support fs-verity: " << strerror(saved_errno);
    } else if (is_minfs && saved_errno == EOPNOTSUPP) {
      supports_fsverity_ = false;
    } else {
      FAIL() << "FS_IOC_ENABLE_VERITY probe failed unexpectedly: " << strerror(saved_errno) << " ("
             << saved_errno << ")";
    }
  }

  static bool CanSwitchUidGidAndChown() {
    return geteuid() == 0 && test_helper::HasCapability(CAP_CHOWN) &&
           test_helper::HasCapability(CAP_SETUID) && test_helper::HasCapability(CAP_SETGID);
  }

  static void CreateRegularFile(const std::string &path) {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR | O_TRUNC, 0644));
    ASSERT_TRUE(fd.is_valid()) << "open(" << path << ") failed: " << strerror(errno);
    ASSERT_THAT(write(fd.get(), "foo", 3), SyscallSucceedsWithValue(3));
  }

  static void CreateOwnedFile(const std::string &path, uid_t uid, gid_t gid, mode_t mode) {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR | O_TRUNC, 0600));
    ASSERT_TRUE(fd.is_valid()) << "open(" << path << ") failed: " << strerror(errno);
    ASSERT_THAT(write(fd.get(), "foo", 3), SyscallSucceedsWithValue(3));
    ASSERT_THAT(fchown(fd.get(), uid, gid), SyscallSucceeds());
    ASSERT_THAT(fchmod(fd.get(), mode), SyscallSucceeds());

    struct stat st = {};
    ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
    ASSERT_EQ(st.st_uid, uid);
    ASSERT_EQ(st.st_gid, gid);
    ASSERT_EQ(st.st_mode & 07777u, mode);
  }

  static void ExpectFileRemainsWritable(const std::string &path) {
    fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_APPEND));
    ASSERT_TRUE(fd.is_valid()) << "open(" << path << ", O_RDWR) failed: " << strerror(errno);

    uint32_t flags = 0;
    ASSERT_THAT(ioctl(fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
    EXPECT_EQ(flags & FS_VERITY_FL, 0u);

    alignas(fsverity_digest) char buf[sizeof(fsverity_digest) + 32] = {};
    auto *digest = reinterpret_cast<fsverity_digest *>(buf);
    digest->digest_size = 32;
    EXPECT_THAT(ioctl(fd.get(), FS_IOC_MEASURE_VERITY, digest), SyscallFailsWithErrno(ENODATA));

    EXPECT_THAT(write(fd.get(), "bar", 3), SyscallSucceedsWithValue(3));
  }

  const std::string &dir() const { return temp_dir_.path(); }
  bool supports_fsverity() const { return supports_fsverity_; }

 private:
  test_helper::ScopedTempDir temp_dir_{GetFsverityTestBaseDir()};
  bool supports_fsverity_ = false;
};

class FsverityPrivilegedAccessTest : public FsverityAccessTest {
 protected:
  void SetUp() override {
    FsverityAccessTest::SetUp();
    if (IsSkipped() || HasFatalFailure()) {
      return;
    }
    if (!test_helper::IsStarnix() && !CanSwitchUidGidAndChown()) {
      GTEST_SKIP() << "Requires root and CAP_CHOWN/CAP_SETUID/CAP_SETGID";
    }
    ASSERT_TRUE(CanSwitchUidGidAndChown()) << "Requires root and CAP_CHOWN/CAP_SETUID/CAP_SETGID";
  }
};

TEST_F(FsverityPrivilegedAccessTest, UnprivilegedReaderRejectedWithEacces) {
  std::string file_path = dir() + "/root_0644";
  ASSERT_NO_FATAL_FAILURE(CreateOwnedFile(file_path, 0, 0, 0644));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedGid));

    fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << "open(" << file_path << ") failed: " << strerror(errno);

    fsverity_enable_arg arg = DefaultEnableArg();
    EXPECT_THAT(ioctl(fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(file_path));
}

TEST_F(FsverityPrivilegedAccessTest, UnprivilegedGroupReaderInStickyDirRejectedWithEacces) {
  std::string sticky_dir = dir() + "/sticky";
  ASSERT_THAT(mkdir(sticky_dir.c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(chmod(sticky_dir.c_str(), S_ISVTX | 0777u), SyscallSucceeds());

  struct stat dir_st = {};
  ASSERT_THAT(stat(sticky_dir.c_str(), &dir_st), SyscallSucceeds());
  ASSERT_EQ(dir_st.st_mode & 07777u, static_cast<mode_t>(01777u));

  std::string file_path = sticky_dir + "/root_0640";
  ASSERT_NO_FATAL_FAILURE(CreateOwnedFile(file_path, 0, kUnprivilegedGid, 0640));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kGroupReaderUid, kUnprivilegedGid));

    fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << "open(" << file_path << ") failed: " << strerror(errno);

    fsverity_enable_arg arg = DefaultEnableArg();
    EXPECT_THAT(ioctl(fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(file_path));
}

TEST_F(FsverityPrivilegedAccessTest, OwnerOnReadOnlyModeFileWithoutDacOverrideRejectedWithEacces) {
  std::string file_path = dir() + "/owner_0444";
  ASSERT_NO_FATAL_FAILURE(CreateOwnedFile(file_path, kUnprivilegedUid, kUnprivilegedGid, 0444));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedGid));

    fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << "open(" << file_path << ") failed: " << strerror(errno);

    fsverity_enable_arg arg = DefaultEnableArg();
    EXPECT_THAT(ioctl(fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EACCES));
    fd.reset();

    ASSERT_THAT(chmod(file_path.c_str(), 0644), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(file_path));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(FsverityPrivilegedAccessTest, UnprivilegedReaderWhileRootHoldsWritableFdRejectedWithEacces) {
  std::string file_path = dir() + "/root_0644_busy";
  ASSERT_NO_FATAL_FAILURE(CreateOwnedFile(file_path, 0, 0, 0644));

  fbl::unique_fd rw_fd(open(file_path.c_str(), O_RDWR | O_APPEND));
  ASSERT_TRUE(rw_fd.is_valid()) << strerror(errno);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    rw_fd.reset();
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedGid));

    fbl::unique_fd ro_fd(open(file_path.c_str(), O_RDONLY));
    ASSERT_TRUE(ro_fd.is_valid()) << "open(" << file_path << ") failed: " << strerror(errno);

    fsverity_enable_arg arg = DefaultEnableArg();
    EXPECT_THAT(ioctl(ro_fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  EXPECT_THAT(write(rw_fd.get(), "bar", 3), SyscallSucceedsWithValue(3));
  rw_fd.reset();
  ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(file_path));
}

TEST_F(FsverityPrivilegedAccessTest, OwnerWithWritePermissionCanEnableVerity) {
  if (!supports_fsverity()) {
    GTEST_SKIP() << "Filesystem does not support fs-verity";
  }

  std::string file_path = dir() + "/owner_0644";
  ASSERT_NO_FATAL_FAILURE(CreateOwnedFile(file_path, kUnprivilegedUid, kUnprivilegedGid, 0644));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedGid));

    fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << "open(" << file_path << ") failed: " << strerror(errno);

    fsverity_enable_arg arg = DefaultEnableArg();
    ASSERT_THAT(ioctl(fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  EXPECT_THAT(open(file_path.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
}

TEST_F(FsverityAccessTest, ReadOnlyBindMountRejectedWithErofs) {
  if (!test_helper::IsStarnix() && !test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Requires CAP_SYS_ADMIN for bind mount";
  }
  ASSERT_TRUE(test_helper::HasSysAdmin()) << "Requires CAP_SYS_ADMIN for bind mount";

  std::string src_dir = dir() + "/rw_src";
  std::string ro_dir = dir() + "/ro_mnt";
  ASSERT_THAT(mkdir(src_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(ro_dir.c_str(), 0755), SyscallSucceeds());

  std::string src_file = src_dir + "/file";
  ASSERT_NO_FATAL_FAILURE(CreateRegularFile(src_file));

  auto bind_mount = test_helper::ScopedMount::Mount(src_dir, ro_dir, "", MS_BIND, nullptr);
  ASSERT_THAT(bind_mount, SyscallResultIsOk());
  ASSERT_THAT(mount(nullptr, ro_dir.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());

  std::string ro_file = ro_dir + "/file";
  fbl::unique_fd ro_fd(open(ro_file.c_str(), O_RDONLY));
  ASSERT_TRUE(ro_fd.is_valid()) << strerror(errno);

  fsverity_enable_arg arg = DefaultEnableArg();
  EXPECT_THAT(ioctl(ro_fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EROFS));
  ro_fd.reset();
  bind_mount.value().Unmount();

  ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(src_file));
}

TEST_F(FsverityAccessTest, DirectoryRejectedWithEisdir) {
  std::string subdir = dir() + "/subdir";
  ASSERT_THAT(mkdir(subdir.c_str(), 0755), SyscallSucceeds());

  fbl::unique_fd dir_fd(open(subdir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(dir_fd.is_valid()) << strerror(errno);

  fsverity_enable_arg arg = DefaultEnableArg();
  EXPECT_THAT(ioctl(dir_fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EISDIR));
}

TEST_F(FsverityAccessTest, FifoRejectedWithEnotty) {
  std::string fifo_path = dir() + "/fifo";
  ASSERT_THAT(mkfifo(fifo_path.c_str(), 0644), SyscallSucceeds());

  fbl::unique_fd fifo_fd(open(fifo_path.c_str(), O_RDONLY | O_NONBLOCK));
  ASSERT_TRUE(fifo_fd.is_valid()) << strerror(errno);

  fsverity_enable_arg arg = DefaultEnableArg();
  EXPECT_THAT(ioctl(fifo_fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(ENOTTY));
}

TEST_F(FsverityAccessTest, WriteOnlyFdRejectedWithEbadf) {
  std::string file_path = dir() + "/wronly";
  ASSERT_NO_FATAL_FAILURE(CreateRegularFile(file_path));

  fbl::unique_fd wo_fd(open(file_path.c_str(), O_WRONLY));
  ASSERT_TRUE(wo_fd.is_valid()) << strerror(errno);

  fsverity_enable_arg arg = DefaultEnableArg();
  EXPECT_THAT(ioctl(wo_fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EBADF));
  wo_fd.reset();

  ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(file_path));
}

TEST_F(FsverityAccessTest, AccessMode3FdRejectedWithEbadf) {
  std::string file_path = dir() + "/mode3";
  ASSERT_NO_FATAL_FAILURE(CreateRegularFile(file_path));

  // Access mode 3 (O_ACCMODE, neither readable nor writable) must fail with EBADF.
  static_assert(O_ACCMODE == 3);
  fbl::unique_fd mode3_fd(open(file_path.c_str(), O_ACCMODE));
  ASSERT_TRUE(mode3_fd.is_valid()) << strerror(errno);

  fsverity_enable_arg arg = DefaultEnableArg();
  EXPECT_THAT(ioctl(mode3_fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EBADF));
  mode3_fd.reset();

  ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(file_path));
}

TEST_F(FsverityPrivilegedAccessTest, UnprivilegedAccessMode3FdRejectedWithEacces) {
  std::string file_path = dir() + "/root_0644_mode3";
  ASSERT_NO_FATAL_FAILURE(CreateOwnedFile(file_path, 0, 0, 0644));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedGid));

    // Access mode 3 (O_ACCMODE) opens without read or write access; inode write permission is
    // checked before the descriptor's read mode, so an unprivileged caller receives EACCES.
    fbl::unique_fd mode3_fd(open(file_path.c_str(), O_ACCMODE));
    ASSERT_TRUE(mode3_fd.is_valid())
        << "open(" << file_path << ", O_ACCMODE) failed: " << strerror(errno);

    fsverity_enable_arg arg = DefaultEnableArg();
    EXPECT_THAT(ioctl(mode3_fd.get(), FS_IOC_ENABLE_VERITY, &arg), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_NO_FATAL_FAILURE(ExpectFileRemainsWritable(file_path));
}

class FsverityReadMetadataTest : public FsverityAccessTest {
 protected:
  void SetUp() override {
    FsverityAccessTest::SetUp();
    if (IsSkipped() || HasFatalFailure()) {
      return;
    }
    if (!supports_fsverity()) {
      GTEST_SKIP() << "Filesystem does not support fs-verity";
    }

    std::string file_path = dir() + "/verity_file";
    ASSERT_NO_FATAL_FAILURE(CreateRegularFile(file_path));
    fd_.reset(open(file_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd_.is_valid()) << "open(" << file_path << ") failed: " << strerror(errno);

    fsverity_enable_arg enable_arg = DefaultEnableArg();
    ASSERT_THAT(ioctl(fd_.get(), FS_IOC_ENABLE_VERITY, &enable_arg), SyscallSucceeds());
  }

  static constexpr size_t kDescriptorSize = sizeof(fsverity_descriptor);
  static constexpr uint8_t kSentinel = 0xaa;

  int fd() const { return fd_.get(); }

  void ReadBaselineDescriptor(std::array<uint8_t, kDescriptorSize> *out) const {
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        .offset = 0,
        .length = out->size(),
        .buf_ptr = reinterpret_cast<uint64_t>(out->data()),
    };
    ASSERT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &arg),
                SyscallSucceedsWithValue(static_cast<int>(kDescriptorSize)));
  }

  template <size_t N>
  void ExpectDescriptorSlice(const std::array<uint8_t, kDescriptorSize> &baseline, uint64_t offset,
                             uint64_t length, size_t expected_len) const {
    std::array<uint8_t, N> buf = {};
    buf.fill(kSentinel);
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        .offset = offset,
        .length = length,
        .buf_ptr = reinterpret_cast<uint64_t>(buf.data()),
    };
    ASSERT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &arg),
                SyscallSucceedsWithValue(static_cast<int>(expected_len)));
    if (expected_len > 0) {
      EXPECT_EQ(std::memcmp(buf.data(), baseline.data() + offset, expected_len), 0);
    }
    EXPECT_TRUE(std::all_of(buf.begin() + expected_len, buf.end(),
                            [](uint8_t b) { return b == kSentinel; }));
  }

 private:
  fbl::unique_fd fd_;
};

TEST_F(FsverityReadMetadataTest, ControlDescriptorRead) {
  static_assert(sizeof(fsverity_descriptor) == 256);
  fsverity_descriptor descriptor = {};
  fsverity_read_metadata_arg arg = {
      .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
      .offset = 0,
      .length = sizeof(descriptor),
      .buf_ptr = reinterpret_cast<uint64_t>(&descriptor),
  };
  ASSERT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &arg),
              SyscallSucceedsWithValue(static_cast<int>(sizeof(descriptor))));
  EXPECT_EQ(descriptor.version, 1u);
  EXPECT_EQ(descriptor.hash_algorithm, static_cast<uint8_t>(FS_VERITY_HASH_ALG_SHA256));
  EXPECT_EQ(descriptor.log_blocksize, 12u);
  EXPECT_EQ(descriptor.data_size, 3u);
}

TEST_F(FsverityReadMetadataTest, NonVerityFileReturnsEnodataFirst) {
  std::string plain_path = dir() + "/plain_file";
  ASSERT_NO_FATAL_FAILURE(CreateRegularFile(plain_path));
  fbl::unique_fd plain_fd(open(plain_path.c_str(), O_RDONLY));
  ASSERT_TRUE(plain_fd.is_valid()) << "open(" << plain_path << ") failed: " << strerror(errno);

  fsverity_descriptor descriptor = {};
  fsverity_read_metadata_arg valid_arg = {
      .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
      .offset = 0,
      .length = sizeof(descriptor),
      .buf_ptr = reinterpret_cast<uint64_t>(&descriptor),
  };
  EXPECT_THAT(ioctl(plain_fd.get(), FS_IOC_READ_VERITY_METADATA, &valid_arg),
              SyscallFailsWithErrno(ENODATA));

  fsverity_read_metadata_arg reserved_arg = valid_arg;
  reserved_arg.__reserved = 1;
  EXPECT_THAT(ioctl(plain_fd.get(), FS_IOC_READ_VERITY_METADATA, &reserved_arg),
              SyscallFailsWithErrno(ENODATA));

  EXPECT_THAT(ioctl(plain_fd.get(), FS_IOC_READ_VERITY_METADATA, static_cast<void *>(nullptr)),
              SyscallFailsWithErrno(ENODATA));
}

TEST_F(FsverityReadMetadataTest, NullBufferAndUnknownMetadataType) {
  EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, static_cast<void *>(nullptr)),
              SyscallFailsWithErrno(EFAULT));

  fsverity_read_metadata_arg null_nonzero = {
      .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
      .offset = 0,
      .length = kDescriptorSize,
      .buf_ptr = 0,
  };
  EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &null_nonzero),
              SyscallFailsWithErrno(EFAULT));

  fsverity_read_metadata_arg null_zero = {
      .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
      .offset = 0,
      .length = 0,
      .buf_ptr = 0,
  };
  EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &null_zero), SyscallSucceedsWithValue(0));

  fsverity_read_metadata_arg null_past_end = {
      .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
      .offset = kDescriptorSize,
      .length = 64,
      .buf_ptr = 0,
  };
  EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &null_past_end),
              SyscallSucceedsWithValue(0));

  fsverity_descriptor descriptor = {};
  fsverity_read_metadata_arg unknown_type = {
      .metadata_type = 99,
      .offset = 0,
      .length = sizeof(descriptor),
      .buf_ptr = reinterpret_cast<uint64_t>(&descriptor),
  };
  EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &unknown_type),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(FsverityReadMetadataTest, NonZeroReservedReturnsEinval) {
  fsverity_descriptor descriptor = {};
  for (uint64_t reserved : {uint64_t{1}, uint64_t{1} << 63u, UINT64_MAX}) {
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        .offset = 0,
        .length = sizeof(descriptor),
        .buf_ptr = reinterpret_cast<uint64_t>(&descriptor),
        .__reserved = reserved,
    };
    EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &arg), SyscallFailsWithErrno(EINVAL));
  }
}

TEST_F(FsverityReadMetadataTest, LargeBufferClampsToDescriptorSize) {
  std::array<uint8_t, kDescriptorSize> expected = {};
  ASSERT_NO_FATAL_FAILURE(ReadBaselineDescriptor(&expected));

  for (uint64_t length : {uint64_t{4096}, UINT64_MAX}) {
    ASSERT_NO_FATAL_FAILURE(ExpectDescriptorSlice<4096>(expected, 0, length, kDescriptorSize));
  }
}

TEST_F(FsverityReadMetadataTest, PartialReadAndZeroLength) {
  std::array<uint8_t, kDescriptorSize> full = {};
  ASSERT_NO_FATAL_FAILURE(ReadBaselineDescriptor(&full));

  ASSERT_NO_FATAL_FAILURE(ExpectDescriptorSlice<64>(full, 8, 32, 32));
  ASSERT_NO_FATAL_FAILURE(ExpectDescriptorSlice<64>(full, kDescriptorSize - 16, 64, 16));
  ASSERT_NO_FATAL_FAILURE(ExpectDescriptorSlice<64>(full, 0, 0, 0));
}

TEST_F(FsverityReadMetadataTest, PastEndAndOverflowOffset) {
  constexpr uint8_t kSentinel = 0xaa;
  std::array<uint8_t, 64> buf = {};
  const std::array<std::pair<uint64_t, uint64_t>, 3> past_end_cases = {
      {
          {sizeof(fsverity_descriptor), buf.size()},
          {sizeof(fsverity_descriptor) + 128, buf.size()},
          {UINT64_MAX, 0},
      },
  };
  for (const auto &[offset, length] : past_end_cases) {
    buf.fill(kSentinel);
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        .offset = offset,
        .length = length,
        .buf_ptr = reinterpret_cast<uint64_t>(buf.data()),
    };
    EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &arg), SyscallSucceedsWithValue(0));
    EXPECT_TRUE(std::ranges::all_of(buf, [](uint8_t b) { return b == kSentinel; }));
  }

  const std::array<std::pair<uint64_t, uint64_t>, 3> overflow_cases = {
      {
          {UINT64_MAX - 8, 16},
          {64, UINT64_MAX},
          {UINT64_MAX, UINT64_MAX},
      },
  };
  for (const auto &[offset, length] : overflow_cases) {
    buf.fill(kSentinel);
    fsverity_read_metadata_arg arg = {
        .metadata_type = FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        .offset = offset,
        .length = length,
        .buf_ptr = reinterpret_cast<uint64_t>(buf.data()),
    };
    EXPECT_THAT(ioctl(fd(), FS_IOC_READ_VERITY_METADATA, &arg), SyscallFailsWithErrno(EINVAL));
    EXPECT_TRUE(std::ranges::all_of(buf, [](uint8_t b) { return b == kSentinel; }));
  }
}
//
// TODO(https://fxbug.dev/302604990): Test statx.

}  // namespace
