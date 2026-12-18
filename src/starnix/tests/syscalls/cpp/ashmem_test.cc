// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/ashmem.h"

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <lib/stdcompat/string_view.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/personality.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

#include <chrono>
#include <fstream>
#include <optional>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/aio_abi.h>
#include <linux/capability.h>
#include <linux/falloc.h>

#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#ifndef PR_SET_VMA
#define PR_SET_VMA 0x53564d41
#endif
#ifndef PR_SET_VMA_ANON_NAME
#define PR_SET_VMA_ANON_NAME 0
#endif
#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002U
#endif
#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#endif
#ifndef F_SEAL_SHRINK
#define F_SEAL_SHRINK 0x0002
#endif
#ifndef F_SEAL_GROW
#define F_SEAL_GROW 0x0004
#endif
#ifndef F_SEAL_WRITE
#define F_SEAL_WRITE 0x0008
#endif

namespace {

struct ashmem_pin_op {
  ashmem_pin range;
  unsigned int op;
  unsigned int expected;
};

const unsigned PAGE_SIZE = getpagesize();
const unsigned long long LARGE_NUMBER_OF_PAGES = PAGE_SIZE * 1000 * 1000;

class AshmemTest : public ::testing::Test {
  void SetUp() override {
    // /dev/ashmem must exist
    if (access("/dev/ashmem", F_OK) != 0) {
      GTEST_SKIP() << "/dev/ashmem is not present.";
    }

    errno = 0;
  }

 protected:
  static fbl::unique_fd Open() {
    fbl::unique_fd fd(open("/dev/ashmem", O_RDWR));
    EXPECT_TRUE(fd.is_valid());
    return fd;
  }

  static fbl::unique_fd CreateRegion(char name[], size_t size) {
    fbl::unique_fd fd(open("/dev/ashmem", O_RDWR));
    EXPECT_TRUE(fd.is_valid());
    EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, size), SyscallSucceeds());
    if (name != nullptr) {
      EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, name), SyscallSucceeds());
    }
    return fd;
  }
};

// Can open "/dev/ashmem"
TEST_F(AshmemTest, OpenAndClose) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  EXPECT_THAT(close(fd.release()), SyscallSucceeds());
}

TEST_F(AshmemTest, DefaultSize) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE), SyscallSucceedsWithValue(0));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE), SyscallSucceedsWithValue((int)PAGE_SIZE));
}

TEST_F(AshmemTest, DefaultName) {
  char buf[256];
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_NAME, buf), SyscallSucceeds());
  EXPECT_STREQ("dev/ashmem", buf);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, "test"), SyscallSucceeds());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_NAME, buf), SyscallSucceeds());
  EXPECT_STREQ("test", buf);
}

TEST_F(AshmemTest, DefaultProtections) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK),
              SyscallSucceedsWithValue(PROT_READ | PROT_WRITE | PROT_EXEC));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ), SyscallSucceeds());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK), SyscallSucceedsWithValue(PROT_READ));
}

// There must be a size associated with the region for mmap() to succeed
TEST_F(AshmemTest, NoAccessBeforeSetSize) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  const size_t kMapSize = PAGE_SIZE;

  // No size, fail
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr == MAP_FAILED && errno == EINVAL);

  // With size, succeed
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());
  addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Setting the size to zero does not permit mmap()
TEST_F(AshmemTest, SetSizeZero) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 0), SyscallSucceeds());

  void *addr = mmap(nullptr, PAGE_SIZE, PROT_READ, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr == MAP_FAILED && errno == EINVAL);
}

// Size can be impossibly large
TEST_F(AshmemTest, SetSizeOverflow) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, LARGE_NUMBER_OF_PAGES), SyscallSucceeds());

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Size rounds up to page boundary, but this is hidden from us
TEST_F(AshmemTest, SetSizeMisaligned) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 1), SyscallSucceeds());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE), SyscallSucceedsWithValue(1));

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE + 1), SyscallSucceeds());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE), SyscallSucceedsWithValue((int)PAGE_SIZE + 1));

  const size_t kMapSize = 2 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_WRITE, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);
  // This will not segfault because size rounds up to two pages despite reporting PAGE_SIZE + 1
  for (size_t i = 0; i < kMapSize; i++) {
    reinterpret_cast<volatile uint8_t *>(addr)[i] = 0;
  }

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Once mmap() succeeds on a region, the size is set in stone
TEST_F(AshmemTest, NoChangeSizeAfterMap) {
  auto fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 3 * PAGE_SIZE), SyscallFailsWithErrno(EINVAL));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

TEST_F(AshmemTest, NoChangeSizeAfterMunmap) {
  auto fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 3 * PAGE_SIZE), SyscallFailsWithErrno(EINVAL));
}

// Mmap() arguments must not be out of bounds
TEST_F(AshmemTest, MapOutOfBounds) {
  auto fd = CreateRegion(nullptr, 3 * PAGE_SIZE);

  // Fill up data
  const size_t kMapSize = 3 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_WRITE, MAP_SHARED, fd.get(), 0);
  for (size_t i = 0; i < kMapSize / sizeof(int); i++) {
    ((int *)addr)[i] = (int)i;
  }
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());

  // Too big
  // Ashmem region:     [    3 pages    ]
  // Attempted to mmap: [       4 pages       ]
  addr = mmap(nullptr, 4 * PAGE_SIZE, PROT_READ, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr == MAP_FAILED && errno == EINVAL);

  // Completely outside bounds
  // TODO: Linux allows mmap() to succeed if the address is outside the region
  // but the size is within the region, which seems like a bug
  // Ashmem region:     [    3 pages    ]
  // Attempted to mmap:                 [  1 page  ]
  addr = mmap(nullptr, PAGE_SIZE, PROT_READ, MAP_SHARED, fd.get(), 4 * PAGE_SIZE);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, PAGE_SIZE), SyscallSucceeds());

  // Partially outside bounds
  // Ashmem region:     [    3 pages    ]
  // Attempted to mmap:            [  2 pages  ]
  addr = mmap(nullptr, 2 * PAGE_SIZE, PROT_READ, MAP_SHARED, fd.get(), 2 * PAGE_SIZE);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);
  // TODO: find a way to verify that accessing any page beyond the first segfaults
  for (size_t i = 0; i < PAGE_SIZE / sizeof(int); i++) {
    int val = (int)(i + 2 * PAGE_SIZE / sizeof(int));
    ASSERT_EQ(val, ((int *)addr)[i]);
  }

  ASSERT_THAT(munmap(addr, 2 * PAGE_SIZE), SyscallSucceeds());
}

// Once mmap() has been called the name is set in stone
TEST_F(AshmemTest, NoChangeNameAfterMap) {
  char name[] = "hello world!";
  char buf[256];
  auto fd = CreateRegion(name, PAGE_SIZE);

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, "goodbye"), SyscallFailsWithErrno(EINVAL));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_NAME, buf), SyscallSucceeds());
  EXPECT_STREQ("hello world!", buf);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

TEST_F(AshmemTest, NoChangeNameAfterMunmap) {
  char name[] = "hello world!";
  char buf[256];
  auto fd = CreateRegion(name, PAGE_SIZE);

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, "goodbye"), SyscallFailsWithErrno(EINVAL));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_NAME, buf), SyscallSucceeds());
  EXPECT_STREQ("hello world!", buf);
}

// Once mmap() has been called if there was no name before, there will never be a name
TEST_F(AshmemTest, NoSetNameAfterMap) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, "test"), SyscallFailsWithErrno(EINVAL));
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// A bad pointer passed to set name ioctl will fail
TEST_F(AshmemTest, MalformedName) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, 0), SyscallFailsWithErrno(EFAULT));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, 1234), SyscallFailsWithErrno(EFAULT));
}

// Truncate names with length 256 or greater
TEST_F(AshmemTest, SetNameOverflow) {
  char name[300];
  char buf[300];
  memset(name, 'e', 300);  // Long string of 'e' s
  name[299] = '\0';        // Null terminator

  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, name), SyscallSucceeds());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_NAME, buf), SyscallSucceeds());
  EXPECT_EQ(255, (int)strlen(buf));  // Truncated string
}

// You are not allowed to increase protections
TEST_F(AshmemTest, NoIncreaseProtections) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ), SyscallSucceeds());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_WRITE), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EINVAL));
}

// Returns the permissions of the mapping that contains `addr`, as shown in /proc/self/maps.
std::string MappingPerms(void *addr) {
  std::ifstream maps_file("/proc/self/maps");
  std::stringstream maps;
  maps << maps_file.rdbuf();
  auto mapping = test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(addr), maps.str());
  return mapping ? mapping->perms : "";
}

// Regions can be mapped with `PROT_EXEC`, which the default protection mask allows.
TEST_F(AshmemTest, MapExecutable) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  void *addr = mmap(nullptr, PAGE_SIZE, PROT_READ | PROT_EXEC, MAP_SHARED, fd.get(), 0);
  ASSERT_NE(addr, MAP_FAILED) << strerror(errno);
  EXPECT_EQ(MappingPerms(addr), "r-xs");
  munmap(addr, PAGE_SIZE);
}

// With the `READ_IMPLIES_EXEC` personality, `PROT_READ` implies `PROT_EXEC` in the protection mask,
// so that regions can still be mapped with `PROT_READ`, which then also implies `PROT_EXEC`.
TEST_F(AshmemTest, ReadImpliesExecProtections) {
  int orig_pers = personality(0xffffffff);
  ASSERT_NE(orig_pers, -1);
  auto restore = fit::defer([orig_pers]() { personality(orig_pers); });

  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  // Without `READ_IMPLIES_EXEC`, `PROT_EXEC` can be removed while keeping `PROT_READ`.
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE), SyscallSucceeds());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK),
              SyscallSucceedsWithValue(PROT_READ | PROT_WRITE));

  // A mapping created while `PROT_EXEC` is cleared from the mask cannot later be made executable
  // via `mprotect()`, even with `READ_IMPLIES_EXEC`.
  void *noexec_addr = mmap(nullptr, PAGE_SIZE, PROT_NONE, MAP_SHARED, fd.get(), 0);
  ASSERT_NE(noexec_addr, MAP_FAILED) << strerror(errno);

  // Changing the personality alone doesn't change the mask.
  ASSERT_NE(personality(orig_pers | READ_IMPLIES_EXEC), -1);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK),
              SyscallSucceedsWithValue(PROT_READ | PROT_WRITE));

  ASSERT_THAT(mprotect(noexec_addr, PAGE_SIZE, PROT_READ), SyscallSucceeds());
  EXPECT_EQ(MappingPerms(noexec_addr), "r--s");
  EXPECT_THAT(mprotect(noexec_addr, PAGE_SIZE, PROT_READ | PROT_EXEC),
              SyscallFailsWithErrno(EACCES));
  munmap(noexec_addr, PAGE_SIZE);

  // `PROT_READ` implies `PROT_EXEC`, which the mask doesn't allow.
  void *addr = mmap(nullptr, PAGE_SIZE, PROT_READ, MAP_SHARED, fd.get(), 0);
  EXPECT_EQ(addr, MAP_FAILED);
  EXPECT_EQ(errno, EINVAL);

  // Setting the same mask with `READ_IMPLIES_EXEC` adds `PROT_EXEC`.
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE), SyscallSucceeds());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK),
              SyscallSucceedsWithValue(PROT_READ | PROT_WRITE | PROT_EXEC));

  // The region can now be mapped with `PROT_READ`, and the mapping is executable.
  addr = mmap(nullptr, PAGE_SIZE, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_NE(addr, MAP_FAILED) << strerror(errno);
  EXPECT_EQ(MappingPerms(addr), "r-xs");
  munmap(addr, PAGE_SIZE);
}

// You are allowed to decrease protections, but changes are not retroactive
TEST_F(AshmemTest, DecreaseProtections) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE), SyscallSucceeds());

  const size_t kMapSize = PAGE_SIZE;
  void *addr_rw = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr_rw != MAP_FAILED && addr_rw != nullptr);

  // Decrease protections
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ), SyscallSucceeds());
  void *addr_r = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr_r != MAP_FAILED && addr_r != nullptr);

  // Not retroactive; we can still write through addr_rw
  *(int *)addr_rw = 123;  // This would segfault if changes were retroactive
  EXPECT_EQ(123, *(int *)addr_rw);

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK), SyscallSucceedsWithValue(PROT_READ));

  ASSERT_THAT(munmap(addr_rw, kMapSize), SyscallSucceeds());
  ASSERT_THAT(munmap(addr_r, kMapSize), SyscallSucceeds());
}

// Mapping with protections not allowed by the region will fail
TEST_F(AshmemTest, MapProtectionsAgree) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;

  // PROT_READ | PROT_WRITE
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE), SyscallSucceeds());
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());

  addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());

  addr = mmap(nullptr, kMapSize, PROT_WRITE, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());

  // PROT_READ
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ), SyscallSucceeds());

  addr = mmap(nullptr, kMapSize, PROT_WRITE, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr == MAP_FAILED && errno == EINVAL);
}

// The set protections ioctl will fail on malformed input
TEST_F(AshmemTest, MalformedProtections) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, 8), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, 27), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, 1002), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, "hello"), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, -1), SyscallFailsWithErrno(EINVAL));
}

TEST_F(AshmemTest, MapPrivate) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;

  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0);
  EXPECT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

TEST_F(AshmemTest, MapPrivateAnonymousWithMapShared) {
  // Shared-then-private: MAP_PRIVATE on /dev/ashmem is always anonymous and zero-filled on
  // Linux, so it sees zeroes rather than prior MAP_SHARED writes, and writes in
  // either mapping stay isolated.
  {
    auto fd = CreateRegion(nullptr, PAGE_SIZE);
    auto shared = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0));
    constexpr char kInitial[] = "shared-initial";
    constexpr char kPrivateWrite[] = "private-write";
    constexpr char kSharedUpdate[] = "shared-update";
    memcpy(shared.mapping(), kInitial, sizeof(kInitial));

    auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));
    char zeroes[sizeof(kInitial)] = {};
    EXPECT_EQ(memcmp(priv.mapping(), zeroes, sizeof(zeroes)), 0);

    memcpy(priv.mapping(), kPrivateWrite, sizeof(kPrivateWrite));
    EXPECT_STREQ(static_cast<const char *>(shared.mapping()), kInitial);

    char read_buf[sizeof(kInitial) + 1] = {};
    ASSERT_THAT(pread(fd.get(), read_buf, sizeof(kInitial), 0),
                SyscallSucceedsWithValue(sizeof(kInitial)));
    EXPECT_STREQ(read_buf, kInitial);

    memcpy(shared.mapping(), kSharedUpdate, sizeof(kSharedUpdate));
    EXPECT_STREQ(static_cast<const char *>(priv.mapping()), kPrivateWrite);
  }

  // Private-then-shared: anonymous private mapping stays isolated from a later shared mapping.
  {
    auto fd = CreateRegion(nullptr, PAGE_SIZE);
    auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));
    constexpr char kPrivateOnly[] = "private-only";
    constexpr char kSharedAfter[] = "shared-after";
    memcpy(priv.mapping(), kPrivateOnly, sizeof(kPrivateOnly));

    auto shared = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0));
    char zeroes[sizeof(kPrivateOnly)] = {};
    EXPECT_EQ(memcmp(shared.mapping(), zeroes, sizeof(zeroes)), 0);

    memcpy(shared.mapping(), kSharedAfter, sizeof(kSharedAfter));
    EXPECT_STREQ(static_cast<const char *>(priv.mapping()), kPrivateOnly);

    char read_buf[sizeof(kSharedAfter) + 1] = {};
    ASSERT_THAT(pread(fd.get(), read_buf, sizeof(kSharedAfter), 0),
                SyscallSucceedsWithValue(sizeof(kSharedAfter)));
    EXPECT_STREQ(read_buf, kSharedAfter);
  }
}

TEST_F(AshmemTest, MapPrivatePostMapFdOperations) {
  char name[] = "priv_ops";
  auto fd = CreateRegion(name, PAGE_SIZE);
  auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));
  constexpr char kPrivateData[] = "private-data";
  memcpy(priv.mapping(), kPrivateData, sizeof(kPrivateData));

  // Region size and name are immutable once mapped, including after unshared MAP_PRIVATE.
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 2 * PAGE_SIZE), SyscallFailsWithErrno(EINVAL));
  char new_name[] = "renamed";
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_NAME, new_name), SyscallFailsWithErrno(EINVAL));

  // Pin / unpin / purge succeed before any lazy backing VMO allocation.
  ashmem_pin pin = {.offset = 0, .len = static_cast<uint32_t>(PAGE_SIZE)};
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_WAS_PURGED));

  // lseek() and read() succeed; read() sees zeroed backing memory, not private writes.
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(PAGE_SIZE));
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
  char read_buf[sizeof(kPrivateData)];
  memset(read_buf, 0xff, sizeof(read_buf));
  ASSERT_THAT(read(fd.get(), read_buf, sizeof(read_buf)),
              SyscallSucceedsWithValue(sizeof(read_buf)));
  char zeroes[sizeof(kPrivateData)] = {};
  EXPECT_EQ(memcmp(read_buf, zeroes, sizeof(zeroes)), 0);
  EXPECT_STREQ(static_cast<const char *>(priv.mapping()), kPrivateData);
}

// `read()` on a region that has only been mapped with `MAP_PRIVATE` returns zeros up to the exact
// (possibly non-page-aligned) region size, without over-reading into trailing bytes or later
// iovecs.
TEST_F(AshmemTest, MapPrivateReadIsBoundedByRegionSize) {
  const size_t region_size = PAGE_SIZE + 17;
  auto fd = CreateRegion(nullptr, region_size);
  auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));

  // Zero-length read returns 0 and leaves the destination buffer untouched.
  char sentinel = 0x5a;
  EXPECT_THAT(pread(fd.get(), &sentinel, 0, 0), SyscallSucceedsWithValue(0));
  EXPECT_EQ(sentinel, 0x5a);

  // Full read with `count` much larger than `region_size` (spanning multiple 4 KiB chunks) returns
  // exactly `region_size` zero bytes and leaves trailing bytes untouched.
  const size_t huge_buf_size = 16 * 1024 * 1024;
  auto huge_buf =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(huge_buf_size));
  char *huge_bytes = static_cast<char *>(huge_buf.mapping());
  const size_t check_len = 2 * PAGE_SIZE;
  memset(huge_bytes, 0xff, check_len);
  ASSERT_THAT(pread(fd.get(), huge_bytes, huge_buf_size, 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(region_size)));
  std::string_view zeroed(huge_bytes, region_size);
  EXPECT_EQ(zeroed.find_first_not_of('\0'), std::string_view::npos);
  for (size_t i = region_size; i < check_len; ++i) {
    ASSERT_EQ(static_cast<unsigned char>(huge_bytes[i]), 0xffu) << "byte " << i;
  }

  // `offset == region_size` and `offset > region_size` return 0.
  char tail_buf[16];
  memset(tail_buf, 0xff, sizeof(tail_buf));
  EXPECT_THAT(pread(fd.get(), tail_buf, sizeof(tail_buf), static_cast<off_t>(region_size)),
              SyscallSucceedsWithValue(0));
  EXPECT_THAT(pread(fd.get(), tail_buf, sizeof(tail_buf), static_cast<off_t>(2 * region_size)),
              SyscallSucceedsWithValue(0));
  EXPECT_EQ(static_cast<unsigned char>(tail_buf[0]), 0xffu);

  // Multi-iovec `preadv` where `iov[0]` exactly covers the remaining bytes leaves `iov[1]`
  // untouched.
  constexpr size_t kRemaining = 17;
  char iov0_buf[kRemaining];
  char iov1_buf[32];
  memset(iov0_buf, 0xff, sizeof(iov0_buf));
  memset(iov1_buf, 0xaa, sizeof(iov1_buf));
  struct iovec iov[2] = {
      {.iov_base = iov0_buf, .iov_len = sizeof(iov0_buf)},
      {.iov_base = iov1_buf, .iov_len = sizeof(iov1_buf)},
  };
  ASSERT_THAT(preadv(fd.get(), iov, 2, static_cast<off_t>(region_size - kRemaining)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kRemaining)));
  std::string_view iov0_view(iov0_buf, sizeof(iov0_buf));
  EXPECT_EQ(iov0_view.find_first_not_of('\0'), std::string_view::npos);
  for (size_t i = 0; i < sizeof(iov1_buf); ++i) {
    ASSERT_EQ(static_cast<unsigned char>(iov1_buf[i]), 0xaau) << "iov1 byte " << i;
  }
}

// A `MAP_PRIVATE` ashmem mapping created while `PROT_EXEC` is cleared from the
// protection mask cannot later be made executable via `mprotect()`, even with `READ_IMPLIES_EXEC`.
TEST_F(AshmemTest, MapPrivateNoExecMaskBlocksMprotectExec) {
  int orig_pers = personality(0xffffffff);
  ASSERT_NE(orig_pers, -1);
  auto restore = fit::defer([orig_pers]() { personality(orig_pers); });

  auto noexec_fd = CreateRegion(nullptr, PAGE_SIZE);
  ASSERT_THAT(ioctl(noexec_fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE),
              SyscallSucceeds());

  auto noexec_mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_NONE, MAP_PRIVATE, noexec_fd.get(), 0));

  EXPECT_THAT(mprotect(noexec_mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC),
              SyscallFailsWithErrno(EACCES));

  ASSERT_NE(personality(orig_pers | READ_IMPLIES_EXEC), -1);
  ASSERT_THAT(mprotect(noexec_mapping.mapping(), PAGE_SIZE, PROT_READ), SyscallSucceeds());
  EXPECT_EQ(MappingPerms(noexec_mapping.mapping()), "r--p");
  EXPECT_THAT(mprotect(noexec_mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC),
              SyscallFailsWithErrno(EACCES));

  ASSERT_NE(personality(orig_pers), -1);
  auto exec_fd = CreateRegion(nullptr, PAGE_SIZE);
  auto exec_mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, MAP_PRIVATE, exec_fd.get(), 0));
  ASSERT_THAT(mprotect(exec_mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC),
              SyscallSucceeds());
  EXPECT_EQ(MappingPerms(exec_mapping.mapping()), "r-xp");
}

// If the first `MAP_SHARED` fails inside `mm::map_memory()`, the ashmem region must remain
// unmapped without pinning a backing VMO to the old size, so `ASHMEM_SET_SIZE` can grow it.
TEST_F(AshmemTest, FailedFirstMapSharedAllowsSetSizeResize) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);

  auto blocker = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_THAT(test_helper::ScopedMMap::MMap(blocker.mapping(), PAGE_SIZE, PROT_READ | PROT_WRITE,
                                            MAP_SHARED | MAP_FIXED_NOREPLACE, fd.get(), 0),
              SyscallResultIsErrno(EEXIST));

  const size_t new_size = 2 * PAGE_SIZE;
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, new_size), SyscallSucceeds());

  auto shared = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, new_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0));
  constexpr char kPage2Data[] = "page2-ok";
  memcpy(static_cast<char *>(shared.mapping()) + PAGE_SIZE, kPage2Data, sizeof(kPage2Data));

  ASSERT_THAT(lseek(fd.get(), static_cast<off_t>(PAGE_SIZE), SEEK_SET),
              SyscallSucceedsWithValue(static_cast<off_t>(PAGE_SIZE)));
  char read_buf[sizeof(kPage2Data) + 1] = {};
  ASSERT_THAT(read(fd.get(), read_buf, sizeof(kPage2Data)),
              SyscallSucceedsWithValue(sizeof(kPage2Data)));
  EXPECT_STREQ(read_buf, kPage2Data);
}

#if defined(__LP64__)
// A `MAP_PRIVATE` ashmem mapping rejects `offset + mapping_size` overflow identically to
// `MAP_SHARED`. On 32-bit targets `mmap2` takes a 32-bit page offset, so `offset * PAGE_SIZE`
// cannot overflow 64-bit `u64`.
TEST_F(AshmemTest, MapPrivateOffsetOverflow) {
  const off_t kOverflowOffset = -static_cast<off_t>(PAGE_SIZE);

  auto shared_fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  auto shared = test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE,
                                              MAP_SHARED, shared_fd.get(), kOverflowOffset);
  ASSERT_THAT(shared, SyscallResultIsErrno(::testing::AnyOf(ENOMEM, EOVERFLOW)));
  const int expected_errno = shared.error_value();

  auto private_fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  for (size_t length : {static_cast<size_t>(PAGE_SIZE), size_t{1}}) {
    SCOPED_TRACE(::testing::Message() << "length=" << length);
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, length, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                                              private_fd.get(), kOverflowOffset),
                SyscallResultIsErrno(expected_errno));
  }
}
#endif  // defined(__LP64__)

// `MAP_PRIVATE` ashmem mappings are private anonymous memory, so `MADV_DONTNEED` discards their
// pages and they read as zeros afterwards.
TEST_F(AshmemTest, MapPrivateMadviseDontNeedZeroes) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));
  memset(priv.mapping(), 0xa5, PAGE_SIZE);

  ASSERT_THAT(madvise(priv.mapping(), PAGE_SIZE, MADV_DONTNEED), SyscallSucceeds());

  std::string_view contents(static_cast<const char *>(priv.mapping()), PAGE_SIZE);
  EXPECT_EQ(contents.find_first_not_of('\0'), std::string_view::npos);
}

// `MADV_FREE` is only valid on private anonymous memory, which `MAP_PRIVATE` ashmem mappings are.
TEST_F(AshmemTest, MapPrivateMadviseFree) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));
  memset(priv.mapping(), 0xa5, PAGE_SIZE);

  EXPECT_THAT(madvise(priv.mapping(), PAGE_SIZE, MADV_FREE), SyscallSucceeds());
}

// Reads `field_name` from `path` (in the format of `/proc/<pid>/status`) until it is at least
// `min_kb`, and returns the last value read. Memory stats can be served from a short-lived cache,
// so a single read may not reflect pages that were just faulted in.
std::optional<size_t> PollFieldUntilAtLeastKb(const std::string &path, std::string_view field_name,
                                              size_t min_kb) {
  const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
  std::optional<size_t> value;
  do {
    value = test_helper::GetStatusFieldInKb(path, field_name);
    if (!value.has_value() || *value >= min_kb) {
      break;
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(100));
  } while (std::chrono::steady_clock::now() < deadline);
  return value;
}

// The resident pages of a `MAP_PRIVATE` ashmem mapping are counted as anonymous memory in
// `/proc/self/status` and `/proc/self/smaps_rollup`.
TEST_F(AshmemTest, MapPrivateCountsAsAnonymousRss) {
  const size_t size = 256 * PAGE_SIZE;
  const size_t size_kb = size / 1024;
  auto fd = CreateRegion(nullptr, size);
  auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));

  auto rss_anon_before = test_helper::GetStatusFieldInKb("/proc/self/status", "RssAnon");
  ASSERT_TRUE(rss_anon_before.has_value());
  auto anonymous_before = test_helper::GetStatusFieldInKb("/proc/self/smaps_rollup", "Anonymous");
  ASSERT_TRUE(anonymous_before.has_value());

  memset(priv.mapping(), 0xa5, size);

  // Only require half of the mapping, to tolerate unrelated changes in the anonymous memory of the
  // test process between the reads.
  auto rss_anon_after =
      PollFieldUntilAtLeastKb("/proc/self/status", "RssAnon", *rss_anon_before + size_kb / 2);
  ASSERT_TRUE(rss_anon_after.has_value());
  EXPECT_GE(*rss_anon_after, *rss_anon_before + size_kb / 2);
  auto anonymous_after = PollFieldUntilAtLeastKb("/proc/self/smaps_rollup", "Anonymous",
                                                 *anonymous_before + size_kb / 2);
  ASSERT_TRUE(anonymous_after.has_value());
  EXPECT_GE(*anonymous_after, *anonymous_before + size_kb / 2);
}

// Mapping an ashmem region with `MAP_FIXED` over the mapping of an AIO context replaces that
// mapping, as for any other mapping.
TEST_F(AshmemTest, MapFixedOverAioContextMapping) {
  for (int flags : {MAP_PRIVATE, MAP_SHARED}) {
    SCOPED_TRACE(::testing::Message() << "flags=" << flags);
    aio_context_t ctx = 0;
    if (syscall(SYS_io_setup, 1, &ctx) != 0) {
      if (!test_helper::IsStarnix() && errno == ENOSYS) {
        GTEST_SKIP() << "io_setup is not supported on this kernel.";
      }
      FAIL() << "io_setup failed: " << strerror(errno);
    }
    auto cleanup_aio = fit::defer([&] { syscall(SYS_io_destroy, ctx); });

    // The AIO context id is the address of its mapping.
    std::ifstream maps_file("/proc/self/maps");
    std::stringstream maps;
    maps << maps_file.rdbuf();
    auto aio_mapping = test_helper::find_memory_mapping(static_cast<uintptr_t>(ctx), maps.str());
    ASSERT_TRUE(aio_mapping.has_value());
    ASSERT_EQ(aio_mapping->start, static_cast<uintptr_t>(ctx));
    const size_t size = aio_mapping->end - aio_mapping->start;

    auto fd = CreateRegion(nullptr, size);
    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(reinterpret_cast<void *>(aio_mapping->start), size,
                                      PROT_READ | PROT_WRITE, flags | MAP_FIXED, fd.get(), 0));
    EXPECT_EQ(reinterpret_cast<uintptr_t>(mapping.mapping()), aio_mapping->start);
    EXPECT_EQ(MappingPerms(mapping.mapping()), flags == MAP_SHARED ? "rw-s" : "rw-p");

    // The region is mapped, so file operations on it are allowed.
    EXPECT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(static_cast<off_t>(size)));
  }
}

// No fileops are allowed until after the region has been mapped
TEST_F(AshmemTest, NoFileOpBeforeMap) {
  char in[] = "hello world!";
  char out[256];
  auto fd = CreateRegion(nullptr, PAGE_SIZE);

  EXPECT_THAT(write(fd.get(), in, sizeof(in)), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(read(fd.get(), out, sizeof(in)), SyscallFailsWithErrno(EBADF));
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallFailsWithErrno(EBADF));
}

// Writing fails no matter what
TEST_F(AshmemTest, WriteFileOp) {
  char in[] = "hello world!";
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(write(fd.get(), in, sizeof(in)), SyscallFailsWithErrno(EINVAL));
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Read() is okay after mapping
TEST_F(AshmemTest, ReadFileOp) {
  char in[] = "hello world!";
  char out[256] = {0};
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;

  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  strcpy((char *)addr, in);

  EXPECT_THAT(read(fd.get(), out, sizeof(in)), SyscallSucceedsWithValue(sizeof(in)));
  EXPECT_STREQ(out, in);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Lseek()-- adapted from android KernelLibcutilsTest
// [   Zero   ][       Data        ][   Zero   ]
TEST_F(AshmemTest, LseekFileOp) {
  auto fd = CreateRegion(nullptr, 4 * PAGE_SIZE);

  const size_t kMapSize = 4 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  uint8_t *data = (uint8_t *)addr;

  // Initialize ashmem

  memset(data, 0, PAGE_SIZE);
  memset(data + PAGE_SIZE, 1, 2 * PAGE_SIZE);
  memset(data + 3 * PAGE_SIZE, 0, PAGE_SIZE);

  EXPECT_THAT(lseek(fd.get(), 99, SEEK_SET), SyscallSucceedsWithValue(99));
  EXPECT_THAT(lseek(fd.get(), PAGE_SIZE, SEEK_CUR), SyscallSucceedsWithValue(PAGE_SIZE + 99));
  // 0, SEEK_DATA
  EXPECT_THAT(lseek(fd.get(), -99, SEEK_CUR), SyscallSucceedsWithValue(PAGE_SIZE));
  // PAGE_SIZE, SEEK_HOLE
  EXPECT_THAT(lseek(fd.get(), 2 * PAGE_SIZE, SEEK_CUR), SyscallSucceedsWithValue(3 * PAGE_SIZE));
  EXPECT_THAT(lseek(fd.get(), -99, SEEK_END), SyscallSucceedsWithValue(4 * PAGE_SIZE - 99));
  EXPECT_THAT(lseek(fd.get(), static_cast<int>(-1 * PAGE_SIZE), SEEK_CUR),
              SyscallSucceedsWithValue(3 * PAGE_SIZE - 99));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Can read() without PROT_READ
TEST_F(AshmemTest, ReadFileOpProt) {
  char in[] = "hello world!";
  char out[256] = {0};
  auto fd = CreateRegion(nullptr, PAGE_SIZE);

  int status = ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_WRITE | PROT_EXEC);
  ASSERT_EQ(0, status);

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  strcpy((char *)addr, in);

  EXPECT_THAT(read(fd.get(), out, sizeof(in)), SyscallSucceedsWithValue(sizeof(in)));
  EXPECT_STREQ(out, in);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// File offset for read and lseek is local per ashmem region
TEST_F(AshmemTest, FileOffsetLocal) {
  char in[] = "hello world!";
  char out_1[256] = {0};
  char out_2[256] = {0};
  auto fd_1 = CreateRegion(nullptr, PAGE_SIZE);
  auto fd_2 = CreateRegion(nullptr, PAGE_SIZE);

  const size_t kMapSize = PAGE_SIZE;
  void *addr_1 = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd_1.get(), 0);
  ASSERT_TRUE(addr_1 != MAP_FAILED && addr_1 != nullptr);
  void *addr_2 = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd_2.get(), 0);
  ASSERT_TRUE(addr_2 != MAP_FAILED && addr_2 != nullptr);

  strcpy((char *)addr_1, in);
  strcpy((char *)addr_2, in);

  // 1) "hello world"
  //          ^
  // 2) "hello world"
  //     ^
  ASSERT_THAT(lseek(fd_1.get(), 6, SEEK_CUR), SyscallSucceedsWithValue(6));

  // Read and fill output buffers
  ASSERT_THAT(read(fd_2.get(), out_2, 5), SyscallSucceedsWithValue(5));
  ASSERT_THAT(read(fd_1.get(), out_1, 5), SyscallSucceedsWithValue(5));

  EXPECT_STREQ(out_1, "world");
  EXPECT_STREQ(out_2, "hello");

  ASSERT_THAT(munmap(addr_1, kMapSize), SyscallSucceeds());
  ASSERT_THAT(munmap(addr_2, kMapSize), SyscallSucceeds());
}

// fstat() reports zero size for an ashmem region no matter what
TEST_F(AshmemTest, StSizeAlwaysZero) {
  struct stat st;
  auto fd = CreateRegion(nullptr, PAGE_SIZE);

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(0, st.st_size);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// No pinning permitted unless previously mapped
TEST_F(AshmemTest, NoPinBeforeMap) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};

  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin), SyscallFailsWithErrno(EINVAL));

  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Ashmem regions can still be pinned & unpinned even when not mapped
TEST_F(AshmemTest, PinAfterMunmap) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
}

// Ashmem regions are pinned by default
TEST_F(AshmemTest, DefaultPin) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};

  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Create a region with two unpinned sub-regions and verify the state
//      [  Unpin   ][        Pin        ][  Unpin   ]
TEST_F(AshmemTest, BasicPinBehavior) {
  ashmem_pin pin_left = {.offset = 0, .len = PAGE_SIZE};
  ashmem_pin pin_right = {.offset = 3 * PAGE_SIZE, .len = PAGE_SIZE};
  ashmem_pin pin_middle = {.offset = PAGE_SIZE, .len = 2 * PAGE_SIZE};

  auto fd = CreateRegion(nullptr, 4 * PAGE_SIZE);
  const size_t kMapSize = 4 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin_left),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin_right),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin_left),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin_middle),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin_right),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Fail to pin, unpin, and get the state of a region out of bounds
TEST_F(AshmemTest, NoPinOutOfBounds) {
  ashmem_pin pin_out_of_bounds = {.offset = 2 * PAGE_SIZE, .len = PAGE_SIZE};
  ashmem_pin pin_overflow = {.offset = 0, .len = 2 * PAGE_SIZE};

  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin_out_of_bounds), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin_out_of_bounds), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin_out_of_bounds),
              SyscallFailsWithErrno(EINVAL));

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin_overflow), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin_overflow), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin_overflow), SyscallFailsWithErrno(EINVAL));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Fail to pin, unpin, and get the state of a misaligned region
TEST_F(AshmemTest, NoPinMisaligned) {
  ashmem_pin pin = {.offset = 1, .len = PAGE_SIZE};

  auto fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  const size_t kMapSize = 2 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin), SyscallFailsWithErrno(EINVAL));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Overlap a bunch of pins and unpins
//
//  (3)   [   U   ]                  [   U   ]                           [U]
//  (2)         [             ]         [                   ]
//  (1)   [ ][ ][ ][ ][U][U][U][U][U][U][U][U][U][ ][ ][ ][U][ ][ ][ ][ ][ ][ ][ ][ ]
//         0           4              9             14              19             24
//
//  --->  [   U   ][          ][       U     ][                         ][U][       ]
//
TEST_F(AshmemTest, MessyPinning) {
  // Data corresponding to ioctl command arguments of each round
  ashmem_pin_op rounds[] = {
      // Round #1
      {.range = {.offset = 0, .len = 4 * PAGE_SIZE},
       .op = ASHMEM_PIN,
       .expected = ASHMEM_NOT_PURGED},
      {.range = {.offset = 4 * PAGE_SIZE, .len = 9 * PAGE_SIZE},
       .op = ASHMEM_UNPIN,
       .expected = ASHMEM_IS_UNPINNED},
      {.range = {.offset = 13 * PAGE_SIZE, .len = 3 * PAGE_SIZE},
       .op = ASHMEM_PIN,
       .expected = ASHMEM_NOT_PURGED},
      {.range = {.offset = 16 * PAGE_SIZE, .len = PAGE_SIZE},
       .op = ASHMEM_UNPIN,
       .expected = ASHMEM_IS_UNPINNED},
      {.range = {.offset = 17 * PAGE_SIZE, .len = 8 * PAGE_SIZE},
       .op = ASHMEM_PIN,
       .expected = ASHMEM_NOT_PURGED},

      // Round #2
      {.range = {.offset = 2 * PAGE_SIZE, .len = 5 * PAGE_SIZE},
       .op = ASHMEM_PIN,
       .expected = ASHMEM_NOT_PURGED},
      {.range = {.offset = 10 * PAGE_SIZE, .len = 7 * PAGE_SIZE},
       .op = ASHMEM_PIN,
       .expected = ASHMEM_NOT_PURGED},

      // Round #3
      {.range = {.offset = 0, .len = 3 * PAGE_SIZE},
       .op = ASHMEM_UNPIN,
       .expected = ASHMEM_IS_UNPINNED},
      {.range = {.offset = 9 * PAGE_SIZE, .len = 3 * PAGE_SIZE},
       .op = ASHMEM_UNPIN,
       .expected = ASHMEM_IS_UNPINNED},
      {.range = {.offset = 21 * PAGE_SIZE, .len = PAGE_SIZE},
       .op = ASHMEM_UNPIN,
       .expected = ASHMEM_IS_UNPINNED},
  };

  ashmem_pin_op verify[] = {
      {.range = {.offset = 0, .len = 3 * PAGE_SIZE},
       .op = ASHMEM_GET_PIN_STATUS,
       .expected = ASHMEM_IS_UNPINNED},
      {.range = {.offset = 3 * PAGE_SIZE, .len = 4 * PAGE_SIZE},
       .op = ASHMEM_GET_PIN_STATUS,
       .expected = ASHMEM_IS_PINNED},
      {.range = {.offset = 7 * PAGE_SIZE, .len = 5 * PAGE_SIZE},
       .op = ASHMEM_GET_PIN_STATUS,
       .expected = ASHMEM_IS_UNPINNED},
      {.range = {.offset = 12 * PAGE_SIZE, .len = 9 * PAGE_SIZE},
       .op = ASHMEM_GET_PIN_STATUS,
       .expected = ASHMEM_IS_PINNED},
      {.range = {.offset = 21 * PAGE_SIZE, .len = PAGE_SIZE},
       .op = ASHMEM_GET_PIN_STATUS,
       .expected = ASHMEM_IS_UNPINNED},
      {.range = {.offset = 22 * PAGE_SIZE, .len = 3 * PAGE_SIZE},
       .op = ASHMEM_GET_PIN_STATUS,
       .expected = ASHMEM_IS_PINNED},
  };

  auto fd = CreateRegion(nullptr, 25 * PAGE_SIZE);
  const size_t kMapSize = 25 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  // Apply pins and unpins
  for (const auto &operation : rounds) {
    ASSERT_THAT(ioctl(fd.get(), operation.op, &operation.range),
                SyscallSucceedsWithValue(operation.expected));
  }

  // Verify all ranges
  for (const auto &operation : verify) {
    EXPECT_THAT(ioctl(fd.get(), operation.op, &operation.range),
                SyscallSucceedsWithValue(operation.expected));
  }

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// ASHMEM_GET_PIN_STATUS is sensitive to overlap
TEST_F(AshmemTest, PinStatusOverlap) {
  ashmem_pin pin_left = {.offset = 0, .len = PAGE_SIZE};
  ashmem_pin pin_total = {.offset = 0, .len = 2 * PAGE_SIZE};

  auto fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  const size_t kMapSize = 2 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin_left),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin_total),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Unsigned integer overflow with pin logic
TEST_F(AshmemTest, PinUnsignedOverflow) {
  ashmem_pin pin = {.offset = 2 * PAGE_SIZE, .len = (uint32_t)1048575 * PAGE_SIZE};

  auto fd = CreateRegion(nullptr, 4 * PAGE_SIZE);
  const size_t kMapSize = 4 * PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  int status = ioctl(fd.get(), ASHMEM_PIN, &pin);
  EXPECT_EQ(-1, status);
  EXPECT_EQ(EFAULT, errno);
  status = ioctl(fd.get(), ASHMEM_UNPIN, &pin);
  EXPECT_EQ(-1, status);
  EXPECT_EQ(EFAULT, errno);
  status = ioctl(fd.get(), ASHMEM_GET_PIN_STATUS, &pin);
  EXPECT_EQ(-1, status);
  EXPECT_EQ(EFAULT, errno);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// No purging permitted unless previously mapped
TEST_F(AshmemTest, NoPurgeBeforeMap) {
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr), SyscallFailsWithErrno(EINVAL));
}

// Basic memory purge functionality
TEST_F(AshmemTest, Purge) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_WAS_PURGED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Purge when no intervals are unpinned
TEST_F(AshmemTest, PinAndPurge) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};
  const size_t kMapSize = PAGE_SIZE;
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Unpinning a purged region
TEST_F(AshmemTest, PugeAndUnpin) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Purge a region, pin it, then try to purge it again
TEST_F(AshmemTest, PurgeTwice) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_WAS_PURGED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Purge a region which is half unpinned
TEST_F(AshmemTest, PurgeOverlap) {
  ashmem_pin pin_left = {.offset = 0, .len = PAGE_SIZE};
  ashmem_pin pin_right = {.offset = PAGE_SIZE, .len = PAGE_SIZE};
  ashmem_pin pin_total = {.offset = 0, .len = 2 * PAGE_SIZE};

  auto fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin_left),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin_right), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));

  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin_total), SyscallSucceedsWithValue(ASHMEM_WAS_PURGED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin_left), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Purged regions are zeroed out
TEST_F(AshmemTest, PurgeIsZeroed) {
  char in[] = "hello world!";
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};

  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
  char *out = (char *)addr;

  // Fill with data
  strcpy(out, in);
  // Verify
  EXPECT_STREQ(in, out);

  // Purge region
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin), SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));

  // Verify data has been zeroed out
  for (size_t i = 0; i < sizeof(in); i++) {
    EXPECT_EQ('\0', out[i]);
  }

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Input to a getter command is ignored
TEST_F(AshmemTest, IgnoreGetterInput) {
  ashmem_pin pin = {.offset = 0, .len = PAGE_SIZE};

  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_WRITE), SyscallSucceeds());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin), SyscallSucceeds());

  // Protections
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK, 10), SyscallSucceedsWithValue(PROT_WRITE));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_PROT_MASK, "hello"), SyscallSucceedsWithValue(PROT_WRITE));

  // Size
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE, 10), SyscallSucceedsWithValue(PAGE_SIZE));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE, "hello"), SyscallSucceedsWithValue(PAGE_SIZE));

  // Purge
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, 10),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, "hello"),
              SyscallSucceedsWithValue(ASHMEM_IS_PINNED));

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Fork, child writes data, parent reads
TEST_F(AshmemTest, Fork) {
  char input[] = "hello world!";
  auto fd = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *parent_map = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(parent_map != MAP_FAILED && parent_map != nullptr);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    void *child_map = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
    ASSERT_TRUE(child_map != MAP_FAILED && child_map != nullptr);
    char *shared_msg = (char *)child_map;
    strcpy(shared_msg, input);
    shared_msg[sizeof(input)] = '\0';
    ASSERT_THAT(munmap(child_map, kMapSize), SyscallSucceeds());
  });

  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_STREQ((char *)parent_map, input);
  ASSERT_THAT(munmap(parent_map, kMapSize), SyscallSucceeds());
}

// Fork, fail to set size in parent after child maps the region
TEST_F(AshmemTest, ForkSetSize) {
  auto fd = Open();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 2 * PAGE_SIZE), SyscallSucceeds());
    const size_t kMapSize = 2 * PAGE_SIZE;
    void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
    ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
    ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
  });

  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 3 * PAGE_SIZE), SyscallFailsWithErrno(EINVAL));
}

// Fork, child purges memory, parent can see it has been purged
TEST_F(AshmemTest, ForkPurge) {
  ashmem_pin pin_left = {.offset = 0, .len = PAGE_SIZE};
  ashmem_pin pin_right = {.offset = PAGE_SIZE, .len = PAGE_SIZE};

  auto fd = CreateRegion(nullptr, 2 * PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *parent_map = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(parent_map != MAP_FAILED && parent_map != nullptr);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_UNPIN, &pin_left),
              SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(ioctl(fd.get(), ASHMEM_PURGE_ALL_CACHES, nullptr),
                SyscallSucceedsWithValue(ASHMEM_IS_UNPINNED));
  });

  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin_left), SyscallSucceedsWithValue(ASHMEM_WAS_PURGED));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_PIN, &pin_right), SyscallSucceedsWithValue(ASHMEM_NOT_PURGED));
  ASSERT_THAT(munmap(parent_map, kMapSize), SyscallSucceeds());
}

// Fork, child reduces permissions, parent is affected
TEST_F(AshmemTest, ForkProt) {
  auto fd = CreateRegion(0, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr_rw = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr_rw != MAP_FAILED && addr_rw != nullptr);
  ASSERT_THAT(munmap(addr_rw, kMapSize), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess(
      [&] { ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ), SyscallSucceeds()); });

  ASSERT_TRUE(helper.WaitForChildren());

  // Another map fails
  addr_rw = mmap(nullptr, 2 * PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr_rw == MAP_FAILED);

  // Reduced prot map succeeds
  void *addr_r = mmap(nullptr, kMapSize, PROT_READ, MAP_SHARED, fd.get(), 0);
  EXPECT_TRUE(addr_r != MAP_FAILED && addr_r != nullptr);
  ASSERT_THAT(munmap(addr_r, kMapSize), SyscallSucceeds());
}

// Fork, child lseeks, parent is affected
TEST_F(AshmemTest, ForkLseek) {
  char in[] = "hello world";
  char out[256] = {0};
  auto fd = CreateRegion(0, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  strcpy((char *)addr, in);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] { ASSERT_THAT(lseek(fd.get(), 6, SEEK_CUR), SyscallSucceeds()); });

  ASSERT_TRUE(helper.WaitForChildren());
  ASSERT_THAT(read(fd.get(), out, 5), SyscallSucceedsWithValue(5));

  EXPECT_STREQ("world", out);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Fork, child writes, parent calls read()
TEST_F(AshmemTest, ForkRead) {
  char in[] = "hello world";
  char out[256] = {0};
  auto fd = CreateRegion(0, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] { strcpy((char *)addr, in); });

  ASSERT_TRUE(helper.WaitForChildren());
  ASSERT_THAT(read(fd.get(), out, 5), SyscallSucceedsWithValue(5));

  EXPECT_STREQ("hello", out);

  ASSERT_THAT(munmap(addr, kMapSize), SyscallSucceeds());
}

// Ashmem regions are backed by independent VMOs
TEST_F(AshmemTest, DistinctAshmemVMO) {
  auto fd_1 = CreateRegion(nullptr, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr_1 = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd_1.get(), 0);
  ASSERT_TRUE(addr_1 != MAP_FAILED && addr_1 != nullptr);
  int *data_1 = (int *)addr_1;

  auto fd_2 = CreateRegion(nullptr, PAGE_SIZE);
  void *addr_2 = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd_2.get(), 0);
  ASSERT_TRUE(addr_2 != MAP_FAILED && addr_2 != nullptr);
  int *data_2 = (int *)addr_2;

  *data_1 = 1;
  *data_2 = 2;

  EXPECT_EQ(1, *data_1);
  EXPECT_EQ(2, *data_2);

  ASSERT_THAT(munmap(addr_1, kMapSize), SyscallSucceeds());
  ASSERT_THAT(munmap(addr_2, kMapSize), SyscallSucceeds());
}

// Ashmem inode number is hidden from fstat()
TEST_F(AshmemTest, HiddenInos) {
  auto fd_1 = Open();
  auto fd_2 = Open();

  struct stat st_1;
  struct stat st_2;

  ASSERT_THAT(fstat(fd_1.get(), &st_1), SyscallSucceeds());
  ASSERT_THAT(fstat(fd_2.get(), &st_2), SyscallSucceeds());

  EXPECT_EQ(st_1.st_ino, st_2.st_ino);
}

TEST_F(AshmemTest, DistinctFileIDs) {
  auto fd_1 = Open();
  auto fd_2 = Open();

  long ino_1;
  long ino_2;

  ASSERT_THAT(ioctl(fd_1.get(), ASHMEM_GET_FILE_ID, &ino_1), SyscallSucceeds());
  ASSERT_THAT(ioctl(fd_2.get(), ASHMEM_GET_FILE_ID, &ino_2), SyscallSucceeds());

  EXPECT_NE(ino_1, ino_2);
}

TEST_F(AshmemTest, MalformedFileIDs) {
  auto fd = Open();
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_FILE_ID, 0), SyscallFailsWithErrno(EFAULT));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_FILE_ID, 10), SyscallFailsWithErrno(EFAULT));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_FILE_ID, "hello"), SyscallFailsWithErrno(EFAULT));
}

// Ashmem region name written as entry to /proc/<pid>/maps
TEST_F(AshmemTest, ProcMaps) {
  char name[] = "hello";
  auto fd = CreateRegion(name, PAGE_SIZE);
  const size_t kMapSize = PAGE_SIZE;
  void *addr = mmap(nullptr, kMapSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_TRUE(addr != MAP_FAILED && addr != nullptr);
  auto unmap = fit::defer([&] { EXPECT_THAT(munmap(addr, kMapSize), SyscallSucceeds()); });

  std::ifstream proc_maps("/proc/self/maps", std::ios::in);
  ASSERT_TRUE(proc_maps.good());

  std::string line;
  bool has_ashmap = false;

  while (getline(proc_maps, line)) {
    if (cpp23::contains(line, "/dev/ashmem/hello")) {
      EXPECT_EQ(line.find('\0'), std::string::npos);
      EXPECT_TRUE(cpp20::ends_with(std::string_view(line), "/dev/ashmem/hello") ||
                  cpp20::ends_with(std::string_view(line), "/dev/ashmem/hello (deleted)"))
          << line;
      has_ashmap = true;
      break;
    }
  }

  EXPECT_TRUE(has_ashmap);
}

std::optional<test_helper::MemoryMappingExt> FindSmapsEntry(void *addr) {
  std::ifstream proc_smaps("/proc/self/smaps", std::ios::in);
  if (!proc_smaps.good()) {
    return std::nullopt;
  }
  std::ostringstream smaps_buf;
  smaps_buf << proc_smaps.rdbuf();
  return test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(addr), smaps_buf.str());
}

int SetVmaAnonName(void *addr, size_t length, const char *name) {
  return prctl(PR_SET_VMA, static_cast<unsigned long>(PR_SET_VMA_ANON_NAME), addr, length, name);
}

TEST_F(AshmemTest, ProtMaskWithoutExecOmitsMayExec) {
  char name[] = "exec_mask_test";
  auto fd = CreateRegion(name, PAGE_SIZE);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE), SyscallSucceeds());

  for (int map_flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(map_flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, map_flags, fd.get(), 0));

    auto check_non_exec = [&] {
      auto smaps_entry = FindSmapsEntry(mapping.mapping());
      ASSERT_NE(smaps_entry, std::nullopt);
      EXPECT_TRUE(smaps_entry->ContainsFlag("mw"));
      EXPECT_FALSE(smaps_entry->ContainsFlag("me"));

      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC),
                  SyscallFailsWithErrno(EACCES));
    };

    ASSERT_NO_FATAL_FAILURE(check_non_exec());

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] { ASSERT_NO_FATAL_FAILURE(check_non_exec()); });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

TEST_F(AshmemTest, ProtMaskWithExecPreservesMayExec) {
  for (int map_flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(map_flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    char name[] = "exec_allowed_test";
    auto fd = CreateRegion(name, PAGE_SIZE);
    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, map_flags, fd.get(), 0));

    auto smaps_entry = FindSmapsEntry(mapping.mapping());
    ASSERT_NE(smaps_entry, std::nullopt);
    EXPECT_TRUE(smaps_entry->ContainsFlag("mw"));
    EXPECT_TRUE(smaps_entry->ContainsFlag("me"));

    // Narrowing the protection mask after `mmap` does not restrict existing mappings.
    ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ | PROT_WRITE), SyscallSucceeds());

    smaps_entry = FindSmapsEntry(mapping.mapping());
    ASSERT_NE(smaps_entry, std::nullopt);
    EXPECT_TRUE(smaps_entry->ContainsFlag("me"));
    EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC), SyscallSucceeds());
  }
}

TEST_F(AshmemTest, MprotectCannotBypassProtMask) {
  char name[] = "prot_mask_test";
  auto fd = CreateRegion(name, PAGE_SIZE);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ), SyscallSucceeds());

  for (int map_flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(map_flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, map_flags, fd.get(), 0));

    std::ifstream proc_smaps("/proc/self/smaps", std::ios::in);
    ASSERT_TRUE(proc_smaps.good());
    std::ostringstream smaps_buf;
    smaps_buf << proc_smaps.rdbuf();
    auto smaps_entry = test_helper::find_memory_mapping_ext(
        reinterpret_cast<uintptr_t>(mapping.mapping()), smaps_buf.str());
    ASSERT_NE(smaps_entry, std::nullopt);
    EXPECT_FALSE(smaps_entry->ContainsFlag("mw"));
    EXPECT_FALSE(smaps_entry->ContainsFlag("me"));

    EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_WRITE),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));
  }
}

TEST_F(AshmemTest, SetVmaAnonNameRejectedWithEbadf) {
  auto probe = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  const int probe_result = SetVmaAnonName(probe.mapping(), PAGE_SIZE, "probe");
  const int probe_error = errno;
  if (!test_helper::IsStarnix() && probe_result != 0 && probe_error == EINVAL) {
    GTEST_SKIP() << "PR_SET_VMA_ANON_NAME needs CONFIG_ANON_VMA_NAME.";
  }
  ASSERT_EQ(probe_result, 0) << strerror(probe_error);

  char name[] = "ashmem_vma_name_test";
  auto fd = CreateRegion(name, PAGE_SIZE);
  for (int map_flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(map_flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, map_flags, fd.get(), 0));

    EXPECT_THAT(SetVmaAnonName(mapping.mapping(), PAGE_SIZE, "renamed"),
                SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(SetVmaAnonName(mapping.mapping(), PAGE_SIZE, nullptr),
                SyscallFailsWithErrno(EBADF));

    std::ifstream proc_maps("/proc/self/maps", std::ios::in);
    ASSERT_TRUE(proc_maps.good());
    std::ostringstream maps_buf;
    maps_buf << proc_maps.rdbuf();
    auto entry = test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(mapping.mapping()),
                                                  maps_buf.str());
    ASSERT_NE(entry, std::nullopt);
    EXPECT_TRUE(cpp23::contains(entry->pathname, "/dev/ashmem/ashmem_vma_name_test"));
    EXPECT_FALSE(cpp23::contains(entry->pathname, "renamed"));
  }
}

TEST_F(AshmemTest, MprotectCannotUpgradeProtNoneToReadable) {
  char name[] = "prot_none_test";
  auto fd = CreateRegion(name, PAGE_SIZE);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_NONE), SyscallSucceeds());

  for (int map_flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(map_flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_NONE, map_flags, fd.get(), 0));

    auto verify = [&] {
      auto smaps_entry = FindSmapsEntry(mapping.mapping());
      ASSERT_NE(smaps_entry, std::nullopt);
      EXPECT_FALSE(smaps_entry->ContainsFlag("mr"));
      EXPECT_FALSE(smaps_entry->ContainsFlag("mw"));
      EXPECT_FALSE(smaps_entry->ContainsFlag("me"));

      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ), SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_WRITE),
                  SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_EXEC), SyscallFailsWithErrno(EACCES));
    };

    ASSERT_NO_FATAL_FAILURE(verify());

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] { ASSERT_NO_FATAL_FAILURE(verify()); });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

TEST_F(AshmemTest, ProtMaskWithoutReadOmitsMayRead) {
  constexpr int kProtMasks[] = {
      PROT_WRITE,
#ifndef __riscv
      // TODO(https://fxbug.dev/418975186): Re-enable execute-only `PROT_EXEC` testing once Zircon
      // either supports execute-only mappings on `riscv64` or stops reporting
      // `ZX_VM_FEATURE_CAN_MAP_XOM`.
      PROT_EXEC,
#endif
      PROT_WRITE | PROT_EXEC,
  };
  for (int prot_mask : kProtMasks) {
    SCOPED_TRACE(testing::Message() << "prot_mask=" << prot_mask);
    char name[] = "no_read_mask_test";
    auto fd = CreateRegion(name, PAGE_SIZE);
    ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, prot_mask), SyscallSucceeds());

    for (int map_flags : {MAP_SHARED, MAP_PRIVATE}) {
      SCOPED_TRACE(map_flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
      EXPECT_THAT(
          test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, map_flags, fd.get(), 0),
          SyscallResultIsErrno(EINVAL));

      auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
          test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, prot_mask, map_flags, fd.get(), 0));

      auto smaps_entry = FindSmapsEntry(mapping.mapping());
      ASSERT_NE(smaps_entry, std::nullopt);
      EXPECT_FALSE(smaps_entry->ContainsFlag("mr"));
      EXPECT_EQ(smaps_entry->ContainsFlag("mw"), (prot_mask & PROT_WRITE) != 0);
      EXPECT_EQ(smaps_entry->ContainsFlag("me"), (prot_mask & PROT_EXEC) != 0);

      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ), SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | prot_mask),
                  SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_NONE), SyscallSucceeds());
      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ), SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, prot_mask), SyscallSucceeds());
    }
  }
}

TEST_F(AshmemTest, PrivateMappingDoesNotMutateSharedAshmem) {
  char name[] = "private_cow_test";
  auto fd = CreateRegion(name, PAGE_SIZE);

  auto shared = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0));
  constexpr char kInitial[] = "initial";
  memcpy(shared.mapping(), kInitial, sizeof(kInitial));

  // Direct `MAP_PRIVATE | PROT_READ | PROT_WRITE` on `/dev/ashmem` is always anonymous on Linux,
  // so it starts zero-filled and does not mutate the shared region.
  auto priv_rw = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));
  EXPECT_EQ(static_cast<const char *>(priv_rw.mapping())[0], '\0');
  constexpr char kPrivateRw[] = "private-rw";
  memcpy(priv_rw.mapping(), kPrivateRw, sizeof(kPrivateRw));
  EXPECT_STREQ(static_cast<const char *>(priv_rw.mapping()), kPrivateRw);
  EXPECT_STREQ(static_cast<const char *>(shared.mapping()), kInitial);

  // `MAP_PRIVATE | PROT_READ` upgraded via `mprotect(PROT_WRITE)` also starts zero-filled and
  // stays private.
  auto priv_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, MAP_PRIVATE, fd.get(), 0));
  EXPECT_EQ(static_cast<const char *>(priv_ro.mapping())[0], '\0');
  ASSERT_THAT(mprotect(priv_ro.mapping(), PAGE_SIZE, PROT_READ | PROT_WRITE), SyscallSucceeds());
  constexpr char kPrivateMprotect[] = "private-mprotect";
  memcpy(priv_ro.mapping(), kPrivateMprotect, sizeof(kPrivateMprotect));
  EXPECT_STREQ(static_cast<const char *>(priv_ro.mapping()), kPrivateMprotect);
  EXPECT_STREQ(static_cast<const char *>(shared.mapping()), kInitial);

  char buf[sizeof(kInitial) + 1] = {};
  ASSERT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
  ASSERT_THAT(read(fd.get(), buf, sizeof(kInitial)), SyscallSucceedsWithValue(sizeof(kInitial)));
  EXPECT_STREQ(buf, kInitial);
}

TEST_F(AshmemTest, ReadOnlyOpenSharedMappingCannotMprotectWrite) {
  fbl::unique_fd fd(open("/dev/ashmem", O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());

  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            fd.get(), 0),
              SyscallResultIsErrno(EACCES));

  auto shared_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, MAP_SHARED, fd.get(), 0));
  auto smaps_entry = FindSmapsEntry(shared_ro.mapping());
  ASSERT_NE(smaps_entry, std::nullopt);
  EXPECT_TRUE(smaps_entry->ContainsFlag("mr"));
  EXPECT_FALSE(smaps_entry->ContainsFlag("mw"));
  EXPECT_THAT(mprotect(shared_ro.mapping(), PAGE_SIZE, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES));

  // Private mappings of an `O_RDONLY` ashmem fd remain writable via copy-on-write.
  auto priv_rw = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0));
  static_cast<volatile char *>(priv_rw.mapping())[0] = 'P';
  EXPECT_EQ(static_cast<volatile char *>(priv_rw.mapping())[0], 'P');
  EXPECT_EQ(static_cast<volatile char *>(shared_ro.mapping())[0], '\0');
}

TEST_F(AshmemTest, NoexecMountForbidsExecAndOmitsMayExec) {
  if (!test_helper::IsStarnix() &&
      (!test_helper::HasSysAdmin() || !test_helper::HasCapability(CAP_MKNOD))) {
    GTEST_SKIP() << "Test uses mount()/mknod() without CAP_SYS_ADMIN/CAP_MKNOD. Skipping.";
  }

  struct stat st = {};
  ASSERT_THAT(stat("/dev/ashmem", &st), SyscallSucceeds());

  test_helper::ScopedTempDir temp_dir;
  ASSERT_THAT(mount(nullptr, temp_dir.path().c_str(), "tmpfs", MS_NOEXEC, nullptr),
              SyscallSucceeds());
  auto cleanup_mount =
      fit::defer([&] { EXPECT_THAT(umount(temp_dir.path().c_str()), SyscallSucceeds()); });

  std::string node_path = temp_dir.path() + "/ashmem";
  ASSERT_THAT(mknod(node_path.c_str(), S_IFCHR | 0666, st.st_rdev), SyscallSucceeds());
  fbl::unique_fd fd(open(node_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, PAGE_SIZE), SyscallSucceeds());

  for (int map_flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(map_flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ | PROT_EXEC, map_flags,
                                              fd.get(), 0),
                SyscallResultIsErrno(EPERM));

    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, PAGE_SIZE, PROT_READ | PROT_WRITE, map_flags, fd.get(), 0));
    auto smaps_entry = FindSmapsEntry(mapping.mapping());
    ASSERT_NE(smaps_entry, std::nullopt);
    EXPECT_FALSE(smaps_entry->ContainsFlag("me"));
    EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));
  }
}

// A `MAP_PRIVATE` ashmem mapping (mapped before any `MAP_SHARED` mapping initializes the
// backing region) with `PROT_WRITE` and `PROT_EXEC` cleared from the protection mask must also omit
// `mw` and `me` in `/proc/self/smaps` and reject `mprotect()` upgrades with `EACCES`.
TEST_F(AshmemTest, UnsharedMapPrivateCannotBypassProtMask) {
  char name[] = "unshared_private_prot_mask";
  auto fd = CreateRegion(name, PAGE_SIZE);
  ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_PROT_MASK, PROT_READ), SyscallSucceeds());

  auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, PAGE_SIZE, PROT_READ, MAP_PRIVATE, fd.get(), 0));

  auto smaps_entry = FindSmapsEntry(mapping.mapping());
  ASSERT_NE(smaps_entry, std::nullopt);
  EXPECT_FALSE(smaps_entry->ContainsFlag("mw"));
  EXPECT_FALSE(smaps_entry->ContainsFlag("me"));

  EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(mprotect(mapping.mapping(), PAGE_SIZE, PROT_READ | PROT_EXEC),
              SyscallFailsWithErrno(EACCES));
}

void ExpectAshmemSetSizeRejected(int fd, size_t size) {
  int probe = ioctl(fd, ASHMEM_GET_SIZE);
  int probe_errno = errno;
  if (probe == -1 && probe_errno == ENOTTY && !test_helper::IsStarnix()) {
    EXPECT_THAT(ioctl(fd, ASHMEM_SET_SIZE, size), SyscallFailsWithErrno(ENOTTY));
    return;
  }
  EXPECT_THAT(ioctl(fd, ASHMEM_SET_SIZE, size), SyscallFailsWithErrno(EINVAL));
}

TEST(AshmemMemfdTest, SetSizeRejected) {
  fbl::unique_fd fd(test_helper::MemFdCreate("memfd_ashmem_set_size", MFD_ALLOW_SEALING));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  std::vector<uint8_t> payload(PAGE_SIZE, 0x42);
  ASSERT_THAT(write(fd.get(), payload.data(), payload.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(payload.size())));

  auto expect_unchanged = [&] {
    ExpectAshmemSetSizeRejected(fd.get(), 0);
    ExpectAshmemSetSizeRejected(fd.get(), size_t{2} * PAGE_SIZE);

    struct stat st = {};
    ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_size, static_cast<off_t>(PAGE_SIZE));

    std::vector<uint8_t> buf(PAGE_SIZE, 0);
    ASSERT_THAT(pread(fd.get(), buf.data(), buf.size(), 0),
                SyscallSucceedsWithValue(static_cast<ssize_t>(buf.size())));
    EXPECT_EQ(buf, payload);
  };

  expect_unchanged();

  ASSERT_THAT(fcntl(fd.get(), F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE),
              SyscallSucceeds());
  expect_unchanged();
}

TEST(AshmemMemfdTest, GetSizeReturnsLogicalSize) {
  fbl::unique_fd fd(test_helper::MemFdCreate("memfd_ashmem_ctrl", 0));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  int initial = ioctl(fd.get(), ASHMEM_GET_SIZE);
  int initial_errno = errno;
  if (initial == -1 && initial_errno == ENOTTY && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "ASHMEM_GET_SIZE is not supported on memfd on this kernel.";
  }
  errno = initial_errno;
  ASSERT_THAT(initial, SyscallSucceedsWithValue(0));

  constexpr size_t kUnalignedSize = 100;
  std::vector<uint8_t> payload(kUnalignedSize, 0x77);
  ASSERT_THAT(write(fd.get(), payload.data(), payload.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kUnalignedSize)));

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kUnalignedSize));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE),
              SyscallSucceedsWithValue(static_cast<int>(st.st_size)));

  ASSERT_THAT(fallocate(fd.get(), FALLOC_FL_KEEP_SIZE, 0, off_t{2} * PAGE_SIZE), SyscallSucceeds());
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kUnalignedSize));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE),
              SyscallSucceedsWithValue(static_cast<int>(st.st_size)));

  ASSERT_THAT(ftruncate(fd.get(), PAGE_SIZE), SyscallSucceeds());
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(PAGE_SIZE));
  EXPECT_THAT(ioctl(fd.get(), ASHMEM_GET_SIZE),
              SyscallSucceedsWithValue(static_cast<int>(st.st_size)));
}

}  // namespace
