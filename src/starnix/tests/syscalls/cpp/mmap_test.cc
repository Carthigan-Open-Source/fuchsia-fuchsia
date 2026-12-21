// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <inttypes.h>
#include <lib/fit/defer.h>
#include <lib/stdcompat/string_view.h>
#include <poll.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <charconv>
#include <cstdint>
#include <cstdio>
#include <limits>
#include <optional>
#include <ostream>
#include <ranges>
#include <string>
#include <thread>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/lib/files/file.h"
#include "src/lib/files/file_descriptor.h"
#include "src/lib/fxl/strings/split_string.h"
#include "src/lib/fxl/strings/string_number_conversions.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/proc_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

constexpr size_t PAGE_SIZE = 0x1000;

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

#ifndef MREMAP_DONTUNMAP
#define MREMAP_DONTUNMAP 4
#endif

#ifndef MAP_SHARED_VALIDATE
#define MAP_SHARED_VALIDATE 0x03
#endif

#ifndef MAP_SYNC
#define MAP_SYNC 0x080000
#endif

namespace {

#if __x86_64__

constexpr size_t MMAP_FILE_SIZE = 64;
constexpr intptr_t LIMIT_4GB = 0x80000000;

TEST(MmapTest, UnmapPartialMapped) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  uint8_t* mmap_addr = reinterpret_cast<uint8_t*>(
      mmap(nullptr, page_size * 2, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(mmap_addr, MAP_FAILED) << strerror(errno);

  EXPECT_EQ(munmap(mmap_addr, page_size), 0) << strerror(errno);
  EXPECT_EQ(munmap(mmap_addr + page_size, page_size), 0) << strerror(errno);
}

// Splits a private anonymous region of `kPages` pages into mappings of two pages each by
// alternating their protection, fills it with a non-zero byte, unmaps pages [unmap_start,
// unmap_end) and maps them again at the same address. The pages that were unmapped must read
// back as zero, and all other pages must keep their contents.
void CheckUnmapOfFragmentedRegion(size_t unmap_start, size_t unmap_end) {
  constexpr size_t kPages = 16;
  constexpr uint8_t kFill = 0xab;
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  uint8_t* base = static_cast<uint8_t*>(mmap(nullptr, kPages * page_size, PROT_READ | PROT_WRITE,
                                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(base, MAP_FAILED) << strerror(errno);
  auto unmap_all = fit::defer([&] { munmap(base, kPages * page_size); });
  memset(base, kFill, kPages * page_size);
  for (size_t page = 2; page < kPages; page += 4) {
    ASSERT_EQ(mprotect(base + (page * page_size), 2 * page_size, PROT_READ), 0) << strerror(errno);
  }

  uint8_t* hole = base + (unmap_start * page_size);
  const size_t hole_size = (unmap_end - unmap_start) * page_size;
  ASSERT_EQ(munmap(hole, hole_size), 0) << strerror(errno);
  ASSERT_EQ(
      mmap(hole, hole_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
      hole)
      << strerror(errno);

  const std::vector<uint8_t> zero_page(page_size, 0);
  const std::vector<uint8_t> filled_page(page_size, kFill);
  for (size_t page = 0; page < kPages; ++page) {
    const std::vector<uint8_t>& expected =
        page >= unmap_start && page < unmap_end ? zero_page : filled_page;
    ASSERT_EQ(memcmp(base + (page * page_size), expected.data(), page_size), 0) << "page " << page;
  }
}

TEST(MmapTest, UnmapWholeFragmentedRegionZeroesIt) { CheckUnmapOfFragmentedRegion(0, 16); }

TEST(MmapTest, UnmapPartOfFragmentedRegionZeroesOnlyThatPart) {
  // Start and end in the middle of two-page mappings.
  CheckUnmapOfFragmentedRegion(3, 13);
}

TEST(MmapTest, Map32Test) {
  char* tmp = getenv("TEST_TMPDIR");
  std::string path = tmp == nullptr ? "/tmp/mmaptest" : std::string(tmp) + "/mmaptest";
  int fd = open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0777);
  ASSERT_GE(fd, 0);
  for (unsigned char i = 0; i < MMAP_FILE_SIZE; i++) {
    ASSERT_EQ(write(fd, &i, sizeof(i)), 1);
  }
  close(fd);

  int fdm = open(path.c_str(), O_RDWR);
  ASSERT_GE(fdm, 0);

  void* mapped =
      mmap(nullptr, MMAP_FILE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_32BIT, fdm, 0);
  intptr_t maploc = reinterpret_cast<intptr_t>(mapped);
  intptr_t limit = LIMIT_4GB - MMAP_FILE_SIZE;
  ASSERT_GT(maploc, 0);
  ASSERT_LE(maploc, limit);

  ASSERT_EQ(munmap(mapped, MMAP_FILE_SIZE), 0);
  close(fd);

  unlink(path.c_str());
}
#endif

TEST(MmapTest, MprotectMultipleMappings) {
  char* page1 = (char*)mmap(nullptr, PAGE_SIZE * 2, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(page1, MAP_FAILED) << strerror(errno);
  char* page2 = (char*)mmap(page1 + PAGE_SIZE, PAGE_SIZE, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
  ASSERT_NE(page2, MAP_FAILED) << strerror(errno);
  memset(page1, 'F', PAGE_SIZE * 2);
  // This gets the starnix mapping state out of sync with the real zircon mappings...
  ASSERT_EQ(mprotect(page1, PAGE_SIZE * 2, PROT_READ), 0) << strerror(errno);
  // ...so madvise clears a page that is not mapped.
  ASSERT_EQ(madvise(page2, PAGE_SIZE, MADV_DONTNEED), 0) << strerror(errno);
  ASSERT_EQ(*page1, 'F');
  ASSERT_EQ(*page2, 0);  // would fail
}

TEST(MmapTest, MprotectSecondPageStringRead) {
  char* addr = static_cast<char*>(
      mmap(nullptr, PAGE_SIZE * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));

  mprotect(addr + PAGE_SIZE, PAGE_SIZE, 0);
  strcpy(addr, "/dev/null");
  int fd = open(addr, O_RDONLY);
  EXPECT_NE(fd, -1);
  close(fd);
  munmap(addr, PAGE_SIZE * 2);
}

TEST(MMapTest, MapFileThenGrow) {
  char* tmp = getenv("TEST_TMPDIR");
  std::string path = tmp == nullptr ? "/tmp/mmap_grow_test" : std::string(tmp) + "/mmap_grow_test";
  int fd = open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0777);

  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  // Resize the file to be 3 pages long.
  size_t file_size = page_size * 3;
  SAFE_SYSCALL(ftruncate(fd, file_size));

  // Create a file-backed mapping that is 8 pages long.
  size_t mapping_len = page_size * 8;
  std::byte* mapping_addr = static_cast<std::byte*>(
      mmap(nullptr, mapping_len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0));
  ASSERT_NE(mapping_addr, MAP_FAILED);

  // Resize the file to be 6.5 pages long.
  file_size = page_size * 6 + page_size / 2;
  SAFE_SYSCALL(ftruncate(fd, file_size));

  // Stores to the area past the original mapping should be reflected in the underlying file.
  off_t store_offset = page_size * 4;
  *reinterpret_cast<volatile std::byte*>(mapping_addr + store_offset) = std::byte{1};

  SAFE_SYSCALL(msync(mapping_addr + store_offset, page_size, MS_SYNC));
  std::byte file_value;
  SAFE_SYSCALL(pread(fd, &file_value, 1, store_offset));
  EXPECT_EQ(file_value, std::byte{1});

  // Writes to the file past the original mapping should be reflected in the mapping.
  off_t load_offset = page_size * 5;
  std::byte stored_value{2};
  SAFE_SYSCALL(pwrite(fd, &stored_value, 1, load_offset));

  SAFE_SYSCALL(msync(mapping_addr + load_offset, page_size, MS_SYNC));
  std::byte read_value = *reinterpret_cast<volatile std::byte*>(mapping_addr + load_offset);
  EXPECT_EQ(read_value, stored_value);

  // Loads and stores to the page corresponding to the end of the file work, even past the end of
  // the file.
  store_offset = file_size + 16;
  *reinterpret_cast<volatile std::byte*>(mapping_addr + store_offset) = std::byte{3};
  load_offset = store_offset;
  read_value = *reinterpret_cast<volatile std::byte*>(mapping_addr + load_offset);
  EXPECT_EQ(read_value, std::byte{3});

  // Note: https://man7.org/linux/man-pages/man2/mmap.2.html#BUGS says that stores to memory past
  // the end of the file may be visible to other memory mappings of the same file even after the
  // file is closed and unmapped.

  SAFE_SYSCALL(munmap(mapping_addr, mapping_len));

  close(fd);
  unlink(path.c_str());
}

TEST(MMapTest, MapFixedUnalignedFails) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* mmap_addr = mmap(nullptr, page_size * 2, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(mmap_addr, MAP_FAILED);

  void* unaligned_addr = reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mmap_addr) + 1);

  EXPECT_EQ(
      mmap(unaligned_addr, page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
      MAP_FAILED);
  EXPECT_EQ(errno, EINVAL);
}

TEST(MmapTest, FileCreatedWithLessPermsPrivate) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/test_mmap_file_without_perms_for_private";

  int fd = SAFE_SYSCALL(creat(path.c_str(), 0));

  void* addr = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE, fd, 0);
  EXPECT_EQ(addr, MAP_FAILED);
  EXPECT_EQ(errno, EACCES);

  SAFE_SYSCALL(close(fd));
  SAFE_SYSCALL(unlink(path.c_str()));
}

TEST(MmapTest, FileCreatedWithLessPermsShared) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/test_mmap_file_without_perms_for_shared";

  int fd = SAFE_SYSCALL(creat(path.c_str(), 0));

  void* addr = mmap(nullptr, page_size, PROT_NONE, MAP_SHARED, fd, 0);
  EXPECT_EQ(addr, MAP_FAILED);
  EXPECT_EQ(errno, EACCES);

  SAFE_SYSCALL(close(fd));
  SAFE_SYSCALL(unlink(path.c_str()));
}

TEST(MmapTest, CannotMmapNoexecAsExecutable) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedTempDir temp_dir;
  SAFE_SYSCALL(mount(nullptr, temp_dir.path().c_str(), "tmpfs", MS_NOEXEC, nullptr));

  std::string file_path = temp_dir.path() + "/executable_file";
  close(SAFE_SYSCALL(creat(file_path.c_str(), 755)));
  fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));

  void* res = mmap(nullptr, page_size, PROT_READ | PROT_EXEC, MAP_SHARED, fd.get(), 0);
  EXPECT_EQ(res, MAP_FAILED);
  EXPECT_EQ(errno, EPERM);
  if (res != MAP_FAILED) {
    munmap(res, page_size);
  }
}

TEST(MmapTest, CannotMmapNoexecAsPrivateWritableExecutable) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedTempDir temp_dir;
  SAFE_SYSCALL(mount(nullptr, temp_dir.path().c_str(), "tmpfs", MS_NOEXEC, nullptr));

  std::string file_path = temp_dir.path() + "/executable_file";
  close(SAFE_SYSCALL(creat(file_path.c_str(), 0755)));
  fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  void* res =
      mmap(nullptr, page_size, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE, fd.get(), 0);
  EXPECT_EQ(res, MAP_FAILED);
  EXPECT_EQ(errno, EPERM);
  if (res != MAP_FAILED) {
    munmap(res, page_size);
  }
}

TEST(MmapTest, CanMprotectNonExecMmapToExecutable) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedTempDir temp_dir;
  SAFE_SYSCALL(mount(nullptr, temp_dir.path().c_str(), "tmpfs", 0, nullptr));

  std::string file_path = temp_dir.path() + "/executable_file";
  close(SAFE_SYSCALL(creat(file_path.c_str(), 0755)));
  fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));

  void* res = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_NE(res, MAP_FAILED);

  EXPECT_THAT(mprotect(res, page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());
  munmap(res, page_size);
}

TEST(MmapTest, CannotMprotectNoexecAsExecutable) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedTempDir temp_dir;
  SAFE_SYSCALL(mount(nullptr, temp_dir.path().c_str(), "tmpfs", MS_NOEXEC, nullptr));

  std::string file_path = temp_dir.path() + "/executable_file";
  close(SAFE_SYSCALL(creat(file_path.c_str(), 0755)));
  int raw_fd = open(file_path.c_str(), O_RDONLY);
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  for (int flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(flags);
    auto mapping =
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, flags, fd.get(), /*offset=*/0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    EXPECT_THAT(mprotect(mapping->mapping(), page_size, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));
  }
}

// Returns whether the filesystem of `path` is mounted with `noexec`.
bool IsOnNoexecMount(const std::string& path) {
  struct statvfs buf = {};
  return statvfs(path.c_str(), &buf) == 0 && (buf.f_flag & ST_NOEXEC) != 0;
}

// Creates an executable file at `path`, filled with `size` bytes of `value`.
void CreateExecutableFile(const std::string& path, size_t size, uint8_t value) {
  int raw_fd = open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0755);
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);
  std::vector<uint8_t> contents(size, value);
  ASSERT_EQ(write(fd.get(), contents.data(), contents.size()),
            static_cast<ssize_t>(contents.size()));
}

TEST(MmapTest, MprotectExecPreservesWrittenPrivateFileMapping) {
  // A private file mapping created without PROT_EXEC can later be made executable. Data written
  // to the mapping before that must be preserved, and must not be carried through to the file.
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  if (IsOnNoexecMount(tmp_dir.path())) {
    GTEST_SKIP() << "The temporary directory is on a noexec mount";
  }
  std::string path = tmp_dir.path() + "/private_mprotect_exec_file";
  ASSERT_NO_FATAL_FAILURE(CreateExecutableFile(path, page_size, 0xAA));
  int raw_fd = open(path.c_str(), O_RDONLY);
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                               MAP_PRIVATE, fd.get(), /*offset=*/0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  volatile uint8_t* bytes = static_cast<volatile uint8_t*>(mapping->mapping());
  bytes[0] = 0xBB;

  ASSERT_THAT(mprotect(mapping->mapping(), page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());
  EXPECT_EQ(bytes[0], 0xBB);
  EXPECT_EQ(bytes[1], 0xAA);

  uint8_t file_byte = 0;
  ASSERT_EQ(pread(fd.get(), &file_byte, 1, /*offset=*/0), 1);
  EXPECT_EQ(file_byte, 0xAA);
}

TEST(MmapTest, MprotectExecOfPartialSharedFileMappingStaysCoherent) {
  // Making part of a shared file mapping executable must keep it backed by the file's memory at
  // the same offset: writes through the mapping reach the file, and writes to the file are
  // visible through the mapping.
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  if (IsOnNoexecMount(tmp_dir.path())) {
    GTEST_SKIP() << "The temporary directory is on a noexec mount";
  }
  std::string path = tmp_dir.path() + "/shared_mprotect_exec_file";
  ASSERT_NO_FATAL_FAILURE(CreateExecutableFile(path, page_size * 3, 0));
  int raw_fd = open(path.c_str(), O_RDWR);
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size * 3, PROT_READ | PROT_WRITE,
                                               MAP_SHARED, fd.get(), /*offset=*/0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  volatile uint8_t* bytes = static_cast<volatile uint8_t*>(mapping->mapping());
  bytes[0] = 0x11;
  bytes[page_size] = 0x22;
  bytes[page_size * 2] = 0x33;

  // Only make the middle page executable.
  ASSERT_THAT(mprotect(static_cast<uint8_t*>(mapping->mapping()) + page_size, page_size,
                       PROT_READ | PROT_WRITE | PROT_EXEC),
              SyscallSucceeds());
  EXPECT_EQ(bytes[0], 0x11);
  EXPECT_EQ(bytes[page_size], 0x22);
  EXPECT_EQ(bytes[page_size * 2], 0x33);

  // Writes through the executable page reach the file.
  bytes[page_size + 1] = 0x44;
  uint8_t file_byte = 0;
  ASSERT_EQ(pread(fd.get(), &file_byte, 1, page_size + 1), 1);
  EXPECT_EQ(file_byte, 0x44);

  // Writes to the file are visible through the executable page.
  const uint8_t file_value = 0x55;
  ASSERT_EQ(pwrite(fd.get(), &file_value, 1, page_size + 2), 1);
  EXPECT_EQ(bytes[page_size + 2], 0x55);
}

TEST(MmapTest, ForkAfterMprotectExecOfPartialPrivateFileMapping) {
  // After making only part of a private file mapping executable, a forked child must be able to
  // use both parts and see the parent's modifications.
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  if (IsOnNoexecMount(tmp_dir.path())) {
    GTEST_SKIP() << "The temporary directory is on a noexec mount";
  }
  std::string path = tmp_dir.path() + "/fork_mprotect_exec_file";
  ASSERT_NO_FATAL_FAILURE(CreateExecutableFile(path, page_size * 2, 0xAA));
  int raw_fd = open(path.c_str(), O_RDONLY);
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  for (int prot : {PROT_READ, PROT_READ | PROT_WRITE}) {
    SCOPED_TRACE(prot);
    auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size * 2, prot, MAP_PRIVATE,
                                                 fd.get(), /*offset=*/0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    uint8_t* bytes = static_cast<uint8_t*>(mapping->mapping());
    ASSERT_THAT(mprotect(bytes + page_size, page_size, prot | PROT_EXEC), SyscallSucceeds());

    uint8_t expected_first = 0xAA;
    uint8_t expected_second = 0xAA;
    if ((prot & PROT_WRITE) != 0) {
      expected_first = 0xBB;
      expected_second = 0xCC;
      bytes[0] = expected_first;
      bytes[page_size] = expected_second;
    }

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      volatile uint8_t* child_bytes = bytes;
      EXPECT_EQ(child_bytes[0], expected_first);
      EXPECT_EQ(child_bytes[page_size], expected_second);
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

class MMapProcTest : public ProcTestBase {
 protected:
  void ExpectSmapsFlag(void* addr, const char* flag, bool expected, size_t expected_size = 0) {
    auto entry = FindMemoryMappingExt(addr);
    ASSERT_NE(entry, std::nullopt);
    EXPECT_EQ(entry->ContainsFlag(flag), expected);
    if (expected_size != 0) {
      EXPECT_EQ(entry->end - entry->start, expected_size);
    }
  }

  void VerifyCommittedProtNoneMemoryOnFork(void* mapped, size_t page_size) {
    uintptr_t base = reinterpret_cast<uintptr_t>(mapped);
    void* page0 = reinterpret_cast<void*>(base);
    void* page1 = reinterpret_cast<void*>(base + page_size);
    void* page2 = reinterpret_cast<void*>(base + 2 * page_size);
    void* page3 = reinterpret_cast<void*>(base + 3 * page_size);
    void* page4 = reinterpret_cast<void*>(base + 4 * page_size);

    // Pages 0 and 4 are outer PROT_NONE guard pages.
    // Pages 1 and 3 are uncommitted PROT_READ pages to prevent page 2 from coalescing when its
    // protection is changed to PROT_NONE.
    SAFE_SYSCALL(mprotect(page0, page_size, PROT_NONE));
    SAFE_SYSCALL(mprotect(page1, page_size, PROT_READ));
    SAFE_SYSCALL(mprotect(page3, page_size, PROT_READ));
    SAFE_SYSCALL(mprotect(page4, page_size, PROT_NONE));

    // Commit page 2 by writing data, then change its protection to PROT_NONE.
    volatile char* data = reinterpret_cast<volatile char*>(page2);
    data[0] = 42;
    SAFE_SYSCALL(mprotect(page2, page_size, PROT_NONE));

    std::string parent_smaps;
    ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &parent_smaps));
    auto parent_mapping =
        test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(page2), parent_smaps);
    ASSERT_NE(parent_mapping, std::nullopt);
    EXPECT_EQ(parent_mapping->end - parent_mapping->start, page_size);
    EXPECT_EQ(parent_mapping->perms, "---p");
    EXPECT_EQ(parent_mapping->rss, page_size / 1024);

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      std::string child_smaps;
      ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &child_smaps));

      auto guard_mapping =
          test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(page1), child_smaps);
      ASSERT_NE(guard_mapping, std::nullopt);
      EXPECT_EQ(guard_mapping->rss, 0u);

      auto forked_mapping =
          test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(page2), child_smaps);
      ASSERT_NE(forked_mapping, std::nullopt);
      EXPECT_EQ(forked_mapping->end - forked_mapping->start, page_size);
      EXPECT_EQ(forked_mapping->perms, "---p");
      EXPECT_EQ(forked_mapping->rss, page_size / 1024);

      // Making the committed page readable again preserves its contents and Rss.
      SAFE_SYSCALL(mprotect(page2, page_size, PROT_READ));
      EXPECT_EQ(data[0], 42);

      std::string child_smaps_after;
      ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &child_smaps_after));
      auto restored_mapping = test_helper::find_memory_mapping_ext(
          reinterpret_cast<uintptr_t>(page2), child_smaps_after);
      ASSERT_NE(restored_mapping, std::nullopt);
      EXPECT_EQ(restored_mapping->perms, "r--p");
      EXPECT_EQ(restored_mapping->rss, page_size / 1024);
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }
};

TEST_F(MMapProcTest, CommonMappingsHavePathnames) {
  uintptr_t stack_addr = reinterpret_cast<uintptr_t>(__builtin_frame_address(0));
  uintptr_t vdso_addr = static_cast<uintptr_t>(getauxval(AT_SYSINFO_EHDR));

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
  auto stack_mapping = test_helper::find_memory_mapping(stack_addr, maps);
  ASSERT_NE(stack_mapping, std::nullopt);
  EXPECT_EQ(stack_mapping->pathname, "[stack]");

  if (vdso_addr) {
    auto vdso_mapping = test_helper::find_memory_mapping(vdso_addr, maps);
    ASSERT_NE(vdso_mapping, std::nullopt);
    EXPECT_EQ(vdso_mapping->pathname, "[vdso]");
  }
}

TEST_F(MMapProcTest, MapFileWithNewlineInName) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/mmap\nnewline";
  fbl::unique_fd fd = fbl::unique_fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0777));
  ASSERT_TRUE(fd);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size));
  void* p = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, fd.get(), 0);
  std::string address_formatted = fxl::StringPrintf("%8" PRIxPTR, (uintptr_t)p);

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
  auto mapping = test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(p), maps);
  EXPECT_NE(mapping, std::nullopt);
  EXPECT_EQ(mapping->pathname, dir + "/mmap\\012newline");

  munmap(p, page_size);
  unlink(path.c_str());
}

TEST_F(MMapProcTest, MapDeletedField) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/tmpfile";
  fbl::unique_fd fd = fbl::unique_fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0777));
  ASSERT_TRUE(fd);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size));
  void* p = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, fd.get(), 0);
  std::string address_formatted = fxl::StringPrintf("%8" PRIxPTR, (uintptr_t)p);
  fd.reset();
  unlink(path.c_str());

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
  auto mapping = test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(p), maps);
  EXPECT_NE(mapping, std::nullopt);
  EXPECT_EQ(mapping->pathname, dir + "/tmpfile (deleted)");

  munmap(p, page_size);
}

TEST_F(MMapProcTest, AdjacentFileMappings) {
  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/mmap_test";
  int fd = open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0777);
  ASSERT_GE(fd, 0);
  SAFE_SYSCALL(ftruncate(fd, page_size * 2));

  // Find two adjacent available pages in memory.
  void* p = mmap(nullptr, page_size * 2, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(MAP_FAILED, p);
  SAFE_SYSCALL(munmap(p, page_size * 2));

  // Map the first page of the file into the first page of our available space.
  ASSERT_NE(MAP_FAILED, mmap(p, page_size, PROT_READ, MAP_SHARED | MAP_FIXED, fd, 0));
  // Map the second page of the file into the second page of our available space.
  ASSERT_NE(MAP_FAILED, mmap((void*)((intptr_t)p + page_size), page_size, PROT_READ,
                             MAP_SHARED | MAP_FIXED, fd, page_size));
  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));

  // Expect one line for this file covering 2 pages

  std::vector<std::string_view> lines =
      fxl::SplitString(maps, "\n", fxl::kKeepWhitespace, fxl::kSplitWantNonEmpty);
  bool found_entry = false;
  for (auto line : lines) {
    if (cpp20::ends_with(line, path)) {
      EXPECT_FALSE(found_entry) << "extra entry found: " << line;
      found_entry = true;
    }
  }

  close(fd);
  unlink(path.c_str());
}

TEST_F(MMapProcTest, OrderOfLayout) {
  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  static int anchor;
  uintptr_t executable_addr = reinterpret_cast<uintptr_t>(&anchor);
  uintptr_t program_break = reinterpret_cast<uintptr_t>(sbrk(0));
  uintptr_t mmap_general_addr = reinterpret_cast<uintptr_t>(
      mmap(nullptr, page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE((void*)mmap_general_addr, MAP_FAILED);
  uintptr_t stack_addr = reinterpret_cast<uintptr_t>(__builtin_frame_address(0));

  EXPECT_LT(executable_addr, program_break);
  EXPECT_LT(program_break, mmap_general_addr);
  EXPECT_LT(mmap_general_addr, stack_addr);
  SAFE_SYSCALL(munmap((void*)mmap_general_addr, page_size));
}

TEST_F(MMapProcTest, MremapDontUnmapKeepsFlags) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  // Reserve 5 pages with no protection and use this range for the new mappings. This is to ensure
  // the mappings will not be merged with anything else.
  void* reserved = mmap(nullptr, 5 * page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(reserved, MAP_FAILED);

  void* source = reinterpret_cast<void*>(reinterpret_cast<intptr_t>(reserved) + page_size);
  void* dest = reinterpret_cast<void*>(reinterpret_cast<intptr_t>(reserved) + 3 * page_size);

  source = mmap(source, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                -1, 0);
  ASSERT_NE(source, MAP_FAILED);
  reinterpret_cast<volatile char*>(source)[1] = 'a';

  void* remapped =
      mremap(source, page_size, page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP | MREMAP_FIXED, dest);
  EXPECT_NE(remapped, MAP_FAILED);
  ASSERT_EQ(remapped, dest);

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &smaps));

  auto source_mapping =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(source), smaps);
  ASSERT_NE(source_mapping, std::nullopt);
  EXPECT_EQ(source_mapping->rss, 0u);

  auto remapped_mapping =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(remapped), smaps);
  ASSERT_NE(remapped_mapping, std::nullopt);
  EXPECT_NE(remapped_mapping->rss, 0u);

  EXPECT_EQ(source_mapping->vm_flags, remapped_mapping->vm_flags);

  SAFE_SYSCALL(munmap(reserved, 5 * page_size));
}

TEST_F(MMapProcTest, PrivateMemoryOnFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t kSize = 3 * page_size;

  int flags = MAP_ANON | MAP_PRIVATE;
  // Map three pages and mark extra ones as having PROT_NONE to avoid coalescing
  void* mapped = mmap(nullptr, kSize, PROT_READ | PROT_WRITE, flags, -1, 0);
  ASSERT_NE(mapped, nullptr) << "errno=" << errno << ", " << strerror(errno);
  SAFE_SYSCALL(mprotect(mapped, page_size, PROT_NONE));
  SAFE_SYSCALL(
      mprotect(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mapped) + 2 * page_size),
               page_size, PROT_NONE));

  // Commit the allocated page by writing some data.
  volatile char* data = reinterpret_cast<char*>(mapped) + page_size;
  data[0] = 42;

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &maps));
  auto base_mapping =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(mapped) + page_size, maps);
  ASSERT_NE(base_mapping, std::nullopt);
  EXPECT_EQ(base_mapping->pathname, "");
  EXPECT_EQ(base_mapping->perms, "rw-p");
  EXPECT_EQ(base_mapping->rss, page_size / 1024);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    std::string maps;
    ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &maps));
    auto forked_mapping =
        test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(mapped) + page_size, maps);
    ASSERT_NE(forked_mapping, std::nullopt);
    EXPECT_EQ(forked_mapping->pathname, "");
    EXPECT_EQ(forked_mapping->perms, "rw-p");
    // Rss reflects a full page, not shared with the parent
    EXPECT_EQ(forked_mapping->rss, page_size / 1024);
  });

  SAFE_SYSCALL(munmap(mapped, kSize));
}

alignas(65536) static const char kElfRodataTestBlock[65536] = {'E', 'L', 'F', 'R'};

TEST_F(MMapProcTest, ReadOnlyElfSegmentReportsMayWriteAndSupportsCowMprotect) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  ASSERT_LE(page_size, sizeof(kElfRodataTestBlock));
  const uintptr_t rodata_addr = reinterpret_cast<uintptr_t>(&kElfRodataTestBlock[0]);
  ASSERT_EQ(rodata_addr % page_size, 0u);

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &smaps));
  auto rodata_mapping = test_helper::find_memory_mapping_ext(rodata_addr, smaps);
  ASSERT_NE(rodata_mapping, std::nullopt);
  EXPECT_EQ(rodata_mapping->perms, "r--p");
  EXPECT_TRUE(rodata_mapping->ContainsFlag("mr"));
  EXPECT_TRUE(rodata_mapping->ContainsFlag("mw"));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    void* page = reinterpret_cast<void*>(rodata_addr);
    ASSERT_THAT(mprotect(page, page_size, PROT_READ | PROT_WRITE), SyscallSucceeds());
    volatile char* bytes = reinterpret_cast<volatile char*>(page);
    EXPECT_EQ(bytes[0], 'E');
    bytes[0] = 'M';
    EXPECT_EQ(bytes[0], 'M');
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(*reinterpret_cast<const volatile char*>(&kElfRodataTestBlock[0]), 'E');
}

TEST_F(MMapProcTest, RemountNoexecPreservesActiveExecMapping) {
  if (!test_helper::HasSysAdmin()) {
    if (test_helper::IsStarnix()) {
      ADD_FAILURE() << "Expected CAP_SYS_ADMIN on Starnix";
    } else {
      GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
    }
    return;
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedTempDir temp_dir;
  auto mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("tmpfs", temp_dir.path(), "tmpfs"));

  std::string file_path = temp_dir.path() + "/exec_file";
  ASSERT_NO_FATAL_FAILURE(CreateExecutableFile(file_path, page_size, 0xCC));
  fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  auto shared_exec = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_EXEC, MAP_SHARED, fd.get(), /*offset=*/0));
  auto private_exec = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd.get(), /*offset=*/0));

  ASSERT_THAT(::mount(nullptr, temp_dir.path().c_str(), nullptr, MS_REMOUNT | MS_NOEXEC, nullptr),
              SyscallSucceeds());

  auto expect_smaps_me = [&](void* addr, bool expected_me) {
    auto entry = FindMemoryMappingExt(addr);
    ASSERT_NE(entry, std::nullopt);
    EXPECT_EQ(entry->ContainsFlag("me"), expected_me);
  };

  for (void* addr : {shared_exec.mapping(), private_exec.mapping()}) {
    ASSERT_NO_FATAL_FAILURE(expect_smaps_me(addr, true));
    ASSERT_THAT(mprotect(addr, page_size, PROT_READ), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(expect_smaps_me(addr, true));
    ASSERT_THAT(mprotect(addr, page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());
  }

  // Promoting a private executable mapping onto a copy-on-write child after remounting MS_NOEXEC
  // must preserve exec eligibility across subsequent PROT_READ -> PROT_READ | PROT_EXEC
  // transitions.
  ASSERT_THAT(mprotect(private_exec.mapping(), page_size, PROT_READ | PROT_WRITE),
              SyscallSucceeds());
  volatile uint8_t* private_bytes = static_cast<volatile uint8_t*>(private_exec.mapping());
  EXPECT_EQ(private_bytes[0], 0xCC);
  private_bytes[0] = 0x90;
  EXPECT_EQ(private_bytes[0], 0x90);
  EXPECT_EQ(static_cast<const volatile uint8_t*>(shared_exec.mapping())[0], 0xCC);
  ASSERT_NO_FATAL_FAILURE(expect_smaps_me(private_exec.mapping(), true));
  ASSERT_THAT(mprotect(private_exec.mapping(), page_size, PROT_READ), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_smaps_me(private_exec.mapping(), true));
  ASSERT_THAT(mprotect(private_exec.mapping(), page_size, PROT_READ | PROT_EXEC),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_smaps_me(private_exec.mapping(), true));
  EXPECT_EQ(private_bytes[0], 0x90);

  for (int flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(flags);
    auto fresh_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, page_size, PROT_READ, flags, fd.get(), /*offset=*/0));
    ASSERT_NO_FATAL_FAILURE(expect_smaps_me(fresh_ro.mapping(), false));
    EXPECT_THAT(mprotect(fresh_ro.mapping(), page_size, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));
  }
}

TEST_F(MMapProcTest, SmapsRssSplitMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t kSize = 5 * page_size;

  int flags = MAP_ANON | MAP_PRIVATE;
  // Map 5 pages.
  void* mapped = mmap(nullptr, kSize, PROT_READ | PROT_WRITE, flags, -1, 0);
  ASSERT_NE(mapped, nullptr) << "errno=" << errno << ", " << strerror(errno);

  // Mark pages 0 and 4 as non-readable/non-writable. They act as guard pages to avoid coalescing.
  SAFE_SYSCALL(mprotect(mapped, page_size, PROT_NONE));
  SAFE_SYSCALL(
      mprotect(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mapped) + (4 * page_size)),
               page_size, PROT_NONE));

  // Add some attribute that is invisible to Zircon. That will make Starnix see 3 separate mappings
  // where Zircon will only see one.
  SAFE_SYSCALL(
      madvise(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mapped) + (2 * page_size)),
              page_size, MADV_WIPEONFORK));

  // Commit pages 1-3 by writing some data.
  for (int i = 1; i < 4; i++) {
    volatile char* data = reinterpret_cast<char*>(mapped) + i * page_size;
    data[0] = 42;
  }

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &smaps));

  // Check that all the mappings (pages 1-3) are present in smaps, with a non-zero Rss.
  auto first_mapping =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(mapped) + page_size, smaps);
  ASSERT_NE(first_mapping, std::nullopt);
  EXPECT_EQ(first_mapping->end - first_mapping->start, page_size);
  EXPECT_GT(first_mapping->rss, 0u);
  auto middle_mapping = test_helper::find_memory_mapping_ext(
      reinterpret_cast<uintptr_t>(mapped) + (2 * page_size), smaps);
  ASSERT_NE(middle_mapping, std::nullopt);
  EXPECT_EQ(middle_mapping->end - middle_mapping->start, page_size);
  EXPECT_GT(middle_mapping->rss, 0u);
  auto last_mapping = test_helper::find_memory_mapping_ext(
      reinterpret_cast<uintptr_t>(mapped) + (3 * page_size), smaps);
  ASSERT_NE(last_mapping, std::nullopt);
  EXPECT_EQ(last_mapping->end - last_mapping->start, page_size);
  EXPECT_GT(last_mapping->rss, 0u);

  SAFE_SYSCALL(munmap(mapped, kSize));
}

TEST_F(MMapProcTest, SmapsRssSplitMappingsStrict) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t kSize = 5 * page_size;

  int flags = MAP_ANON | MAP_PRIVATE;
  // Map 5 pages.
  void* mapped = mmap(nullptr, kSize, PROT_READ | PROT_WRITE, flags, -1, 0);
  ASSERT_NE(mapped, nullptr) << "errno=" << errno << ", " << strerror(errno);

  // Mark pages 0 and 4 as non-readable/non-writable. They act as guard pages to avoid coalescing.
  SAFE_SYSCALL(mprotect(mapped, page_size, PROT_NONE));
  SAFE_SYSCALL(
      mprotect(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mapped) + (4 * page_size)),
               page_size, PROT_NONE));

  // Add some attribute that is invisible to Zircon. That will make Starnix see 3 separate mappings
  // where Zircon will only see one.
  SAFE_SYSCALL(
      madvise(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mapped) + (2 * page_size)),
              page_size, MADV_WIPEONFORK));

  // Commit the middle page by writing some data.
  volatile char* data = reinterpret_cast<char*>(mapped) + (2 * page_size);
  data[0] = 42;

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &smaps));

  // Check that all the mappings (pages 1-3) are present in smaps, with a non-zero Rss.
  auto first_mapping =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(mapped) + page_size, smaps);
  ASSERT_NE(first_mapping, std::nullopt);
  EXPECT_EQ(first_mapping->end - first_mapping->start, page_size);
  // First mapping is uncommitted
  EXPECT_EQ(first_mapping->rss, 0u);
  auto middle_mapping = test_helper::find_memory_mapping_ext(
      reinterpret_cast<uintptr_t>(mapped) + (2 * page_size), smaps);
  ASSERT_NE(middle_mapping, std::nullopt);
  EXPECT_EQ(middle_mapping->end - middle_mapping->start, page_size);
  // Second mapping is committed.
  EXPECT_GT(middle_mapping->rss, 0u);
  auto last_mapping = test_helper::find_memory_mapping_ext(
      reinterpret_cast<uintptr_t>(mapped) + (3 * page_size), smaps);
  ASSERT_NE(last_mapping, std::nullopt);
  EXPECT_EQ(last_mapping->end - last_mapping->start, page_size);
  // Third mapping is uncommitted.
  EXPECT_EQ(last_mapping->rss, 0u);

  SAFE_SYSCALL(munmap(mapped, kSize));
}

TEST_F(MMapProcTest, UncommittedProtNoneAndAccessibleMappingsOnFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t kSize = 6 * page_size;

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kSize, PROT_READ | PROT_WRITE,
                                               MAP_ANON | MAP_PRIVATE, -1, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  void* mapped = mapping->mapping();

  uintptr_t base = reinterpret_cast<uintptr_t>(mapped);
  void* page0 = reinterpret_cast<void*>(base);
  void* page1 = reinterpret_cast<void*>(base + page_size);
  void* page2 = reinterpret_cast<void*>(base + 2 * page_size);
  void* page3 = reinterpret_cast<void*>(base + 3 * page_size);
  void* page4 = reinterpret_cast<void*>(base + 4 * page_size);
  void* page5 = reinterpret_cast<void*>(base + 5 * page_size);

  // Pages 0 and 5 are outer PROT_NONE guard pages; page 2 is an inner uncommitted PROT_NONE page.
  SAFE_SYSCALL(mprotect(page0, page_size, PROT_NONE));
  SAFE_SYSCALL(mprotect(page2, page_size, PROT_NONE));
  SAFE_SYSCALL(mprotect(page5, page_size, PROT_NONE));

  // Commit pages 1, 3, and 4, then set distinct accessible protections (rw-p, r--p, r-xp).
  reinterpret_cast<volatile char*>(page1)[0] = 1;
  reinterpret_cast<volatile char*>(page3)[0] = 2;
  reinterpret_cast<volatile char*>(page4)[0] = 3;

  SAFE_SYSCALL(mprotect(page3, page_size, PROT_READ));
  SAFE_SYSCALL(mprotect(page4, page_size, PROT_READ | PROT_EXEC));

  auto verify_smaps = [&]() {
    std::string smaps;
    ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &smaps));

    auto rw_mapping =
        test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(page1), smaps);
    ASSERT_NE(rw_mapping, std::nullopt);
    EXPECT_EQ(rw_mapping->end - rw_mapping->start, page_size);
    EXPECT_EQ(rw_mapping->perms, "rw-p");
    EXPECT_EQ(rw_mapping->rss, page_size / 1024);

    auto prot_none_mapping =
        test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(page2), smaps);
    ASSERT_NE(prot_none_mapping, std::nullopt);
    EXPECT_EQ(prot_none_mapping->end - prot_none_mapping->start, page_size);
    EXPECT_EQ(prot_none_mapping->perms, "---p");
    EXPECT_EQ(prot_none_mapping->rss, 0u);

    auto ro_mapping =
        test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(page3), smaps);
    ASSERT_NE(ro_mapping, std::nullopt);
    EXPECT_EQ(ro_mapping->end - ro_mapping->start, page_size);
    EXPECT_EQ(ro_mapping->perms, "r--p");
    EXPECT_EQ(ro_mapping->rss, page_size / 1024);

    auto rx_mapping =
        test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(page4), smaps);
    ASSERT_NE(rx_mapping, std::nullopt);
    EXPECT_EQ(rx_mapping->end - rx_mapping->start, page_size);
    EXPECT_EQ(rx_mapping->perms, "r-xp");
    EXPECT_EQ(rx_mapping->rss, page_size / 1024);
  };

  ASSERT_NO_FATAL_FAILURE(verify_smaps());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] { ASSERT_NO_FATAL_FAILURE(verify_smaps()); });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(MMapProcTest, CommittedProtNonePrivateMemoryOnFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t kSize = 5 * page_size;

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kSize, PROT_READ | PROT_WRITE,
                                               MAP_ANON | MAP_PRIVATE, -1, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  VerifyCommittedProtNoneMemoryOnFork(mapping->mapping(), page_size);
}

TEST_F(MMapProcTest, CommittedProtNoneFileCowMemoryOnFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t kSize = 5 * page_size;

  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);
  SAFE_SYSCALL(ftruncate(temp_file.fd(), kSize));

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kSize, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                                               temp_file.fd(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  VerifyCommittedProtNoneMemoryOnFork(mapping->mapping(), page_size);
}

TEST_F(MMapProcTest, MadviseUpdateFlagsErrorsAndPartialUpdates) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  auto region = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(5 * page_size));
  ASSERT_THAT(mprotect(region.at(0), page_size, PROT_NONE), SyscallSucceeds());
  ASSERT_THAT(mprotect(region.at(4 * page_size), page_size, PROT_NONE), SyscallSucceeds());
  void* page0 = region.at(page_size);
  void* hole = region.at(2 * page_size);
  void* page2 = region.at(3 * page_size);

  // Unaligned addresses fail with EINVAL even for zero-length calls.
  EXPECT_THAT(madvise(region.at(page_size + 1), 0, MADV_DONTFORK), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(madvise(region.at(page_size + 1), page_size, MADV_DONTFORK),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(madvise(region.at(page_size + 1), 0, MADV_WIPEONFORK), SyscallFailsWithErrno(EINVAL));

  // Zero-length calls succeed on mapped, null, unmapped, and out-of-range page-aligned addresses.
  void* high_addr = reinterpret_cast<void*>(0xffff800000000000ULL);
  EXPECT_THAT(madvise(page0, 0, MADV_DONTFORK), SyscallSucceeds());
  EXPECT_THAT(madvise(nullptr, 0, MADV_DONTFORK), SyscallSucceeds());
  EXPECT_THAT(madvise(nullptr, 0, MADV_DOFORK), SyscallSucceeds());
  EXPECT_THAT(madvise(high_addr, 0, MADV_DONTFORK), SyscallSucceeds());
  EXPECT_THAT(madvise(high_addr, page_size, MADV_DONTFORK), SyscallFailsWithErrno(ENOMEM));

  // Punch a middle hole: spanning it updates both mapped ends while returning ENOMEM, and a
  // trailing-hole MADV_DOFORK clears page0 while leaving page2 untouched.
  ASSERT_THAT(munmap(hole, page_size), SyscallSucceeds());
  EXPECT_THAT(madvise(hole, 0, MADV_DONTFORK), SyscallSucceeds());
  EXPECT_THAT(madvise(hole, page_size, MADV_DONTFORK), SyscallFailsWithErrno(ENOMEM));

  EXPECT_THAT(madvise(page0, 3 * page_size, MADV_DONTFORK), SyscallFailsWithErrno(ENOMEM));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page0, "dc", true));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page2, "dc", true));

  EXPECT_THAT(madvise(page0, 2 * page_size, MADV_DOFORK), SyscallFailsWithErrno(ENOMEM));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page0, "dc", false));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page2, "dc", true));

  // On EINVAL (e.g. MADV_WIPEONFORK hitting a shared mapping), preceding mappings are updated
  // before the walk aborts, and subsequent mappings are left untouched.
  auto mixed =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(6 * page_size, PROT_NONE));
  void* mixed_hole = mixed.at(page_size);
  void* priv0 = mixed.at(2 * page_size);
  void* shared = mixed.at(3 * page_size);
  void* priv1 = mixed.at(4 * page_size);
  ASSERT_EQ(mmap(priv0, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                 -1, 0),
            priv0)
      << strerror(errno);
  ASSERT_EQ(mmap(shared, page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
                 -1, 0),
            shared)
      << strerror(errno);
  ASSERT_EQ(mmap(priv1, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                 -1, 0),
            priv1)
      << strerror(errno);

  EXPECT_THAT(madvise(priv0, 3 * page_size, MADV_WIPEONFORK), SyscallFailsWithErrno(EINVAL));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(priv0, "wf", true));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(shared, "wf", false));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(priv1, "wf", false));

  // If a leading unmapped gap precedes an EINVAL mapping, EINVAL wins while prior mapped ranges
  // still apply their updates.
  ASSERT_THAT(madvise(priv0, page_size, MADV_KEEPONFORK), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(priv0, "wf", false));
  ASSERT_THAT(munmap(mixed_hole, page_size), SyscallSucceeds());
  EXPECT_THAT(madvise(mixed_hole, 3 * page_size, MADV_WIPEONFORK), SyscallFailsWithErrno(EINVAL));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(priv0, "wf", true));
}

TEST_F(MMapProcTest, MadviseDontDumpSplitMergeAndOrdering) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  // Use outer PROT_NONE guard pages so pages 1..=3 cannot coalesce with unrelated mappings.
  auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(5 * page_size));
  ASSERT_THAT(mprotect(mapping.at(0), page_size, PROT_NONE), SyscallSucceeds());
  ASSERT_THAT(mprotect(mapping.at(4 * page_size), page_size, PROT_NONE), SyscallSucceeds());

  void* page1 = mapping.at(page_size);
  void* page2 = mapping.at(2 * page_size);
  void* page3 = mapping.at(3 * page_size);
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page1, "dd", false, 3 * page_size));

  // Non-page-aligned length rounds up to a page boundary and splits pages 1..=3 into three VMAs.
  ASSERT_THAT(madvise(page2, 1, MADV_DONTDUMP), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page1, "dd", false, page_size));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page2, "dd", true, page_size));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page3, "dd", false, page_size));

  // Verify Linux proc_pid_smaps(5) VmFlags ordering: `wf` precedes `dd`.
  ASSERT_THAT(madvise(page2, page_size, MADV_WIPEONFORK), SyscallSucceeds());
  auto wf_dd = FindMemoryMappingExt(page2);
  ASSERT_NE(wf_dd, std::nullopt);
  auto wf_it = std::ranges::find(wf_dd->vm_flags, "wf");
  auto dd_it = std::ranges::find(wf_dd->vm_flags, "dd");
  ASSERT_NE(wf_it, wf_dd->vm_flags.end());
  ASSERT_NE(dd_it, wf_dd->vm_flags.end());
  EXPECT_LT(wf_it, dd_it);

  // Clearing WIPEONFORK and DONTDUMP merges pages 1..=3 back into a single VMA without `dd`.
  ASSERT_THAT(madvise(page2, page_size, MADV_KEEPONFORK), SyscallSucceeds());
  ASSERT_THAT(madvise(page2, page_size, MADV_DODUMP), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page1, "dd", false, 3 * page_size));

  // MADV_DONTDUMP / MADV_DODUMP also work on shared anonymous and private/shared file mappings.
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);
  ASSERT_THAT(ftruncate(temp_file.fd(), static_cast<off_t>(2 * page_size)), SyscallSucceeds());

  auto shared_anon = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_READ | PROT_WRITE, MAP_SHARED));
  auto priv_file = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, temp_file.fd(), 0));
  auto shared_file = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_SHARED, temp_file.fd(), 0));

  for (test_helper::ScopedMMap* m : {&shared_anon, &priv_file, &shared_file}) {
    ASSERT_THAT(madvise(m->at(0), page_size, MADV_DONTDUMP), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(m->at(0), "dd", true));
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(m->at(page_size), "dd", false));
    ASSERT_THAT(madvise(m->at(0), page_size, MADV_DODUMP), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(m->at(0), "dd", false));
  }
}

TEST_F(MMapProcTest, MadviseDontDumpErrorsAndUnmappedHoles) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  auto region = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(3 * page_size));
  void* page0 = region.at(0);
  void* page1 = region.at(page_size);
  void* page2 = region.at(2 * page_size);

  ASSERT_THAT(munmap(page1, page_size), SyscallSucceeds());
  EXPECT_THAT(madvise(page1, page_size, MADV_DONTDUMP), SyscallFailsWithErrno(ENOMEM));
  EXPECT_THAT(madvise(page1, page_size, MADV_DODUMP), SyscallFailsWithErrno(ENOMEM));

  EXPECT_THAT(madvise(page0, 3 * page_size, MADV_DONTDUMP), SyscallFailsWithErrno(ENOMEM));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page0, "dd", true));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page2, "dd", true));

  EXPECT_THAT(madvise(page0, 2 * page_size, MADV_DODUMP), SyscallFailsWithErrno(ENOMEM));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page0, "dd", false));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page2, "dd", true));
}

TEST_F(MMapProcTest, MadviseDontDumpPreservedAcrossForkMprotectAndMremap) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(4 * page_size));
  ASSERT_THAT(mprotect(mapping.at(0), page_size, PROT_NONE), SyscallSucceeds());
  ASSERT_THAT(mprotect(mapping.at(3 * page_size), page_size, PROT_NONE), SyscallSucceeds());
  void* page1 = mapping.at(page_size);
  void* page2 = mapping.at(2 * page_size);
  ASSERT_THAT(madvise(page1, page_size, MADV_DONTDUMP), SyscallSucceeds());

  // `mprotect` preserves `dd` across permission transitions including PROT_NONE.
  for (int prot : {PROT_READ, PROT_NONE, PROT_READ | PROT_WRITE}) {
    ASSERT_THAT(mprotect(page1, page_size, prot), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page1, "dd", true));
  }

  // `fork` inherits `dd` in the child; clearing `dd` in the child does not affect the parent.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page1, "dd", true));
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page2, "dd", false));
    ASSERT_THAT(madvise(page1, page_size, MADV_DODUMP), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page1, "dd", false));
  });
  ASSERT_TRUE(helper.WaitForChildren());
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(page1, "dd", true));

  // `mremap` in-place grow, fixed move+grow, and MREMAP_DONTUNMAP preserve `dd`.
  auto reserved =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(3 * page_size));
  void* live_addr = reserved.at(0);
  reserved.Unmap();
  void* mapped = mmap(live_addr, page_size, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
  ASSERT_EQ(mapped, live_addr) << strerror(errno);
  size_t live_len = page_size;
  auto unmap_live =
      fit::defer([&] { EXPECT_THAT(munmap(live_addr, live_len), SyscallSucceeds()); });

  ASSERT_THAT(madvise(live_addr, page_size, MADV_DONTDUMP), SyscallSucceeds());
  void* grown = mremap(live_addr, page_size, 2 * page_size, 0);
  ASSERT_EQ(grown, live_addr) << strerror(errno);
  live_len = 2 * page_size;
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(grown, "dd", true, 2 * page_size));

  auto fixed_dst =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(3 * page_size, PROT_NONE));
  void* moved = mremap(live_addr, 2 * page_size, 3 * page_size, MREMAP_MAYMOVE | MREMAP_FIXED,
                       fixed_dst.mapping());
  ASSERT_EQ(moved, fixed_dst.mapping()) << strerror(errno);
  unmap_live.cancel();  // Ownership moved into `fixed_dst`.
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(moved, "dd", true, 3 * page_size));

  void* dontunmap_dst =
      mremap(moved, 3 * page_size, 3 * page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr);
  ASSERT_NE(dontunmap_dst, MAP_FAILED) << strerror(errno);
  auto unmap_dontunmap =
      fit::defer([&] { EXPECT_THAT(munmap(dontunmap_dst, 3 * page_size), SyscallSucceeds()); });
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(moved, "dd", true));
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(dontunmap_dst, "dd", true));

  // `mremap` shared copy (`old_length == 0`) preserves `dd`.
  auto shared = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE, MAP_SHARED));
  ASSERT_THAT(madvise(shared.mapping(), page_size, MADV_DONTDUMP), SyscallSucceeds());
  void* shared_copy = mremap(shared.mapping(), 0, page_size, MREMAP_MAYMOVE);
  ASSERT_NE(shared_copy, MAP_FAILED) << strerror(errno);
  auto unmap_shared_copy =
      fit::defer([&] { EXPECT_THAT(munmap(shared_copy, page_size), SyscallSucceeds()); });
  ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(shared_copy, "dd", true));
}

TEST_F(MMapProcTest, MadviseDontDumpGrowsDownInheritsFlag) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // Reserve enough space below the MAP_GROWSDOWN mapping to satisfy Linux's 256-page guard gap.
  const size_t reserve_size = 300 * page_size;
  auto reserved =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(reserve_size, PROT_NONE));
  const uintptr_t base_addr = reserved.address();
  const uintptr_t stack_addr = base_addr + (299 * page_size);
  const uintptr_t grow_addr = base_addr + (298 * page_size);
  reserved.Unmap();

  void* stack_page = reinterpret_cast<void*>(stack_addr);
  void* grow_page = reinterpret_cast<void*>(grow_addr);
  void* mapped = mmap(stack_page, page_size, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_GROWSDOWN | MAP_FIXED, -1, 0);
  ASSERT_EQ(mapped, stack_page) << strerror(errno);
  auto unmap_stack =
      fit::defer([&] { EXPECT_THAT(munmap(grow_page, 2 * page_size), SyscallSucceeds()); });

  ASSERT_THAT(madvise(stack_page, page_size, MADV_DONTDUMP), SyscallSucceeds());
  // Touch the page immediately below to trigger downward expansion.
  *reinterpret_cast<volatile std::byte*>(grow_addr) = std::byte{0x42};

  auto grown = FindMemoryMappingExt(grow_page);
  ASSERT_NE(grown, std::nullopt);
  EXPECT_TRUE(grown->ContainsFlag("gd"));
  EXPECT_TRUE(grown->ContainsFlag("dd"));
}

class MMapProcStatmTest : public ProcTestBase, public testing::WithParamInterface<int> {
 protected:
  void ReadStatm(size_t* vm_size_out, size_t* rss_size_out) {
    std::string statm;
    ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/statm", &statm));

    auto parts = SplitString(statm, " ", fxl::kTrimWhitespace, fxl::kSplitWantAll);
    EXPECT_EQ(parts.size(), 7U) << statm;

    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    if (vm_size_out) {
      size_t vm_size_pages = 0;
      EXPECT_TRUE(fxl::StringToNumberWithError(parts[0], &vm_size_pages)) << parts[0];
      *vm_size_out = vm_size_pages * page_size;
    }

    if (rss_size_out) {
      size_t rss_size_pages = 0;
      EXPECT_TRUE(fxl::StringToNumberWithError(parts[1], &rss_size_pages)) << parts[1];
      *rss_size_out = rss_size_pages * page_size;
    }
  }
};

TEST_P(MMapProcStatmTest, RssAfterUnmap) {
  const size_t kSize = 4 * 1024 * 1024;

  size_t vm_size_base;
  size_t rss_base;
  ASSERT_NO_FATAL_FAILURE(ReadStatm(&vm_size_base, &rss_base));

  int flags = MAP_ANON | GetParam();
  void* mapped = mmap(nullptr, kSize, PROT_READ | PROT_WRITE, flags, -1, 0);
  ASSERT_NE(mapped, nullptr) << "errno=" << errno << ", " << strerror(errno);

  size_t vm_size_mapped;
  size_t rss_mapped;
  ReadStatm(&vm_size_mapped, &rss_mapped);
  EXPECT_GT(vm_size_mapped, vm_size_base);

  // Commit the allocated pages by writing some data.
  volatile char* data = reinterpret_cast<char*>(mapped);
  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  for (size_t i = 0; i < kSize; i += page_size) {
    data[i] = 42;
  }

  size_t vm_size_committed;
  size_t rss_committed;
  ReadStatm(&vm_size_committed, &rss_committed);
  EXPECT_GT(vm_size_committed, vm_size_base);
  EXPECT_GT(rss_committed, rss_base);
  EXPECT_GT(rss_committed, rss_mapped);

  // Unmap half of the allocation.
  SAFE_SYSCALL(munmap(mapped, kSize / 2));

  size_t vm_size_unmapped_half;
  size_t rss_unmapped_half;
  ReadStatm(&vm_size_unmapped_half, &rss_unmapped_half);
  EXPECT_GT(vm_size_unmapped_half, vm_size_base);
  EXPECT_LT(vm_size_unmapped_half, vm_size_mapped);
  EXPECT_GT(rss_unmapped_half, rss_mapped);
  EXPECT_LT(rss_unmapped_half, rss_committed);

  // Unmap the rest of the allocation
  SAFE_SYSCALL(munmap(reinterpret_cast<char*>(mapped) + kSize / 2, kSize / 2));
  size_t vm_size_unmapped_all;
  size_t rss_unmapped_all;
  ReadStatm(&vm_size_unmapped_all, &rss_unmapped_all);
  EXPECT_LT(vm_size_unmapped_all, vm_size_unmapped_half);
  EXPECT_LT(rss_unmapped_all, rss_unmapped_half);
}

TEST_P(MMapProcStatmTest, RssAfterMapOverride) {
  const size_t kSize = 4 * 1024 * 1024;

  size_t vm_size_base;
  size_t rss_base;
  ASSERT_NO_FATAL_FAILURE(ReadStatm(&vm_size_base, &rss_base));

  int flags = MAP_ANON | MAP_POPULATE | GetParam();
  void* mapped = mmap(nullptr, kSize, PROT_READ | PROT_WRITE, flags, -1, 0);
  ASSERT_NE(mapped, nullptr) << "errno=" << errno << ", " << strerror(errno);

  size_t vm_size_mapped;
  size_t rss_mapped;
  ReadStatm(&vm_size_mapped, &rss_mapped);
  EXPECT_GT(vm_size_mapped, vm_size_base);
  EXPECT_GT(rss_mapped, rss_base);

  // Map middle the region again without MAP_POPULATE. This should release memory.
  flags = MAP_ANON | MAP_FIXED | GetParam();
  void* remap_addr = reinterpret_cast<char*>(mapped) + kSize / 4;
  void* mapped2 = mmap(remap_addr, kSize / 2, PROT_READ | PROT_WRITE, flags, -1, 0);
  EXPECT_EQ(mapped2, remap_addr);

  size_t vm_size_remapped;
  size_t rss_remapped;
  ReadStatm(&vm_size_remapped, &rss_remapped);
  EXPECT_LT(rss_remapped, rss_mapped);

  munmap(mapped, kSize);
}

TEST_P(MMapProcStatmTest, VmSizeWithProtNoneOnForkAfterSmaps) {
  const size_t kSize = 4 * 1024 * 1024;

  size_t vm_size_base = 0;
  ASSERT_NO_FATAL_FAILURE(ReadStatm(&vm_size_base, nullptr));

  int flags = MAP_ANON | GetParam();
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kSize, PROT_NONE, flags, -1, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  void* mapped = mapping->mapping();

  // Compare against `vm_size_base + kSize / 2` to tolerate small (~64 KiB) heap arena
  // fluctuations from temporary string buffers in `ReadFileToString` while still verifying
  // that the 4 MiB PROT_NONE mapping is accounted for in `VmSize`.
  size_t vm_size_parent = 0;
  ASSERT_NO_FATAL_FAILURE(ReadStatm(&vm_size_parent, nullptr));
  EXPECT_GT(vm_size_parent, vm_size_base + kSize / 2);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Read /proc/self/smaps before /proc/self/statm. In Starnix, MemoryManager::snapshot_of
    // marks forked mappings as MappingMode::Lazy, and MemoryManager::get_stats (statm) computes
    // vm_size from Zircon user VMAR mappings that are materialized when smaps is generated.
    std::string smaps;
    ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &smaps));
    auto forked_mapping =
        test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(mapped), smaps);
    ASSERT_NE(forked_mapping, std::nullopt);
    EXPECT_GE(forked_mapping->end - forked_mapping->start, kSize);
    EXPECT_EQ(forked_mapping->rss, 0u);

    size_t vm_size_child = 0;
    ASSERT_NO_FATAL_FAILURE(ReadStatm(&vm_size_child, nullptr));
    EXPECT_GT(vm_size_child, vm_size_base + kSize / 2);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

INSTANTIATE_TEST_SUITE_P(Private, MMapProcStatmTest, testing::Values(MAP_PRIVATE));
INSTANTIATE_TEST_SUITE_P(Shared, MMapProcStatmTest, testing::Values(MAP_SHARED));

// The initial layout for each test is:
//
// ---- 0x00000000
//  ~~
// ---- lowest_addr_                      - start of the playground area, offset 0
//  ~~
// ---- lowest_guard_region_page          - start of guard region (not a mapping)
// 256 pages
// ---- initial_grows_down_low            - start of MAP_GROWSDOWN mapping at the start of the test
// 2 pages (initially, expected to grow)
// ---- grows_down_high                   - end of MAP_GROWSDOWN mapping
// 16 pages
// ---- highest_addr_                     - end of the playground area, offset playground_size()
class MapGrowsdownTest : public testing::Test {
 protected:
  void SetUp() override {
    page_size_ = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    playground_size_ = 8 * 1024 * page_size_;

    // Find a large portion of unused address space to use in tests.
    void* base_addr =
        mmap(nullptr, playground_size_, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(base_addr, MAP_FAILED) << "mmap failed: " << strerror(errno) << "(" << errno << ")";
    SAFE_SYSCALL(munmap(base_addr, playground_size_));
    lowest_addr_ = static_cast<std::byte*>(base_addr);
    highest_addr_ = lowest_addr_ + playground_size_;

    // Create a new mapping with MAP_GROWSDOWN a bit below the top of the playground.
    initial_grows_down_size_ = 2 * page_size();
    initial_grows_down_low_offset_ = playground_size() - 16 * page_size();

    void* grow_initial_low_address =
        MapRelative(initial_grows_down_low_offset_, initial_grows_down_size_,
                    PROT_READ | PROT_WRITE, MAP_GROWSDOWN);
    ASSERT_NE(grow_initial_low_address, MAP_FAILED)
        << "mmap failed: " << strerror(errno) << "(" << errno << ")";
    ASSERT_EQ(grow_initial_low_address, OffsetToAddress(initial_grows_down_low_offset_));
    grows_down_high_offset_ = initial_grows_down_low_offset_ + initial_grows_down_size_;
  }

  void TearDown() override { SAFE_SYSCALL(munmap(lowest_addr_, playground_size_)); }

  void* MapRelative(size_t offset, size_t len, int prot, int flags) {
    return mmap(OffsetToAddress(offset), len, prot, flags | MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                -1, 0);
  }

  // Tests that a read at |offset| within the playground generates a fault.
  bool TestThatReadSegfaults(intptr_t offset) {
    return TestThatAccessSegfaults(OffsetToAddress(offset), test_helper::AccessType::Read);
  }

  // Tests that a write at |offset| within the playground generates a fault.
  bool TestThatWriteSegfaults(intptr_t offset) {
    return TestThatAccessSegfaults(OffsetToAddress(offset), test_helper::AccessType::Write);
  }

  std::byte* OffsetToAddress(intptr_t offset) { return lowest_addr_ + offset; }

  char ReadAtOffset(intptr_t offset) {
    return std::to_integer<char>(*static_cast<volatile std::byte*>(OffsetToAddress(offset)));
  }

  void WriteAtOffset(intptr_t offset) {
    *static_cast<volatile std::byte*>(OffsetToAddress(offset)) = std::byte{};
  }

  void PrintCurrentMappingsToStderr() {
    std::string maps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/maps", &maps));
    fprintf(stderr, "Playground area is [%p, %p)\n", lowest_addr_, highest_addr_);
    fprintf(stderr, "MAP_GROWSDOWN region initially mapped to [%p, %p)\n",
            OffsetToAddress(initial_grows_down_low_offset_),
            OffsetToAddress(grows_down_high_offset_));
    fprintf(stderr, "%s\n", maps.c_str());
  }

  void ResetPartialTransferMappings() {
    std::byte* page_a = OffsetToAddress(initial_grows_down_low_offset() - 2 * page_size());
    std::byte* page_c = OffsetToAddress(initial_grows_down_low_offset());
    SAFE_SYSCALL(munmap(page_a, 2 * page_size()));
    ASSERT_EQ(MapRelative(initial_grows_down_low_offset() - 2 * page_size(), page_size(),
                          PROT_READ | PROT_WRITE, MAP_GROWSDOWN),
              page_a);
    memset(page_a, 'a', page_size());
    memset(page_c, 'c', page_size());
  }

  size_t page_size() const { return page_size_; }
  size_t playground_size() const { return playground_size_; }

  size_t initial_grows_down_size() const { return initial_grows_down_size_; }
  intptr_t initial_grows_down_low_offset() const { return initial_grows_down_low_offset_; }
  intptr_t grows_down_high_offset() const { return grows_down_high_offset_; }

  std::byte* lowest_addr() const { return lowest_addr_; }
  std::byte* highest_addr() const { return highest_addr_; }

 private:
  size_t page_size_;
  size_t initial_grows_down_size_;
  intptr_t initial_grows_down_low_offset_;
  intptr_t grows_down_high_offset_;
  size_t playground_size_;
  std::byte* lowest_addr_;
  std::byte* highest_addr_;
};

TEST_F(MapGrowsdownTest, Grow) {
  size_t expected_guard_region_size = 256 * page_size();

  // Create a mapping 4 guard page regions below the first mapping to constrain growth.
  size_t gap_to_next_mapping = 4 * expected_guard_region_size;
  intptr_t constraint_offset = initial_grows_down_low_offset() - gap_to_next_mapping;
  void* constraint_mapping = MapRelative(constraint_offset, page_size(), PROT_NONE, 0);
  ASSERT_NE(constraint_mapping, MAP_FAILED)
      << "mmap failed: " << strerror(errno) << "(" << errno << ")";

  // Read from pages sequentially in the guard regions from just below the MAP_GROWSDOWN mapping
  // down to the edge of the second mapping.
  for (size_t i = 0; i < 4 * expected_guard_region_size / page_size(); i += 128) {
    ASSERT_EQ(ReadAtOffset(initial_grows_down_low_offset() - i * page_size()), 0);
  }
  ASSERT_EQ(
      ReadAtOffset(initial_grows_down_low_offset() - 4 * expected_guard_region_size + page_size()),
      0);

  // We should have grown our MAP_GROWSDOWN mapping to touch constraint_mapping. Test by trying to
  // make a new mapping immediately above constraint_mapping with MAP_FIXED_NOREPLACE - this should
  // fail with EXXIST.
  intptr_t test_mapping_offset = constraint_offset + page_size();
  void* desired_test_mapping_address = OffsetToAddress(test_mapping_offset);
  void* rv = mmap(desired_test_mapping_address, page_size(), PROT_READ,
                  MAP_FIXED_NOREPLACE | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  EXPECT_EQ(rv, MAP_FAILED);
  EXPECT_EQ(errno, EEXIST);

  size_t expected_growsdown_final_size = initial_grows_down_size() + 4 * expected_guard_region_size;
  intptr_t final_grows_down_offset = grows_down_high_offset() - expected_growsdown_final_size;
  std::byte* final_grows_down_address = OffsetToAddress(final_grows_down_offset);
  SAFE_SYSCALL(munmap(final_grows_down_address, expected_growsdown_final_size));
  SAFE_SYSCALL(munmap(constraint_mapping, gap_to_next_mapping));
}

std::optional<size_t> ReadVmStkKb() {
  std::string status;
  if (!files::ReadFileToString("/proc/self/status", &status)) {
    return std::nullopt;
  }
  for (const auto& line :
       fxl::SplitString(status, "\n", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty)) {
    if (cpp20::starts_with(line, "VmStk:")) {
      size_t value = 0;
      if (sscanf(line.data(), "VmStk: %zu kB", &value) == 1) {
        return value;
      }
    }
  }
  return std::nullopt;
}

std::optional<size_t> ReadMainStackVmaSizeKb() {
  std::string maps;
  if (!files::ReadFileToString("/proc/self/maps", &maps)) {
    return std::nullopt;
  }
  auto info = test_helper::find_memory_mapping(
      [](const test_helper::MemoryMapping& mapping) { return mapping.pathname == "[stack]"; },
      maps);
  if (!info.has_value()) {
    return std::nullopt;
  }
  return (info->end - info->start) / 1024;
}

TEST_F(MapGrowsdownTest, VmStkUpdatesOnGrowAndUnmap) {
  const size_t page_size_kb = page_size() / 1024;

  const std::optional<size_t> main_stack_kb = ReadMainStackVmaSizeKb();
  ASSERT_TRUE(main_stack_kb.has_value());
  EXPECT_GT(*main_stack_kb, 0u);

  const std::optional<size_t> initial_vm_stk_kb = ReadVmStkKb();
  ASSERT_TRUE(initial_vm_stk_kb.has_value());
  // Initial VmStk includes the main thread's [stack] VMA plus the 2-page MAP_GROWSDOWN mapping
  // created in MapGrowsdownTest::SetUp().
  EXPECT_EQ(*initial_vm_stk_kb, *main_stack_kb + 2 * page_size_kb);

  // Touch 4 pages below the initial 2-page MAP_GROWSDOWN mapping to grow it by 4 pages.
  intptr_t grow_offset = initial_grows_down_low_offset() - 4 * page_size();
  WriteAtOffset(grow_offset);
  ASSERT_EQ(ReadAtOffset(grow_offset), '\0');

  const std::optional<size_t> grown_vm_stk_kb = ReadVmStkKb();
  ASSERT_TRUE(grown_vm_stk_kb.has_value());
  EXPECT_EQ(*grown_vm_stk_kb, *initial_vm_stk_kb + 4 * page_size_kb);

  // Shrink the 6-page MAP_GROWSDOWN region in-place to 4 pages via mremap.
  void* remapped =
      mremap(OffsetToAddress(grow_offset), 6 * page_size(), 4 * page_size(), /*flags=*/0);
  ASSERT_EQ(remapped, OffsetToAddress(grow_offset));

  const std::optional<size_t> after_shrink_vm_stk_kb = ReadVmStkKb();
  ASSERT_TRUE(after_shrink_vm_stk_kb.has_value());
  EXPECT_EQ(*after_shrink_vm_stk_kb, *main_stack_kb + (4 * page_size_kb));

  // Split the 4-page MAP_GROWSDOWN mapping into three mappings via mprotect on the middle 2 pages;
  // all resulting VMAs retain VM_GROWSDOWN so VmStk is unchanged.
  const intptr_t middle_offset = grow_offset + static_cast<intptr_t>(page_size());
  ASSERT_THAT(mprotect(OffsetToAddress(middle_offset), 2 * page_size(), PROT_READ),
              SyscallSucceeds());

  const std::optional<size_t> after_split_vm_stk_kb = ReadVmStkKb();
  ASSERT_TRUE(after_split_vm_stk_kb.has_value());
  EXPECT_EQ(*after_split_vm_stk_kb, *main_stack_kb + (4 * page_size_kb));

  // Unmap the middle 2-page split VMA and verify VmStk decreases by 2 pages.
  ASSERT_THAT(munmap(OffsetToAddress(middle_offset), 2 * page_size()), SyscallSucceeds());

  const std::optional<size_t> after_partial_unmap_vm_stk_kb = ReadVmStkKb();
  ASSERT_TRUE(after_partial_unmap_vm_stk_kb.has_value());
  EXPECT_EQ(*after_partial_unmap_vm_stk_kb, *main_stack_kb + (2 * page_size_kb));

  // Unmap the remaining pages of the MAP_GROWSDOWN region.
  ASSERT_THAT(munmap(OffsetToAddress(grow_offset), 4 * page_size()), SyscallSucceeds());

  const std::optional<size_t> after_unmap_vm_stk_kb = ReadVmStkKb();
  ASSERT_TRUE(after_unmap_vm_stk_kb.has_value());
  EXPECT_EQ(*after_unmap_vm_stk_kb, *main_stack_kb);
}

TEST_F(MapGrowsdownTest, TouchPageAbove) {
  // The page immediately above the MAP_GROWSDOWN region is unmapped so issuing a read should SEGV.
  ASSERT_TRUE(TestThatReadSegfaults(grows_down_high_offset()));
}

TEST_F(MapGrowsdownTest, TouchHighestGuardRegionPage) {
  intptr_t highest_guard_region_page_offset = initial_grows_down_low_offset() - page_size();
  intptr_t lowest_guard_region_page_offset = highest_guard_region_page_offset - 512 * page_size();

  // Try making a NOREPLACE mapping just below the guard region.
  intptr_t test_offset = lowest_guard_region_page_offset - page_size();
  std::byte* test_address = OffsetToAddress(test_offset);
  void* test_mapping = mmap(test_address, page_size(), PROT_READ,
                            MAP_FIXED_NOREPLACE | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(test_mapping, MAP_FAILED) << "mmap failed: " << strerror(errno) << "(" << errno << ")";
  ASSERT_EQ(test_mapping, test_address);
  SAFE_SYSCALL(munmap(test_mapping, page_size()));

  // Read from the highest guard region page. This should trigger growth of the MAP_GROWSDOWN
  // mapping by one page.
  EXPECT_EQ(ReadAtOffset(test_offset), '\0');

  // Now mapping the page we just touched should fail.
  void* rv = mmap(test_address, page_size(), PROT_READ,
                  MAP_FIXED_NOREPLACE | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_EQ(rv, MAP_FAILED);
  ASSERT_EQ(errno, EEXIST);

  // And we shouldn't be able to make a NOREPLACE mapping in the new guard region.
  test_mapping = mmap(test_address, page_size(), PROT_READ,
                      MAP_FIXED_NOREPLACE | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_EQ(test_mapping, MAP_FAILED);
  ASSERT_EQ(errno, EEXIST);
}

#if defined(__aarch64__)
TEST_F(MapGrowsdownTest, GrowWithTaggedAddress) {
  intptr_t test_offset = initial_grows_down_low_offset() - page_size();
  uintptr_t untagged_addr = reinterpret_cast<uintptr_t>(OffsetToAddress(test_offset));
  // Set a non-zero Top Byte Ignore (TBI) tag in bits [63:56].
  uintptr_t tagged_addr = untagged_addr | (uintptr_t{0xb4} << 56);

  volatile char* tagged_ptr = reinterpret_cast<volatile char*>(tagged_addr);
  *tagged_ptr = 't';
  EXPECT_EQ(*tagged_ptr, 't');
  EXPECT_EQ(ReadAtOffset(test_offset), 't');

  // Also test a tagged read fault on an unmapped page further down.
  EXPECT_EQ(*(tagged_ptr - page_size()), '\0');
}
#endif

TEST_F(MapGrowsdownTest, MapNoreplaceInGuardRegion) {
  // Make a MAP_GROWSDOWN mapping slightly below the top of the playground area.
  size_t initial_grows_down_size = 2 * page_size();
  intptr_t grow_low_offset = playground_size() - 16 * page_size();

  void* grow_initial_low_address =
      MapRelative(grow_low_offset, initial_grows_down_size, PROT_READ, MAP_GROWSDOWN);
  ASSERT_NE(grow_initial_low_address, MAP_FAILED)
      << "mmap failed: " << strerror(errno) << "(" << errno << ")";
  ASSERT_EQ(grow_initial_low_address, OffsetToAddress(grow_low_offset));

  // The page immediately below grow_low_address is the highest guard page. Try making a new mapping
  // in this region.
  intptr_t highest_guard_region_page_offset = grow_low_offset - page_size();
  std::byte* highest_guard_region_page_address = OffsetToAddress(highest_guard_region_page_offset);
  void* rv = mmap(highest_guard_region_page_address, page_size(), PROT_READ,
                  MAP_FIXED_NOREPLACE | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_EQ(rv, highest_guard_region_page_address);

  // Now that we've mapped something else into the guard region, touching the pages below the new
  // mapping will no longer trigger growth of our MAP_GROWSDOWN section.
  intptr_t test_offset = highest_guard_region_page_offset - page_size();
  ASSERT_TRUE(TestThatReadSegfaults(test_offset));

  // Unmap our mapping in the guard region.
  SAFE_SYSCALL(munmap(highest_guard_region_page_address, page_size()));

  // Now the region is growable again.
  ASSERT_EQ(ReadAtOffset(test_offset), '\0');

  // Since we've grown the region, we can no longer map into what used to be the top of the guard
  // region.
  rv = mmap(highest_guard_region_page_address, page_size(), PROT_READ,
            MAP_FIXED_NOREPLACE | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_EQ(rv, MAP_FAILED);
  ASSERT_EQ(errno, EEXIST);
}

TEST_F(MapGrowsdownTest, MapHintInGuardRegion) {
  // Make a MAP_GROWSDOWN mapping slightly below the top of the playground area.
  size_t initial_grows_down_size = 2 * page_size();
  intptr_t grow_low_offset = playground_size() - 16 * page_size();

  void* grow_initial_low_address =
      MapRelative(grow_low_offset, initial_grows_down_size, PROT_READ, MAP_GROWSDOWN);
  ASSERT_NE(grow_initial_low_address, MAP_FAILED)
      << "mmap failed: " << strerror(errno) << "(" << errno << ")";
  ASSERT_EQ(grow_initial_low_address, OffsetToAddress(grow_low_offset));

  // The page immediately below grow_low_address is the highest guard page. Try making a new mapping
  // in this region.
  intptr_t highest_guard_region_page_offset = grow_low_offset - page_size();
  std::byte* highest_guard_region_page_address = OffsetToAddress(highest_guard_region_page_offset);
  void* rv = mmap(highest_guard_region_page_address, page_size(), PROT_READ,
                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(rv, MAP_FAILED);
  ASSERT_NE(rv, highest_guard_region_page_address);

  // Unmap our new mapping, which could have been placed outside the playground.
  SAFE_SYSCALL(munmap(rv, page_size()));
}

TEST_F(MapGrowsdownTest, MprotectBeforeGrow) {
  // Reduce the protection on the low page of the growsdown region to read-only
  SAFE_SYSCALL(mprotect(OffsetToAddress(initial_grows_down_low_offset()), page_size(),
                        PROT_READ | PROT_GROWSDOWN));

  // The high page of the initial region should still be writable.
  WriteAtOffset(grows_down_high_offset() - page_size());

  // Grow the region by touching a page in the guard region.
  intptr_t test_offset = initial_grows_down_low_offset() - page_size();
  ASSERT_EQ(ReadAtOffset(test_offset), 0);

  // The new page should have only PROT_READ protections as the mprotect on the bottom of the
  // growsdown region extends to new pages.
  ASSERT_TRUE(TestThatWriteSegfaults(test_offset));
}

TEST_F(MapGrowsdownTest, MprotectAfterGrow) {
  // Grow the region down by 2 pages by accessing a page in the guard region.
  intptr_t test_offset = initial_grows_down_low_offset() - 2 * page_size();
  ASSERT_EQ(ReadAtOffset(initial_grows_down_low_offset() - 2 * page_size()), 0);

  // Set protection on low page of the initial growsdown region to PROT_NONE | PROT_GROWSDOWN.
  SAFE_SYSCALL(mprotect(OffsetToAddress(initial_grows_down_low_offset()), page_size(),
                        PROT_NONE | PROT_GROWSDOWN));

  // This also changes the protection of pages below the mprotect() region, so we can no longer read
  // at |test_offset|.
  ASSERT_TRUE(TestThatReadSegfaults(test_offset));
}

TEST_F(MapGrowsdownTest, MprotectMixGrowsdownAndRegular) {
  // Grow the region down by 3 pages by accessing a page in the guard region.
  intptr_t test_offset = initial_grows_down_low_offset() - 3 * page_size();
  ASSERT_EQ(ReadAtOffset(test_offset), 0);

  // Now there are 5 pages with protection PROT_READ | PROT_WRITE below grows_down_high_offset().
  // Reduce the protections on the second-lowest page to PROT_READ without the PROT_GROWSDOWN flag.
  // This applies only to the specified range of addresses - one page, in this case.
  SAFE_SYSCALL(mprotect(OffsetToAddress(initial_grows_down_low_offset() - 2 * page_size()),
                        page_size(), PROT_READ));
  // The lowest page of the mapping should still be PROT_READ | PROT_WRITE
  ASSERT_EQ(ReadAtOffset(test_offset), '\0');
  WriteAtOffset(test_offset);

  // Now set the second-highest page to PROT_READ with the MAP_GROWSDOWN flag.
  // Unlike mprotect() without the PROT_GROWSDOWN flag, this protection applies from the specified
  // range down to the next manually specified protection region.
  SAFE_SYSCALL(mprotect(OffsetToAddress(initial_grows_down_low_offset()), page_size(),
                        PROT_READ | PROT_GROWSDOWN));

  // This page and the page below it are now read-only.
  ASSERT_TRUE(TestThatWriteSegfaults(initial_grows_down_low_offset()));
  ASSERT_EQ(ReadAtOffset(initial_grows_down_low_offset()), '\0');

  ASSERT_TRUE(TestThatWriteSegfaults(initial_grows_down_low_offset() - page_size()));
  ASSERT_EQ(ReadAtOffset(initial_grows_down_low_offset() - page_size()), '\0');

  // The lowest page of the mapping should still be PROT_READ | PROT_WRITE.
  WriteAtOffset(test_offset);
}

TEST_F(MapGrowsdownTest, ProtectionAfterGrowWithoutProtGrowsdownFlag) {
  // Reduce protection on the lowest page of the growsdown region to PROT_READ without the
  // PROT_GROWSDOWN flag.
  SAFE_SYSCALL(mprotect(OffsetToAddress(initial_grows_down_low_offset()), page_size(), PROT_READ));

  // Grow the region down by one page with a read.
  intptr_t test_offset = initial_grows_down_low_offset() - page_size();
  ASSERT_EQ(ReadAtOffset(test_offset), '\0');

  // The new page has protections PROT_READ from the bottom of the growsdown region, even though
  // that protection was specified without the PROT_GROWSDOWN flag.
  ASSERT_TRUE(TestThatWriteSegfaults(test_offset));
}

TEST_F(MapGrowsdownTest, MprotectOnAdjacentGrowsdownMapping) {
  // Create a second MAP_GROWSDOWN mapping immediately below the initial mapping with PROT_READ |
  // PROT_WRITE.
  intptr_t second_mapping_offset = initial_grows_down_low_offset() - page_size();
  void* rv = MapRelative(second_mapping_offset, page_size(), PROT_READ | PROT_WRITE, MAP_GROWSDOWN);
  ASSERT_NE(rv, MAP_FAILED) << "mmap failed: " << strerror(errno) << "(" << errno << ")";
  ASSERT_EQ(rv, OffsetToAddress(second_mapping_offset));

  // Reduce protection on top mapping with MAP_GROWSDOWN flag.
  SAFE_SYSCALL(mprotect(OffsetToAddress(initial_grows_down_low_offset()), page_size(),
                        PROT_READ | PROT_GROWSDOWN));

  // Strangely enough, this applies through to the second mapping.
  ASSERT_TRUE(TestThatWriteSegfaults(second_mapping_offset));
}

TEST_F(MapGrowsdownTest, MprotectOnAdjacentNonGrowsdownMappingBelow) {
  // Create a second mapping immediately below the initial mapping with PROT_READ | PROT_WRITE.
  intptr_t second_mapping_offset = initial_grows_down_low_offset() - page_size();
  void* rv = MapRelative(second_mapping_offset, page_size(), PROT_READ | PROT_WRITE, 0);
  ASSERT_NE(rv, MAP_FAILED) << "mmap failed: " << strerror(errno) << "(" << errno << ")";
  ASSERT_EQ(rv, OffsetToAddress(second_mapping_offset));

  // Reduce protection on top mapping with PROT_GROWSDOWN flag.
  SAFE_SYSCALL(mprotect(OffsetToAddress(initial_grows_down_low_offset()), page_size(),
                        PROT_READ | PROT_GROWSDOWN));

  // The protection change does not propagate to the adjacent non-MAP_GROWSDOWN mapping so it's
  // still PROT_READ | PROT_WRITE.
  WriteAtOffset(second_mapping_offset);
}

TEST_F(MapGrowsdownTest, SyscallReadsBelowGrowsdown) {
  // This address is not in any mapping but it is just below a MAP_GROWSDOWN mapping.
  std::byte* address_below_growsdown =
      OffsetToAddress(initial_grows_down_low_offset() - page_size());
  int fds[2];
  SAFE_SYSCALL(pipe(fds));
  // This syscall should grow the region to include the address read from and insert a '\0' into the
  // pipe.
  ASSERT_THAT(write(fds[1], address_below_growsdown, 1), SyscallSucceeds());
  char buf;
  SAFE_SYSCALL(read(fds[0], &buf, 1));
  EXPECT_EQ(buf, '\0');
}

TEST_F(MapGrowsdownTest, SyscallWritesBelowGrowsdown) {
  // This address is not in any mapping but it is just below a MAP_GROWSDOWN mapping.
  std::byte* address_below_growsdown =
      OffsetToAddress(initial_grows_down_low_offset() - page_size());
  int fds[2];
  SAFE_SYSCALL(pipe(fds));
  char buf = 'a';
  ASSERT_THAT(write(fds[1], &buf, 1), SyscallSucceeds());
  // This syscall should grow the region to include the address written to and read an 'a' from the
  // pipe.
  SAFE_SYSCALL(read(fds[0], address_below_growsdown, 1));
  EXPECT_EQ(std::to_integer<char>(*address_below_growsdown), 'a');
}

TEST_F(MapGrowsdownTest, PartialReadBelowGrowsdown) {
  // Layout:
  // Page A: [initial_grows_down_low_offset() - 2 * page_size(), ...) -> MAP_GROWSDOWN mapping
  // Page B: [initial_grows_down_low_offset() - 1 * page_size(), ...) -> Unmapped (empty)
  // Page C: [initial_grows_down_low_offset(), ...)                   -> MAP_GROWSDOWN mapping
  std::byte* page_a = OffsetToAddress(initial_grows_down_low_offset() - 2 * page_size());
  std::byte* page_b = OffsetToAddress(initial_grows_down_low_offset() - page_size());
  std::byte* last_growsdown_page = OffsetToAddress(grows_down_high_offset() - page_size());

  // Read /proc/self/mem from a forked child so Starnix uses syscall_read_memory_partial.
  fbl::unique_fd mem_fd(open("/proc/self/mem", O_RDONLY));
  ASSERT_TRUE(mem_fd.is_valid()) << strerror(errno);

  auto check_pread_in_child = [&](std::byte* addr, size_t len, std::string_view expected) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      std::string buf(len, '\0');
      const off64_t offset = static_cast<off64_t>(reinterpret_cast<uintptr_t>(addr));
      ASSERT_EQ(pread64(mem_fd.get(), buf.data(), len, offset),
                static_cast<ssize_t>(expected.size()));
      buf.resize(expected.size());
      EXPECT_EQ(buf, expected);
    });
    EXPECT_TRUE(helper.WaitForChildren());
  };

  const std::string a_page(page_size(), 'a');
  const std::string zero_page(page_size(), '\0');
  const std::string c_page(page_size(), 'c');

  // Reading 2 pages starting at the last mapped page (followed by an unmapped page) reads 1 page.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  memset(last_growsdown_page, 'z', page_size());
  check_pread_in_child(last_growsdown_page, 2 * page_size(), std::string(page_size(), 'z'));

  // Reading [A, B, C] extends C into B mid-read and reads all 3 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  check_pread_in_child(page_a, 3 * page_size(), a_page + zero_page + c_page);

  // Reading [B, C] extends C into B and reads 2 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  check_pread_in_child(page_b, 2 * page_size(), zero_page + c_page);

  // Reading [A, B] extends C into B and reads 2 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  check_pread_in_child(page_a, 2 * page_size(), a_page + zero_page);
}

TEST_F(MapGrowsdownTest, PartialWriteBelowGrowsdown) {
  std::byte* page_a = OffsetToAddress(initial_grows_down_low_offset() - 2 * page_size());
  std::byte* page_b = OffsetToAddress(initial_grows_down_low_offset() - page_size());
  std::byte* last_growsdown_page = OffsetToAddress(grows_down_high_offset() - page_size());

  // Write /proc/self/mem from a forked child so Starnix uses syscall_write_memory_partial.
  fbl::unique_fd mem_fd(open("/proc/self/mem", O_RDWR));
  ASSERT_TRUE(mem_fd.is_valid()) << strerror(errno);

  auto check_pwrite_in_child = [&](std::byte* addr, std::string_view data, ssize_t expected_res) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      const off64_t offset = static_cast<off64_t>(reinterpret_cast<uintptr_t>(addr));
      EXPECT_EQ(pwrite64(mem_fd.get(), data.data(), data.size(), offset), expected_res);
    });
    EXPECT_TRUE(helper.WaitForChildren());
  };

  // Writing 2 pages starting at the last mapped page (followed by an unmapped page) writes 1 page.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  std::string two_pages(2 * page_size(), 'w');
  check_pwrite_in_child(last_growsdown_page, two_pages, page_size());
  EXPECT_EQ(memcmp(last_growsdown_page, two_pages.data(), page_size()), 0);

  // Writing [A, B, C] extends C into B mid-write and writes all 3 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  std::string three_pages(3 * page_size(), 'x');
  check_pwrite_in_child(page_a, three_pages, 3 * page_size());
  EXPECT_EQ(memcmp(page_a, three_pages.data(), 3 * page_size()), 0);

  // Writing [B, C] extends C into B and writes 2 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  check_pwrite_in_child(page_b, two_pages, 2 * page_size());
  EXPECT_EQ(memcmp(page_b, two_pages.data(), 2 * page_size()), 0);

  // Writing [A, B] extends C into B and writes 2 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  check_pwrite_in_child(page_a, two_pages, 2 * page_size());
  EXPECT_EQ(memcmp(page_a, two_pages.data(), 2 * page_size()), 0);
}

TEST_F(MapGrowsdownTest, PartialZeroBelowGrowsdown) {
  std::byte* page_a = OffsetToAddress(initial_grows_down_low_offset() - 2 * page_size());
  std::byte* page_b = OffsetToAddress(initial_grows_down_low_offset() - page_size());
  std::byte* last_growsdown_page = OffsetToAddress(grows_down_high_offset() - page_size());

  fbl::unique_fd zero_fd(open("/dev/zero", O_RDONLY));
  ASSERT_TRUE(zero_fd.is_valid()) << strerror(errno);

  const std::string zero_page(page_size(), '\0');

  // Reading 2 pages from /dev/zero into the last mapped page (followed by an unmapped page).
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  memset(last_growsdown_page, 'z', page_size());
  EXPECT_EQ(read(zero_fd.get(), last_growsdown_page, 2 * page_size()),
            static_cast<ssize_t>(page_size()));
  EXPECT_EQ(memcmp(last_growsdown_page, zero_page.data(), page_size()), 0);

  // Reading < 1 page across the boundary between mapped and unmapped page.
  memset(last_growsdown_page, 'z', page_size());
  EXPECT_EQ(read(zero_fd.get(), last_growsdown_page + page_size() - 16, 32), 16);
  EXPECT_EQ(memcmp(last_growsdown_page + page_size() - 16, zero_page.data(), 16), 0);

  // Reading [A, B, C] from /dev/zero extends C into B and zeroes all 3 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  EXPECT_EQ(read(zero_fd.get(), page_a, 3 * page_size()), static_cast<ssize_t>(3 * page_size()));
  EXPECT_EQ(memcmp(page_a, zero_page.data(), page_size()), 0);
  EXPECT_EQ(memcmp(page_b, zero_page.data(), page_size()), 0);
  EXPECT_EQ(memcmp(page_b + page_size(), zero_page.data(), page_size()), 0);

  // Reading [B, C] from /dev/zero extends C into B and zeroes 2 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  EXPECT_EQ(read(zero_fd.get(), page_b, 2 * page_size()), static_cast<ssize_t>(2 * page_size()));
  EXPECT_EQ(memcmp(page_b, zero_page.data(), page_size()), 0);
  EXPECT_EQ(memcmp(page_b + page_size(), zero_page.data(), page_size()), 0);

  // Reading [A, B] from /dev/zero extends C into B and zeroes 2 pages.
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  EXPECT_EQ(read(zero_fd.get(), page_a, 2 * page_size()), static_cast<ssize_t>(2 * page_size()));
  EXPECT_EQ(memcmp(page_a, zero_page.data(), page_size()), 0);
  EXPECT_EQ(memcmp(page_b, zero_page.data(), page_size()), 0);

  // waitid with WNOHANG zeroes the initial fields of siginfo_t: fails with EFAULT if straddling
  // into an unmapped page, and succeeds by extending C into B if straddling [A, B].
  ASSERT_NO_FATAL_FAILURE(ResetPartialTransferMappings());
  test_helper::ForkHelper helper;
  pid_t child = helper.RunInForkedProcess([] { pause(); });
  helper.ExpectSignal(SIGKILL);
  auto* partial_unmapped_siginfo =
      reinterpret_cast<siginfo_t*>(last_growsdown_page + page_size() - 8);
  EXPECT_THAT(
      syscall(SYS_waitid, P_PID, child, partial_unmapped_siginfo, WEXITED | WNOHANG, nullptr),
      SyscallFailsWithErrno(EFAULT));

  auto* growsdown_siginfo = reinterpret_cast<siginfo_t*>(page_a + page_size() - 8);
  EXPECT_THAT(syscall(SYS_waitid, P_PID, child, growsdown_siginfo, WEXITED | WNOHANG, nullptr),
              SyscallSucceeds());
  EXPECT_EQ(growsdown_siginfo->si_signo, 0);
  EXPECT_EQ(growsdown_siginfo->si_code, 0);
  EXPECT_EQ(growsdown_siginfo->si_pid, 0);

  kill(child, SIGKILL);
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(MmapTest, MapGrowsdownPrivateAnonymousSucceeds) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                            MAP_PRIVATE | MAP_ANONYMOUS | MAP_GROWSDOWN, -1, 0),
              SyscallResultIsOk());
}

TEST(MmapTest, MapGrowsdownSharedAnonymousFails) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  ASSERT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                            MAP_SHARED | MAP_ANONYMOUS, -1, 0),
              SyscallResultIsOk());
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                            MAP_SHARED | MAP_ANONYMOUS | MAP_GROWSDOWN, -1, 0),
              SyscallResultIsErrno(EINVAL));
}

TEST(MmapTest, MapGrowsdownSharedValidateAnonymousFails) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                            MAP_SHARED_VALIDATE | MAP_ANONYMOUS, -1, 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                    MAP_SHARED_VALIDATE | MAP_ANONYMOUS | MAP_GROWSDOWN, -1, 0),
      SyscallResultIsErrno(EINVAL));
}

// Files of different types that support `mmap()`, each one page long.
class MappableFiles {
 public:
  // Creates the files. Call with `ASSERT_NO_FATAL_FAILURE`.
  void Create() {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

    memfd_.reset(test_helper::MemFdCreate("mappable_files", 0));
    ASSERT_TRUE(memfd_.is_valid()) << strerror(errno);
    ASSERT_THAT(ftruncate(memfd_.get(), static_cast<off_t>(page_size)), SyscallSucceeds());

    ASSERT_TRUE(temp_file_.is_valid());
    ASSERT_THAT(ftruncate(temp_file_.fd(), static_cast<off_t>(page_size)), SyscallSucceeds());

    dev_zero_.reset(open("/dev/zero", O_RDWR));
    ASSERT_TRUE(dev_zero_.is_valid()) << strerror(errno);
  }

  // Returns the files' descriptors, labeled for `SCOPED_TRACE`.
  std::vector<std::pair<const char*, int>> fds() const {
    return {
        {"memfd", memfd_.get()}, {"temp file", temp_file_.fd()}, {"/dev/zero", dev_zero_.get()}};
  }

  const test_helper::ScopedTempFD& temp_file() const { return temp_file_; }

 private:
  fbl::unique_fd memfd_;
  test_helper::ScopedTempFD temp_file_;
  fbl::unique_fd dev_zero_;
};

// Checks that `type` mappings of `MappableFiles` succeed, but fail with `MAP_GROWSDOWN`.
void ExpectFileBackedMapGrowsdownFails(int type) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  MappableFiles files;
  ASSERT_NO_FATAL_FAILURE(files.Create());

  for (const auto& [label, fd] : files.fds()) {
    SCOPED_TRACE(label);
    EXPECT_THAT(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, type, fd, 0),
        SyscallResultIsOk());
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                              type | MAP_GROWSDOWN, fd, 0),
                SyscallResultIsErrno(EINVAL));
  }
}

TEST(MmapTest, MapGrowsdownSharedFileBackedFails) {
  ASSERT_NO_FATAL_FAILURE(ExpectFileBackedMapGrowsdownFails(MAP_SHARED));
}

TEST(MmapTest, MapGrowsdownSharedValidateFileBackedFails) {
  ASSERT_NO_FATAL_FAILURE(ExpectFileBackedMapGrowsdownFails(MAP_SHARED_VALIDATE));
}

TEST(MmapTest, MapGrowsdownPrivateFileBackedFails) {
  ASSERT_NO_FATAL_FAILURE(ExpectFileBackedMapGrowsdownFails(MAP_PRIVATE));
}

TEST(MmapTest, MapGrowsdownReadOnlyFileChecksAccessFirst) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  MappableFiles files;
  ASSERT_NO_FATAL_FAILURE(files.Create());

  fbl::unique_fd ro_fd(open(files.temp_file().name().c_str(), O_RDONLY));
  ASSERT_TRUE(ro_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                            MAP_SHARED | MAP_GROWSDOWN, ro_fd.get(), 0),
              SyscallResultIsErrno(EACCES));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ,
                                            MAP_SHARED | MAP_GROWSDOWN, ro_fd.get(), 0),
              SyscallResultIsErrno(EINVAL));
}

TEST(MmapTest, SharedValidateUnsupportedFlagErrorPrecedence) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  MappableFiles files;
  ASSERT_NO_FATAL_FAILURE(files.Create());
  const int memfd = files.fds()[0].second;
  constexpr int kUnsupportedFlags = MAP_SHARED_VALIDATE | MAP_SYNC;

  // An unsupported flag is only reported once the other arguments are valid.
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, kUnsupportedFlags, -1, 0),
      SyscallResultIsErrno(EBADF));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ,
                                            kUnsupportedFlags | MAP_ANONYMOUS, -1, 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ,
                                            (kUnsupportedFlags & ~MAP_TYPE) | 0x07, memfd, 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, 0, PROT_READ, kUnsupportedFlags, memfd, 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, kUnsupportedFlags, memfd, 1),
      SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, kUnsupportedFlags, memfd, 0),
      SyscallResultIsErrno(EOPNOTSUPP));
}

TEST(Mprotect, ProtGrowsdownOnNonGrowsdownMapping) {
  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* rv = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(rv, MAP_FAILED) << "mmap failed: " << strerror(errno) << "(" << errno << ")";
  EXPECT_EQ(mprotect(rv, page_size, PROT_READ | PROT_GROWSDOWN), -1);
  EXPECT_EQ(errno, EINVAL);
}

TEST(Mprotect, UnalignedMprotectEnd) {
  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* rv = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(rv, MAP_FAILED) << "mmap failed: " << strerror(errno) << "(" << errno << ")";
  EXPECT_EQ(mprotect(rv, 5, PROT_READ), 0);
}

TEST_F(MMapProcTest, MProtectIsThreadSafe) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    const size_t page_size = sysconf(_SC_PAGE_SIZE);
    void* mmap1 = mmap(nullptr, page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(mmap1, MAP_FAILED);
    uintptr_t addr = reinterpret_cast<uintptr_t>(mmap1);
    ASSERT_TRUE(test_helper::TryRead(addr));
    ASSERT_FALSE(test_helper::TryWrite(addr));

    std::atomic<bool> start = false;
    std::atomic<int> count = 2;

    std::thread protect_rw([addr, &start, &count, page_size]() {
      count -= 1;
      while (!start) {
      }
      ASSERT_EQ(0, mprotect(reinterpret_cast<void*>(addr), page_size, PROT_READ | PROT_WRITE));
    });

    std::thread protect_none([addr, &start, &count, page_size]() {
      count -= 1;
      while (!start) {
      }
      ASSERT_EQ(0, mprotect(reinterpret_cast<void*>(addr), page_size, PROT_NONE));
    });

    while (count != 0) {
    }
    start = true;
    protect_none.join();
    protect_rw.join();

    std::string maps;

    ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto mapping = test_helper::find_memory_mapping(addr, maps);
    ASSERT_NE(mapping, std::nullopt);

    std::string perms = mapping->perms;
    ASSERT_FALSE(perms.empty());

    if (cpp20::starts_with(std::string_view(perms), "---p")) {
      // protect_none was the last one. We should not be able to read nor
      // write in this mapping.
      EXPECT_FALSE(test_helper::TryRead(addr));
      EXPECT_FALSE(test_helper::TryWrite(addr));
    } else if (cpp20::starts_with(std::string_view(perms), "rw-p")) {
      // protect_rw was the last one. We should be able to read and write
      // in this mapping.
      EXPECT_TRUE(test_helper::TryRead(addr));
      EXPECT_TRUE(test_helper::TryWrite(addr));
      volatile uint8_t* ptr = reinterpret_cast<volatile uint8_t*>(addr);
      *ptr = 5;
      EXPECT_EQ(*ptr, 5);
    } else {
      ASSERT_FALSE(true) << "invalid perms for mapping: " << perms;
    }
  });
}

TEST(Mprotect, GrowTempFilePermissions) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/grow_temp_file_permissions";
  {
    uint8_t buf[] = {'a'};
    fbl::unique_fd fd = fbl::unique_fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0777));
    ASSERT_TRUE(fd);
    ASSERT_EQ(write(fd.get(), &buf[0], sizeof(buf)), 1) << errno << ": " << strerror(errno);
  }
  ASSERT_EQ(0, chmod(path.c_str(), S_IRUSR | S_IRGRP | S_IROTH));

  std::string before;
  ASSERT_TRUE(files::ReadFileToString(path, &before));

  {
    uint8_t buf[] = {'b'};
    fbl::unique_fd fd = fbl::unique_fd(open(path.c_str(), O_RDONLY));
    ASSERT_EQ(-1, write(fd.get(), buf, sizeof(buf)));

    void* ptr = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, fd.get(), 0);
    EXPECT_NE(ptr, MAP_FAILED);

    EXPECT_NE(mprotect(ptr, page_size, PROT_READ | PROT_WRITE), 0);
    EXPECT_TRUE(test_helper::TestThatAccessSegfaults(ptr, test_helper::AccessType::Write));
  }
  std::string after;
  ASSERT_TRUE(files::ReadFileToString(path, &after));
  EXPECT_EQ(before, after);
  ASSERT_EQ(0, unlink(path.c_str()));
}

TEST(Mprotect, SharedReadMappingUpgradeOnRdwrFile) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/shared_read_mapping_upgrade_on_rdwr_file";

  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0600));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  auto cleanup_file = fit::defer([&] {
    fd.reset();
    EXPECT_EQ(unlink(path.c_str()), 0) << strerror(errno);
  });

  char init = 'a';
  ASSERT_EQ(write(fd.get(), &init, sizeof(init)), 1) << strerror(errno);
  ASSERT_EQ(ftruncate(fd.get(), static_cast<off_t>(page_size)), 0) << strerror(errno);

  void* shared_ptr = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, fd.get(), 0);
  ASSERT_NE(shared_ptr, MAP_FAILED) << strerror(errno);
  auto unmap_shared =
      fit::defer([&] { EXPECT_EQ(munmap(shared_ptr, page_size), 0) << strerror(errno); });

  auto* shared_bytes = static_cast<volatile char*>(shared_ptr);
  EXPECT_EQ(*shared_bytes, 'a');
  ASSERT_EQ(mprotect(shared_ptr, page_size, PROT_READ | PROT_WRITE), 0) << strerror(errno);
  *shared_bytes = 'b';

  char file_byte = 0;
  ASSERT_EQ(pread(fd.get(), &file_byte, sizeof(file_byte), 0), 1) << strerror(errno);
  EXPECT_EQ(file_byte, 'b');

  void* private_ptr = mmap(nullptr, page_size, PROT_READ, MAP_PRIVATE, fd.get(), 0);
  ASSERT_NE(private_ptr, MAP_FAILED) << strerror(errno);
  auto unmap_private =
      fit::defer([&] { EXPECT_EQ(munmap(private_ptr, page_size), 0) << strerror(errno); });

  auto* private_bytes = static_cast<volatile char*>(private_ptr);
  EXPECT_EQ(*private_bytes, 'b');
  ASSERT_EQ(mprotect(private_ptr, page_size, PROT_READ | PROT_WRITE), 0) << strerror(errno);
  *private_bytes = 'c';
  EXPECT_EQ(*private_bytes, 'c');

  ASSERT_EQ(pread(fd.get(), &file_byte, sizeof(file_byte), 0), 1) << strerror(errno);
  EXPECT_EQ(file_byte, 'b');
}

TEST_F(MMapProcTest, MprotectFailureIsConsistent) {
  // Test that even if mprotect fails, we either see the new mapping or the old
  // one, and the accesses are consistent with what is reported by the kernel.
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  char* tmp = getenv("TEST_TMPDIR");
  std::string dir = tmp == nullptr ? "/tmp" : std::string(tmp);
  std::string path = dir + "/test_mprotect_consistent_failure";
  {
    uint8_t buf[] = {1};
    fbl::unique_fd fd = fbl::unique_fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0777));
    ASSERT_TRUE(fd);
    ASSERT_EQ(write(fd.get(), &buf[0], sizeof(buf)), 1);
  }
  fbl::unique_fd fd = fbl::unique_fd(open(path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd);

  void* ptr = mmap(0, page_size * 3, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(ptr, MAP_FAILED);
  uintptr_t ptr_addr = reinterpret_cast<uintptr_t>(ptr);

  ASSERT_NE(mmap(reinterpret_cast<void*>(ptr_addr + page_size), page_size, PROT_READ,
                 MAP_SHARED | MAP_FIXED, fd.get(), 0),
            MAP_FAILED);

  ASSERT_NE(mprotect(reinterpret_cast<void*>(ptr_addr), page_size * 3,
                     PROT_READ | PROT_WRITE | PROT_EXEC),
            0);

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));

  auto second_page = test_helper::find_memory_mapping(ptr_addr + page_size, maps);
  ASSERT_NE(second_page, std::nullopt);
  EXPECT_EQ(second_page->perms, "r--s");
  EXPECT_TRUE(test_helper::TryRead(ptr_addr + page_size));
  EXPECT_FALSE(test_helper::TryWrite(ptr_addr + page_size));

  auto test_consistency = [](const auto& mapping, uintptr_t addr) {
    auto new_perms = "rwxp";
    auto old_perms = "---p";
    if (mapping->perms == new_perms) {
      EXPECT_TRUE(test_helper::TryRead(addr));
      EXPECT_TRUE(test_helper::TryWrite(addr));

      volatile uint8_t* ptr = reinterpret_cast<volatile uint8_t*>(addr);
      *ptr = 5;
      EXPECT_EQ(*ptr, 5);
    } else if (mapping->perms == old_perms) {
      EXPECT_FALSE(test_helper::TryRead(addr));
      EXPECT_FALSE(test_helper::TryWrite(addr));
    } else {
      ASSERT_FALSE(true) << "invalid perms for mapping: " << mapping->perms;
    }
  };

  auto first_page = test_helper::find_memory_mapping(ptr_addr, maps);
  ASSERT_NE(first_page, std::nullopt);
  test_consistency(first_page, ptr_addr);

  auto third_page = test_helper::find_memory_mapping(ptr_addr + page_size * 2, maps);
  ASSERT_NE(third_page, std::nullopt);
  test_consistency(third_page, ptr_addr + page_size * 2);

  munmap(ptr, page_size * 3);
  unlink(path.c_str());
}

TEST_F(MMapProcTest, MProtectAppliedPartially) {
  // Calls mprotect on a region that contains 3 adjacent mappings:
  // The first and third mapping can be mprotected with RW, but the second can't
  // because it's a mapping of a read-only file.
  // Tests that mprotect fails, but still changes the permissions of the
  // first mapping.

  // Create a file
  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/test_mprotect_applied_partially";
  fbl::unique_fd fd = fbl::unique_fd(open(path.c_str(), O_RDONLY | O_CREAT | O_TRUNC, 0777));
  ASSERT_TRUE(fd);

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  // Find unused address space to hold the 3 adjacent mappings
  char* base_address = nullptr;
  {
    auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size * 3, PROT_NONE,
                                                 MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    EXPECT_TRUE(*mapping);
    base_address = static_cast<char*>(mapping->mapping());
  }

  // Create the 3 adjacent mappings
  auto first_mapping = test_helper::ScopedMMap::MMap(
      base_address, page_size, PROT_NONE, MAP_ANONYMOUS | MAP_PRIVATE | MAP_FIXED, -1, 0);
  auto second_mapping = test_helper::ScopedMMap::MMap(
      base_address + page_size, page_size, PROT_READ, MAP_SHARED | MAP_FIXED, fd.get(), 0);
  auto third_mapping =
      test_helper::ScopedMMap::MMap(base_address + 2 * page_size, page_size, PROT_NONE,
                                    MAP_ANONYMOUS | MAP_PRIVATE | MAP_FIXED, -1, 0);
  ASSERT_TRUE(*first_mapping);
  ASSERT_TRUE(*second_mapping);
  ASSERT_TRUE(*third_mapping);

  // Helper that checks if the permissions of `mapping` match `expected_perms`.
  auto perms_of_mapping_match = [this](test_helper::ScopedMMap& mapping,
                                       std::string expected_perms) -> testing::AssertionResult {
    std::string maps;
    if (!files::ReadFileToString(proc_path() + "/self/maps", &maps)) {
      return testing::AssertionFailure() << "reading /proc/self/maps failed";
    }
    auto first_mapping_report =
        test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(mapping.mapping()), maps);
    if (!first_mapping_report.has_value()) {
      return testing::AssertionFailure() << "mapping not found in /proc/self/maps";
    }
    if (first_mapping_report->perms != expected_perms) {
      return testing::AssertionFailure()
             << "expected perms " << expected_perms << ", got " << first_mapping_report->perms;
    }
    return testing::AssertionSuccess();
  };

  // Check the permissions before and after `mprotect`.
  EXPECT_TRUE(perms_of_mapping_match(*first_mapping, "---p"));
  EXPECT_TRUE(perms_of_mapping_match(*third_mapping, "---p"));
  errno = 0;
  EXPECT_EQ(mprotect(first_mapping->mapping(), page_size * 3, PROT_READ | PROT_WRITE), -1);
  EXPECT_EQ(errno, EACCES);
  EXPECT_TRUE(perms_of_mapping_match(*first_mapping, "rw-p"));
  EXPECT_TRUE(perms_of_mapping_match(*third_mapping, "---p"));
}

TEST_F(MMapProcTest, PrivateFileMappingCanBeWritableAndExecutable) {
  // A `MAP_PRIVATE` mapping of a regular file can be simultaneously writable and executable, even
  // if the file descriptor is read-only. Writes through the mapping are visible in the mapping but
  // are not carried through to the underlying file.
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_rwx_file";
  {
    fbl::unique_fd fd(open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0755));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    std::vector<uint8_t> contents(page_size, 0xAA);
    ASSERT_EQ(write(fd.get(), contents.data(), contents.size()), static_cast<ssize_t>(page_size));
  }
  fbl::unique_fd fd(open(path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  auto mapping = test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE, fd.get(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
  auto mapping_report = test_helper::find_memory_mapping(addr, maps);
  ASSERT_NE(mapping_report, std::nullopt);
  EXPECT_EQ(mapping_report->perms, "rwxp");

  volatile uint8_t* bytes = reinterpret_cast<volatile uint8_t*>(addr);
  EXPECT_EQ(bytes[0], 0xAA);
  bytes[0] = 0xBB;
  EXPECT_EQ(bytes[0], 0xBB);

  uint8_t file_byte = 0;
  ASSERT_EQ(pread(fd.get(), &file_byte, 1, 0), 1);
  EXPECT_EQ(file_byte, 0xAA);
}

TEST_F(MMapProcTest, PrivateFileMappingMprotectMergesMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_merge_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 3));

  auto expect_single_mapping = [&](uintptr_t addr, size_t length, const char* expected_perms) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto report = test_helper::find_memory_mapping(addr, maps);
    EXPECT_NE(report, std::nullopt);
    if (report.has_value()) {
      EXPECT_EQ(report->start, addr);
      EXPECT_EQ(report->end, addr + length);
      EXPECT_EQ(report->perms, expected_perms);
    }
  };

  auto set_prot = [&](uintptr_t addr, size_t page, int prot) {
    SAFE_SYSCALL(mprotect(reinterpret_cast<void*>(addr + page * page_size), page_size, prot));
  };

  {
    auto mapping =
        test_helper::ScopedMMap::MMap(nullptr, page_size * 2, PROT_READ, MAP_PRIVATE, fd.get(), 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());
    expect_single_mapping(addr, page_size * 2, "r--p");

    // mprotect(PROT_WRITE) on two consecutive pages should merge into one mapping in
    // /proc/self/maps.
    set_prot(addr, 0, PROT_READ | PROT_WRITE);
    set_prot(addr, 1, PROT_READ | PROT_WRITE);
    expect_single_mapping(addr, page_size * 2, "rw-p");
  }

  {
    // Splitting a read-only private file mapping first (with PROT_NONE) and then promoting
    // consecutive pages to PROT_WRITE should also merge them into one mapping.
    auto mapping =
        test_helper::ScopedMMap::MMap(nullptr, page_size * 2, PROT_READ, MAP_PRIVATE, fd.get(), 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

    set_prot(addr, 0, PROT_NONE);
    set_prot(addr, 0, PROT_READ | PROT_WRITE);
    set_prot(addr, 1, PROT_READ | PROT_WRITE);
    expect_single_mapping(addr, page_size * 2, "rw-p");
  }

  {
    // Split a 3-page mapping into 3 pieces, then promote the last piece first so that the pieces
    // preceding it must be promoted along with it.
    auto mapping =
        test_helper::ScopedMMap::MMap(nullptr, page_size * 3, PROT_READ, MAP_PRIVATE, fd.get(), 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

    set_prot(addr, 1, PROT_NONE);
    set_prot(addr, 2, PROT_READ | PROT_WRITE);
    set_prot(addr, 1, PROT_READ | PROT_WRITE);
    set_prot(addr, 0, PROT_READ | PROT_WRITE);
    expect_single_mapping(addr, page_size * 3, "rw-p");

    volatile uint8_t* bytes = reinterpret_cast<volatile uint8_t*>(addr);
    bytes[0] = 0xBB;
    EXPECT_EQ(bytes[0], 0xBB);

    uint8_t file_byte = 0xFF;
    ASSERT_EQ(pread(fd.get(), &file_byte, 1, 0), 1);
    EXPECT_EQ(file_byte, 0);
  }

  {
    // Split a 3-page mapping into 3 pieces before forking. In the child, promote the middle piece
    // first and then promote the pieces on either side: they should merge into a single mapping.
    // Note that on Linux, `mprotect(PROT_WRITE)` permanently sets `VM_ACCOUNT` on a private VMA,
    // so the pieces only merge once all of them have been made writable.
    auto mapping =
        test_helper::ScopedMMap::MMap(nullptr, page_size * 3, PROT_READ, MAP_PRIVATE, fd.get(), 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

    set_prot(addr, 1, PROT_NONE);

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      set_prot(addr, 1, PROT_READ | PROT_WRITE);
      set_prot(addr, 0, PROT_READ | PROT_WRITE);
      set_prot(addr, 2, PROT_READ | PROT_WRITE);
      expect_single_mapping(addr, page_size * 3, "rw-p");
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }
}

// Split a 3-page writable private file mapping by making the outer pages read-only, modify the
// middle page via `pread` from `/proc/self/exe` (which writes directly into the user VMAR via
// `zx::Stream::readv_at`), and verify that restoring `PROT_WRITE` on the outer pages merges all
// three pieces back into a single mapping.
TEST_F(MMapProcTest, PrivateFileMappingMprotectMergesMappingsWithPread) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_merge_pread_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 3));

  auto set_prot = [&](uintptr_t addr, size_t page, int prot) {
    SAFE_SYSCALL(mprotect(reinterpret_cast<void*>(addr + page * page_size), page_size, prot));
  };

  auto mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size * 3, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

  set_prot(addr, /* page = */ 0, PROT_READ);
  set_prot(addr, /* page = */ 2, PROT_READ);

  fbl::unique_fd exe_fd(open("/proc/self/exe", O_RDONLY));
  ASSERT_TRUE(exe_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(pread(exe_fd.get(), reinterpret_cast<void*>(addr + page_size), /* count = */ 4,
                    /* offset = */ 0),
              SyscallSucceedsWithValue(4));

  set_prot(addr, /* page = */ 0, PROT_READ | PROT_WRITE);
  set_prot(addr, /* page = */ 2, PROT_READ | PROT_WRITE);

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
  auto report = test_helper::find_memory_mapping(addr, maps);
  ASSERT_NE(report, std::nullopt);
  EXPECT_EQ(report->start, addr);
  EXPECT_EQ(report->end, addr + page_size * 3);
  EXPECT_EQ(report->perms, "rw-p");

  uint8_t file_byte = 0xFF;
  ASSERT_THAT(
      pread(fd.get(), &file_byte, /* count = */ 1, /* offset = */ static_cast<off_t>(page_size)),
      SyscallSucceedsWithValue(1));
  EXPECT_EQ(file_byte, 0);
}

// Verify that once a writable private file mapping is modified, its copy-on-write state is
// preserved in both parent and child across `fork()`, allowing split pieces to coalesce in
// `/proc/self/maps` when their protections match again.
TEST_F(MMapProcTest, PrivateFileMappingCowModifiedPreservedAcrossFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_cow_fork_preserved_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 3));

  auto expect_single_mapping = [&](uintptr_t addr, size_t length, const char* expected_perms) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto report = test_helper::find_memory_mapping(addr, maps);
    EXPECT_NE(report, std::nullopt);
    if (report.has_value()) {
      EXPECT_EQ(report->start, addr);
      EXPECT_EQ(report->end, addr + length);
      EXPECT_EQ(report->perms, expected_perms);
    }
  };

  auto expect_split_mappings = [&](uintptr_t addr) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    for (size_t i = 0; i < 3; ++i) {
      auto report = test_helper::find_memory_mapping(addr + i * page_size, maps);
      EXPECT_NE(report, std::nullopt);
      if (report.has_value()) {
        EXPECT_EQ(report->start, addr + i * page_size);
        EXPECT_EQ(report->end, addr + (i + 1) * page_size);
        EXPECT_EQ(report->perms, "rw-p");
      }
    }
  };

  auto mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size * 3, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

  // Modify the first page before splitting the 3-page mapping into two pieces separated by a
  // read-only middle page, then fork.
  reinterpret_cast<volatile uint8_t*>(addr)[0] = 0xAB;
  SAFE_SYSCALL(mprotect(reinterpret_cast<void*>(addr + page_size), page_size, PROT_READ));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr)[0], 0xAB);
    // Write to the first page while the middle page is read-only so the write only touches the
    // first piece, then restore write permissions on the middle page. On Starnix all 3 pages
    // coalesce back into a single mapping, whereas on Linux private mappings that were modified and
    // split before `fork()` remain separate in the child process.
    reinterpret_cast<volatile uint8_t*>(addr)[0] = 0xCD;
    SAFE_SYSCALL(
        mprotect(reinterpret_cast<void*>(addr + page_size), page_size, PROT_READ | PROT_WRITE));
    if (test_helper::IsStarnix()) {
      expect_single_mapping(addr, page_size * 3, "rw-p");
    } else {
      expect_split_mappings(addr);
    }
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr)[0], 0xCD);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  SAFE_SYSCALL(
      mprotect(reinterpret_cast<void*>(addr + page_size), page_size, PROT_READ | PROT_WRITE));
  expect_single_mapping(addr, page_size * 3, "rw-p");
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr)[0], 0xAB);
}

// Verify that copy-on-write modifications made in a child process after `fork()` are independent
// from the parent process.
TEST_F(MMapProcTest, PrivateFileMappingCowModifiedIndependentAcrossFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_cow_fork_independent_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 2));

  auto expect_single_mapping = [&](uintptr_t addr, size_t length, const char* expected_perms) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto report = test_helper::find_memory_mapping(addr, maps);
    EXPECT_NE(report, std::nullopt);
    if (report.has_value()) {
      EXPECT_EQ(report->start, addr);
      EXPECT_EQ(report->end, addr + length);
      EXPECT_EQ(report->perms, expected_perms);
    }
  };

  auto mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

  // Split the unmodified 2-page writable mapping before forking.
  SAFE_SYSCALL(mprotect(reinterpret_cast<void*>(addr + page_size), page_size, PROT_READ));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Modify the first page in the child, then restore write permissions on the second page: both
    // pieces should still coalesce in the child.
    reinterpret_cast<volatile uint8_t*>(addr)[0] = 0xEF;
    SAFE_SYSCALL(
        mprotect(reinterpret_cast<void*>(addr + page_size), page_size, PROT_READ | PROT_WRITE));
    expect_single_mapping(addr, page_size * 2, "rw-p");
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr)[0], 0xEF);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // The parent's mapping remains unmodified and coalesces when write permissions are restored.
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr)[0], 0);
  SAFE_SYSCALL(
      mprotect(reinterpret_cast<void*>(addr + page_size), page_size, PROT_READ | PROT_WRITE));
  expect_single_mapping(addr, page_size * 2, "rw-p");
}

// Verify that shrinking and regrowing a modified private file mapping via `mremap()` preserves its
// copy-on-write state across the remapped range.
TEST_F(MMapProcTest, PrivateFileMappingMremapShrinkAndRegrowPreservesCowModified) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_cow_mremap_shrink_regrow_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 3));

  auto expect_single_mapping = [&](uintptr_t addr, size_t length, const char* expected_perms) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto report = test_helper::find_memory_mapping(addr, maps);
    EXPECT_NE(report, std::nullopt);
    if (report.has_value()) {
      EXPECT_EQ(report->start, addr);
      EXPECT_EQ(report->end, addr + length);
      EXPECT_EQ(report->perms, expected_perms);
    }
  };

  auto mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size * 3, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

  // Shrink the 3-page mapping down to 2 pages, split off the second page as read-only, modify the
  // first page, regrow the first page to 2 pages (replacing the read-only second page), and then
  // regrow to 3 pages: all 3 pages remain in a single coalesced mapping with the modification
  // intact.
  void* shrunk = mremap(reinterpret_cast<void*>(addr), page_size * 3, page_size * 2,
                        /* flags = */ 0);
  ASSERT_EQ(shrunk, reinterpret_cast<void*>(addr)) << strerror(errno);

  SAFE_SYSCALL(mprotect(reinterpret_cast<void*>(addr + page_size), page_size, PROT_READ));
  reinterpret_cast<volatile uint8_t*>(addr)[0] = 0xAB;
  SAFE_SYSCALL(munmap(reinterpret_cast<void*>(addr + page_size), page_size));

  void* grown = mremap(reinterpret_cast<void*>(addr), page_size, page_size * 3, /* flags = */ 0);
  ASSERT_EQ(grown, reinterpret_cast<void*>(addr)) << strerror(errno);
  expect_single_mapping(addr, page_size * 3, "rw-p");
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr)[0], 0xAB);
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr + page_size)[0], 0);
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr + page_size * 2)[0], 0);
}

// Verify that shrinking a modified private file mapping via `mremap()` and mapping the unmapped
// range again from the source file keeps modifications to the first mapping isolated from the
// newly mapped range.
TEST_F(MMapProcTest, PrivateFileMappingMremapShrinkAndMmapRetainsSeparateMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_cow_mremap_shrink_mmap_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 2));

  auto mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t addr = reinterpret_cast<uintptr_t>(mapping->mapping());

  reinterpret_cast<volatile uint8_t*>(addr)[0] = 0xAB;
  reinterpret_cast<volatile uint8_t*>(addr + page_size)[0] = 0xCD;
  void* shrunk = mremap(reinterpret_cast<void*>(addr), page_size * 2, page_size, /* flags = */ 0);
  ASSERT_EQ(shrunk, reinterpret_cast<void*>(addr)) << strerror(errno);

  // Map the second page again from the underlying file: it should observe the unmodified file
  // contents (`0`) while the first page retains its copy-on-write modification (`0xAB`), and on
  // Starnix the two mappings remain distinct in `/proc/self/maps` because they are backed by
  // separate copy-on-write child VMOs, whereas Linux coalesces them into a single mapping.
  void* remapped = mmap(/* addr = */ reinterpret_cast<void*>(addr + page_size), page_size,
                        PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED, /* fd = */ fd.get(),
                        /* offset = */ static_cast<off_t>(page_size));
  ASSERT_EQ(remapped, reinterpret_cast<void*>(addr + page_size)) << strerror(errno);
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr)[0], 0xAB);
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(addr + page_size)[0], 0);

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
  auto first = test_helper::find_memory_mapping(addr, maps);
  ASSERT_NE(first, std::nullopt);
  EXPECT_EQ(first->start, addr);
  EXPECT_EQ(first->perms, "rw-p");
  if (test_helper::IsStarnix()) {
    EXPECT_EQ(first->end, addr + page_size);

    auto second = test_helper::find_memory_mapping(addr + page_size, maps);
    ASSERT_NE(second, std::nullopt);
    EXPECT_EQ(second->start, addr + page_size);
    EXPECT_EQ(second->end, addr + page_size * 2);
    EXPECT_EQ(second->perms, "rw-p");
  } else {
    EXPECT_EQ(first->end, addr + page_size * 2);
  }
}

// Verify that moving pages of a modified private file mapping to a second location via `mremap()`
// preserves their copy-on-write state across `mremap()` and `fork()`.
TEST_F(MMapProcTest, PrivateFileMappingMremapMovePreservesCowModified) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_cow_mremap_move_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 3));

  auto expect_single_mapping = [&](uintptr_t addr, size_t length, const char* expected_perms) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto report = test_helper::find_memory_mapping(addr, maps);
    EXPECT_NE(report, std::nullopt);
    if (report.has_value()) {
      EXPECT_EQ(report->start, addr);
      EXPECT_EQ(report->end, addr + length);
      EXPECT_EQ(report->perms, expected_perms);
    }
  };

  auto expect_split_mappings = [&](uintptr_t addr) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    for (size_t i = 0; i < 3; ++i) {
      auto report = test_helper::find_memory_mapping(addr + i * page_size, maps);
      EXPECT_NE(report, std::nullopt);
      if (report.has_value()) {
        EXPECT_EQ(report->start, addr + i * page_size);
        EXPECT_EQ(report->end, addr + (i + 1) * page_size);
        EXPECT_EQ(report->perms, "rw-p");
      }
    }
  };

  auto mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size * 3, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t src_addr = reinterpret_cast<uintptr_t>(mapping->mapping());

  reinterpret_cast<volatile uint8_t*>(src_addr)[0] = 0xAB;
  reinterpret_cast<volatile uint8_t*>(src_addr + page_size)[0] = 0xBC;

  // Move the middle page to `dst_addr`, leaving an unmapped gap between `page 0` and `page 2`.
  void* dst_addr = mmap(/* addr = */ nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS,
                        /* fd = */ -1, /* offset = */ 0);
  ASSERT_NE(dst_addr, MAP_FAILED) << strerror(errno);
  auto cleanup_dst = fit::defer([&] { SAFE_SYSCALL(munmap(dst_addr, page_size)); });

  void* moved = mremap(reinterpret_cast<void*>(src_addr + page_size), page_size, page_size,
                       MREMAP_MAYMOVE | MREMAP_FIXED, dst_addr);
  ASSERT_EQ(moved, dst_addr) << strerror(errno);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr)[0], 0xAB);
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(dst_addr)[0], 0xBC);
    // Write to `page 0` while `page 1` is an unmapped gap so the write only affects `page 0`, and
    // verify `page 2` and `dst_addr` remain readable.
    reinterpret_cast<volatile uint8_t*>(src_addr)[0] = 0xCD;
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr + page_size * 2)[0], 0);
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(dst_addr)[0], 0xBC);

    // Moving `dst_addr` back into the middle gap preserves its contents; on Starnix all 3 pages
    // also coalesce back into a single mapping, whereas on Linux private mappings that were
    // modified and split before `fork()` remain separate in the child process.
    void* restored = mremap(dst_addr, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED,
                            reinterpret_cast<void*>(src_addr + page_size));
    ASSERT_EQ(restored, reinterpret_cast<void*>(src_addr + page_size)) << strerror(errno);
    if (test_helper::IsStarnix()) {
      expect_single_mapping(src_addr, page_size * 3, "rw-p");
    } else {
      expect_split_mappings(src_addr);
    }
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr)[0], 0xCD);
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr + page_size)[0], 0xBC);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  void* restored = mremap(dst_addr, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED,
                          reinterpret_cast<void*>(src_addr + page_size));
  ASSERT_EQ(restored, reinterpret_cast<void*>(src_addr + page_size)) << strerror(errno);
  cleanup_dst.cancel();
  expect_single_mapping(src_addr, page_size * 3, "rw-p");
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr)[0], 0xAB);
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr + page_size)[0], 0xBC);
}

// Verify that when part of an unmodified private file mapping is moved to a second location via
// `mremap()` and then modified:
// - If the mapping was already promoted onto a shared copy-on-write child VMO before `mremap()`
//   (via `mprotect(PROT_READ | PROT_WRITE)` on a `PROT_READ` mapping), modifying the moved piece
//   updates the copy-on-write modified state on the stationary pieces too so they coalesce again on
//   Starnix.
// - If the mapping was created writable (`PROT_READ | PROT_WRITE`) so copy-on-write child VMO
//   creation is deferred until the first write, modifying the moved piece only promotes that piece
//   while the non-contiguous stationary pieces stay backed by the file VMO and remain separate when
//   the moved piece is remapped back into the gap.
TEST_F(MMapProcTest, PrivateFileMappingMremapModifyMovedUpdatesOriginalCowModified) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_cow_mremap_modify_moved_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 3));

  auto expect_single_mapping = [&](uintptr_t addr, size_t length, const char* expected_perms) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto report = test_helper::find_memory_mapping(addr, maps);
    EXPECT_NE(report, std::nullopt);
    if (report.has_value()) {
      EXPECT_EQ(report->start, addr);
      EXPECT_EQ(report->end, addr + length);
      EXPECT_EQ(report->perms, expected_perms);
    }
  };

  auto expect_split_mappings = [&](uintptr_t addr) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    for (size_t i = 0; i < 3; ++i) {
      auto report = test_helper::find_memory_mapping(addr + i * page_size, maps);
      EXPECT_NE(report, std::nullopt);
      if (report.has_value()) {
        EXPECT_EQ(report->start, addr + i * page_size);
        EXPECT_EQ(report->end, addr + (i + 1) * page_size);
        EXPECT_EQ(report->perms, "rw-p");
      }
    }
  };

  {
    // Map `PROT_READ` and promote to `PROT_READ | PROT_WRITE` via `mprotect()` so all 3 pages share
    // an unmodified copy-on-write child VMO before `mremap()` splits the mapping.
    auto mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, page_size * 3, PROT_READ, MAP_PRIVATE, fd.get(),
        /* offset = */ 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    uintptr_t src_addr = reinterpret_cast<uintptr_t>(mapping->mapping());
    SAFE_SYSCALL(
        mprotect(reinterpret_cast<void*>(src_addr), page_size * 3, PROT_READ | PROT_WRITE));

    // Move the middle page of the unmodified mapping to `dst_addr`, leaving `page 0` and `page 2`
    // at `src_addr` separated by an unmapped gap.
    void* dst_addr = mmap(/* addr = */ nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS,
                          /* fd = */ -1, /* offset = */ 0);
    ASSERT_NE(dst_addr, MAP_FAILED) << strerror(errno);
    auto cleanup_dst = fit::defer([&] { SAFE_SYSCALL(munmap(dst_addr, page_size)); });

    void* moved = mremap(reinterpret_cast<void*>(src_addr + page_size), page_size, page_size,
                         MREMAP_MAYMOVE | MREMAP_FIXED, dst_addr);
    ASSERT_EQ(moved, dst_addr) << strerror(errno);

    // Modify the moved mapping at `dst_addr`, then move it back into the middle gap: the moved
    // page retains its modification (without altering the underlying file), and on Starnix both the
    // moved piece and the stationary pieces share the same copy-on-write state and coalesce back
    // into a single 3-page mapping.
    reinterpret_cast<volatile uint8_t*>(dst_addr)[0] = 0xAB;
    void* restored = mremap(dst_addr, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED,
                            reinterpret_cast<void*>(src_addr + page_size));
    ASSERT_EQ(restored, reinterpret_cast<void*>(src_addr + page_size)) << strerror(errno);
    cleanup_dst.cancel();
    if (test_helper::IsStarnix()) {
      expect_single_mapping(src_addr, page_size * 3, "rw-p");
    } else {
      expect_split_mappings(src_addr);
    }
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr + page_size)[0], 0xAB);

    uint8_t file_byte = 0xFF;
    ASSERT_THAT(pread(fd.get(), &file_byte, 1, static_cast<off_t>(page_size)),
                SyscallSucceedsWithValue(1));
    EXPECT_EQ(file_byte, 0);
  }

  {
    // Map directly with `PROT_READ | PROT_WRITE` so copy-on-write child VMO creation is deferred
    // until the first write. Moving the middle page before any write and then modifying it promotes
    // only the moved page, leaving the non-contiguous stationary pages backed by the file VMO so
    // the 3 pages remain separate mappings when the middle page is moved back.
    auto mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, page_size * 3, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
        /* offset = */ 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    uintptr_t src_addr = reinterpret_cast<uintptr_t>(mapping->mapping());

    void* dst_addr = mmap(/* addr = */ nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS,
                          /* fd = */ -1, /* offset = */ 0);
    ASSERT_NE(dst_addr, MAP_FAILED) << strerror(errno);
    auto cleanup_dst = fit::defer([&] { SAFE_SYSCALL(munmap(dst_addr, page_size)); });

    void* moved = mremap(reinterpret_cast<void*>(src_addr + page_size), page_size, page_size,
                         MREMAP_MAYMOVE | MREMAP_FIXED, dst_addr);
    ASSERT_EQ(moved, dst_addr) << strerror(errno);

    reinterpret_cast<volatile uint8_t*>(dst_addr)[0] = 0xCD;
    void* restored = mremap(dst_addr, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED,
                            reinterpret_cast<void*>(src_addr + page_size));
    ASSERT_EQ(restored, reinterpret_cast<void*>(src_addr + page_size)) << strerror(errno);
    cleanup_dst.cancel();
    expect_split_mappings(src_addr);
    EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(src_addr + page_size)[0], 0xCD);

    uint8_t file_byte = 0xFF;
    ASSERT_THAT(pread(fd.get(), &file_byte, 1, static_cast<off_t>(page_size)),
                SyscallSucceedsWithValue(1));
    EXPECT_EQ(file_byte, 0);
  }
}

// Verify that modifying a private file mapping does not mark a second independent private mapping
// of the same file descriptor as copy-on-write modified.
TEST_F(MMapProcTest, PrivateFileMappingSecondMmapIsNotCowModified) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_cow_second_mmap_file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0644));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  SAFE_SYSCALL(ftruncate(fd.get(), page_size * 2));

  auto expect_single_mapping = [&](uintptr_t addr, size_t length, const char* expected_perms) {
    std::string maps;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
    auto report = test_helper::find_memory_mapping(addr, maps);
    EXPECT_NE(report, std::nullopt);
    if (report.has_value()) {
      EXPECT_EQ(report->start, addr);
      EXPECT_EQ(report->end, addr + length);
      EXPECT_EQ(report->perms, expected_perms);
    }
  };

  auto first_mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(first_mapping, SyscallResultIsOk());
  uintptr_t first_addr = reinterpret_cast<uintptr_t>(first_mapping->mapping());

  // Modify the first private mapping.
  reinterpret_cast<volatile uint8_t*>(first_addr)[0] = 0xAB;

  // Map the same file privately a second time. The second mapping is backed by its own unmodified
  // copy-on-write state: it observes the original file contents (`0`), and splitting it via
  // `mprotect()` and restoring permissions coalesces it back into a single mapping.
  auto second_mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, page_size * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
      /* offset = */ 0);
  ASSERT_THAT(second_mapping, SyscallResultIsOk());
  uintptr_t second_addr = reinterpret_cast<uintptr_t>(second_mapping->mapping());

  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(first_addr)[0], 0xAB);
  EXPECT_EQ(reinterpret_cast<volatile uint8_t*>(second_addr)[0], 0);

  SAFE_SYSCALL(mprotect(reinterpret_cast<void*>(second_addr + page_size), page_size, PROT_READ));
  SAFE_SYSCALL(mprotect(reinterpret_cast<void*>(second_addr + page_size), page_size,
                        PROT_READ | PROT_WRITE));
  expect_single_mapping(second_addr, page_size * 2, "rw-p");
}

TEST_F(MMapProcTest, DevZeroPrivateMapsEntry) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  fbl::unique_fd dev_zero(open("/dev/zero", O_RDWR));
  ASSERT_TRUE(dev_zero.is_valid()) << strerror(errno);

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE,
                                               MAP_PRIVATE, dev_zero.get(), /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uintptr_t addr = mapping->address();

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/maps", &maps));
  auto report = test_helper::find_memory_mapping(addr, maps);
  ASSERT_NE(report, std::nullopt);
  EXPECT_EQ(report->start, addr);
  EXPECT_EQ(report->end, addr + 2 * page_size);
  EXPECT_EQ(report->perms, "rw-p");
  EXPECT_EQ(report->pathname, "/dev/zero");
}

class MMapAllProtectionsTest : public testing::TestWithParam<std::tuple<int, int>> {};

TEST_P(MMapAllProtectionsTest, PrivateFileMappingAllowAllProtections) {
  // Calls with the given protection levels `mmap` with `MAP_PRIVATE` and `mprotect`.
  // Does so over various file descriptors, and expect the calls to succeed.

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir tmp_dir;
  std::string path = tmp_dir.path() + "/private_mapped_file";

  std::vector<fbl::unique_fd> fds;
  fds.emplace_back(test_helper::MemFdCreate("try_read", O_RDONLY));
  fds.emplace_back(open("/proc/self/exe", O_RDONLY));
  fds.emplace_back(open(path.c_str(), O_RDONLY | O_CREAT | O_TRUNC, 0666));

  const auto [mmap_prot, mprotect_flag] = MMapAllProtectionsTest::GetParam();
  for (const auto& fd : fds) {
    ASSERT_TRUE(fd.is_valid());
    auto mapping =
        test_helper::ScopedMMap::MMap(nullptr, page_size, mmap_prot, MAP_PRIVATE, fd.get(), 0);
    EXPECT_THAT(mapping, SyscallResultIsOk());
    if (mapping.is_ok()) {
      auto addr = mapping->mapping();
      EXPECT_THAT(mprotect(addr, page_size, mprotect_flag), SyscallSucceeds());
    }
  }
}

namespace {

std::string ProtectionToString(int prot) {
  std::string result;
  if (prot & PROT_READ) {
    result += "r";
  } else {
    result += "_";
  }
  if (prot & PROT_WRITE) {
    result += "w";
  } else {
    result += "_";
  }
  if (prot & PROT_EXEC) {
    result += "x";
  } else {
    result += "_";
  }
  return result;
}

const auto kAllMmapProtections =
    testing::Values(PROT_READ, PROT_READ | PROT_WRITE, PROT_READ | PROT_EXEC,
                    PROT_READ | PROT_WRITE | PROT_EXEC, PROT_NONE);

}  // namespace

INSTANTIATE_TEST_SUITE_P(MMapAllProtectionsTest, MMapAllProtectionsTest,
                         testing::Combine(kAllMmapProtections, kAllMmapProtections),
                         [](const testing::TestParamInfo<std::tuple<int, int>>& info) {
                           return ProtectionToString(std::get<0>(info.param)) + "_and_" +
                                  ProtectionToString(std::get<1>(info.param));
                         });

bool IsMapped(uintptr_t addr) {
  static const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  int rv = msync(reinterpret_cast<void*>(addr & ~(page_size - 1)), page_size, MS_ASYNC);

  if (rv == 0) {
    return true;
  }
  if (errno != ENOMEM) {
    ADD_FAILURE() << "Unexpected msync error " << errno << " on addr " << addr;
    abort();
  }
  return false;
}

// Creates a mapping 4 pages long:
//  | first_page | second_page | third_page | fourth_page |
//  ^
//  |
//  +--- mapping
//
// Then we mark the first 3 pages as MADV_DONTFORK, undo the annotation on the third page with
// DOFORK, remap the first page to a different location, and create a new mapping at the location
// previously occupied by the first page.
//
//    DONTFORK     DONTFORK                                           DONTFORK              DONTFORK
//  | new page   | second_page | third_page | | fourth_page |  .... | remapped_first_page |
//  remapped_extended | ^                                                               ^ | | | +---
//  remapped
//  |
//  +--- mapping
//
// After forking, in the child process we expect the new mapping and the third page of the original
// mapping to exist in the child. The first page retains its DONTFORK behavior from the madvise()
// call even in its new location. The second page in the remapped location inherits the DONTFORK
// flag from the allocation it is extending. The second page of the original mapping preserves its
// DONTFORK flag from the madvise() call. The remapped first page does not have a DONTFORK flag set
// since it is a new allocation despite it existing in a memory range that had DONTFORK set
// previously.
TEST(Madvise, SetDontForkThenRemap) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* mapping = mmap(nullptr, 4 * page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(mapping, MAP_FAILED);

  SAFE_SYSCALL(madvise(mapping, page_size * 3, MADV_DONTFORK));
  SAFE_SYSCALL(
      madvise(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mapping) + page_size * 2),
              page_size, MADV_DOFORK));

  void* remapped = mremap(mapping, page_size, page_size * 2, MREMAP_MAYMOVE);
  ASSERT_NE(remapped, MAP_FAILED);

  void* new_mapping = mmap(mapping, page_size, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
  ASSERT_EQ(new_mapping, mapping);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_TRUE(IsMapped(reinterpret_cast<uintptr_t>(mapping)));
    EXPECT_TRUE(IsMapped(reinterpret_cast<uintptr_t>(mapping) + 2 * page_size));
    EXPECT_TRUE(IsMapped(reinterpret_cast<uintptr_t>(mapping) + 3 * page_size));
    EXPECT_FALSE(IsMapped(reinterpret_cast<uintptr_t>(mapping) + page_size));
    EXPECT_FALSE(IsMapped(reinterpret_cast<uintptr_t>(remapped)));
    EXPECT_FALSE(IsMapped(reinterpret_cast<uintptr_t>(remapped) + page_size));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  munmap(mapping, 4 * page_size);
  munmap(remapped, 2 * page_size);
}

void ExpectBytesEqual(const void* addr, size_t length, uint8_t expected) {
  const auto* bytes = static_cast<const uint8_t*>(addr);
  for (size_t i = 0; i < length; ++i) {
    if (bytes[i] != expected) {
      ADD_FAILURE() << "Byte mismatch at offset " << i << ": expected 0x" << std::hex
                    << static_cast<unsigned>(expected) << ", got 0x"
                    << static_cast<unsigned>(bytes[i]) << std::dec;
      return;
    }
  }
}

TEST(Madvise, DontForkChildRemapIsZeroed) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  constexpr size_t kPages = 6;
  auto mapping = test_helper::ScopedMMap::MMapAnon(kPages * page_size);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  for (size_t i = 0; i < kPages; ++i) {
    memset(mapping->at(i * page_size), static_cast<int>(0x11 * (i + 1)), page_size);
  }

  // Mark pages 1-3 DONTFORK, split across a committed PROT_NONE page (page 2) and a page carrying
  // both DONTFORK and WIPEONFORK (page 3), adjacent to a WIPEONFORK-only inherited page (page 4).
  ASSERT_THAT(madvise(mapping->at(page_size), 3 * page_size, MADV_DONTFORK), SyscallSucceeds());
  ASSERT_THAT(mprotect(mapping->at(2 * page_size), page_size, PROT_NONE), SyscallSucceeds());
  ASSERT_THAT(madvise(mapping->at(3 * page_size), 2 * page_size, MADV_WIPEONFORK),
              SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_TRUE(IsMapped(mapping->address()));
    EXPECT_FALSE(IsMapped(mapping->address() + page_size));
    EXPECT_FALSE(IsMapped(mapping->address() + (2 * page_size)));
    EXPECT_FALSE(IsMapped(mapping->address() + (3 * page_size)));
    EXPECT_TRUE(IsMapped(mapping->address() + (4 * page_size)));
    EXPECT_TRUE(IsMapped(mapping->address() + (5 * page_size)));

    ExpectBytesEqual(mapping->at(0), page_size, 0x11);
    ExpectBytesEqual(mapping->at(4 * page_size), page_size, 0);
    ExpectBytesEqual(mapping->at(5 * page_size), page_size, 0x66);

    auto page1 =
        test_helper::ScopedMMap::MMap(mapping->at(page_size), page_size, PROT_READ | PROT_WRITE,
                                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    ASSERT_THAT(page1, SyscallResultIsOk());
    ASSERT_EQ(page1->mapping(), mapping->at(page_size));

    auto pages23 = test_helper::ScopedMMap::MMap(mapping->at(2 * page_size), 2 * page_size,
                                                 PROT_READ | PROT_WRITE,
                                                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    ASSERT_THAT(pages23, SyscallResultIsOk());
    ASSERT_EQ(pages23->mapping(), mapping->at(2 * page_size));

    ExpectBytesEqual(page1->mapping(), page_size, 0);
    ExpectBytesEqual(pages23->mapping(), 2 * page_size, 0);

    // Writing to the child's fresh and wiped pages must not affect the parent.
    memset(page1->mapping(), 0x99, page_size);
    memset(pages23->mapping(), 0x99, 2 * page_size);
    memset(mapping->at(4 * page_size), 0x99, page_size);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(mprotect(mapping->at(2 * page_size), page_size, PROT_READ | PROT_WRITE),
              SyscallSucceeds());
  for (size_t i = 0; i < kPages; ++i) {
    ExpectBytesEqual(mapping->at(i * page_size), page_size, static_cast<uint8_t>(0x11 * (i + 1)));
  }
}

TEST(Madvise, DontForkChildMmapAnyIsZeroed) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t length = 2 * page_size;
  auto mapping = test_helper::ScopedMMap::MMapAnon(length);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  memset(mapping->mapping(), 0xaa, length);
  ASSERT_THAT(madvise(mapping->mapping(), length, MADV_DONTFORK), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_FALSE(IsMapped(mapping->address()));
    // Pass the omitted address as a non-fixed hint so the allocator deterministically reuses the
    // DONTFORK hole and exercises zeroing there.
    auto child_mapping = test_helper::ScopedMMap::MMap(
        mapping->mapping(), length, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_THAT(child_mapping, SyscallResultIsOk());
    ASSERT_EQ(child_mapping->address(), mapping->address());
    ExpectBytesEqual(child_mapping->mapping(), length, 0);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  ExpectBytesEqual(mapping->mapping(), length, 0xaa);
}

void CheckDontForkChildMremapGrowthIsZeroed(int flags, int fd) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto map_rw = [&](size_t size) {
    return test_helper::ScopedMMap::MMap(nullptr, size, PROT_READ | PROT_WRITE, flags, fd, 0);
  };

  // Region for in-place growth from page 0 into DONTFORK page 1.
  auto grow_region = ASSERT_RESULT_SUCCESS_AND_RETURN(map_rw(2 * page_size));
  memset(grow_region.at(0), 0xaa, page_size);
  memset(grow_region.at(page_size), 0xbb, page_size);
  ASSERT_THAT(madvise(grow_region.at(page_size), page_size, MADV_DONTFORK), SyscallSucceeds());

  // Source page and 2-page DONTFORK hole for MREMAP_FIXED move-and-grow.
  auto move_src = ASSERT_RESULT_SUCCESS_AND_RETURN(map_rw(page_size));
  memset(move_src.mapping(), 0xcc, page_size);

  auto move_hole = ASSERT_RESULT_SUCCESS_AND_RETURN(map_rw(2 * page_size));
  memset(move_hole.at(0), 0xdd, page_size);
  memset(move_hole.at(page_size), 0xee, page_size);
  ASSERT_THAT(madvise(move_hole.mapping(), 2 * page_size, MADV_DONTFORK), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_FALSE(IsMapped(grow_region.address() + page_size));
    void* grown = mremap(grow_region.mapping(), page_size, 2 * page_size, 0);
    ASSERT_EQ(grown, grow_region.mapping()) << strerror(errno);
    auto unmap_grown = fit::defer([&] { munmap(grown, 2 * page_size); });
    ExpectBytesEqual(grown, page_size, 0xaa);
    ExpectBytesEqual(static_cast<uint8_t*>(grown) + page_size, page_size, 0);

    EXPECT_FALSE(IsMapped(move_hole.address()));
    EXPECT_FALSE(IsMapped(move_hole.address() + page_size));
    void* moved = mremap(move_src.mapping(), page_size, 2 * page_size,
                         MREMAP_MAYMOVE | MREMAP_FIXED, move_hole.mapping());
    ASSERT_EQ(moved, move_hole.mapping()) << strerror(errno);
    auto unmap_moved = fit::defer([&] { munmap(moved, 2 * page_size); });
    ExpectBytesEqual(moved, page_size, 0xcc);
    ExpectBytesEqual(static_cast<uint8_t*>(moved) + page_size, page_size, 0);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  ExpectBytesEqual(grow_region.at(0), page_size, 0xaa);
  ExpectBytesEqual(grow_region.at(page_size), page_size, 0xbb);
  ExpectBytesEqual(move_src.mapping(), page_size, 0xcc);
  ExpectBytesEqual(move_hole.at(0), page_size, 0xdd);
  ExpectBytesEqual(move_hole.at(page_size), page_size, 0xee);
}

TEST(Madvise, DontForkChildMremapGrowthIsZeroed) {
  CheckDontForkChildMremapGrowthIsZeroed(MAP_PRIVATE | MAP_ANONYMOUS, /* fd = */ -1);
}

TEST(Madvise, DontForkThenDoForkPreservesData) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto mapping = test_helper::ScopedMMap::MMapAnon(page_size);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  memset(mapping->mapping(), 0x77, page_size);
  ASSERT_THAT(madvise(mapping->mapping(), page_size, MADV_DONTFORK), SyscallSucceeds());
  ASSERT_THAT(madvise(mapping->mapping(), page_size, MADV_DOFORK), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_TRUE(IsMapped(mapping->address()));
    ExpectBytesEqual(mapping->mapping(), page_size, 0x77);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(Madvise, DevZeroPrivateDontForkChildMremapGrowthIsZeroed) {
  fbl::unique_fd dev_zero(open("/dev/zero", O_RDWR));
  ASSERT_TRUE(dev_zero.is_valid()) << strerror(errno);
  CheckDontForkChildMremapGrowthIsZeroed(MAP_PRIVATE, dev_zero.get());
}

TEST(MmapTest, DevZeroSharedAndPrivateSemantics) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  fbl::unique_fd dev_zero(open("/dev/zero", O_RDWR));
  ASSERT_TRUE(dev_zero.is_valid()) << strerror(errno);

  // Reserve a 3-page region for in-place `mremap` growth beyond the initial length.
  auto reserved =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(3 * page_size, PROT_NONE));
  void* priv_base = reserved.mapping();
  reserved.Unmap();

  // Non-zero offset on MAP_PRIVATE /dev/zero still produces zero-filled memory and can be grown
  // past its initial size after shrinking.
  size_t mapped_len = 2 * page_size;
  void* mapped = mmap(priv_base, mapped_len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED,
                      dev_zero.get(), static_cast<off_t>(page_size));
  ASSERT_EQ(mapped, priv_base) << strerror(errno);
  auto unmap_priv =
      fit::defer([&] { EXPECT_THAT(munmap(priv_base, mapped_len), SyscallSucceeds()); });

  ExpectBytesEqual(priv_base, 2 * page_size, 0);
  memset(priv_base, 0x11, page_size);
  memset(static_cast<uint8_t*>(priv_base) + page_size, 0x22, page_size);

  ASSERT_EQ(mremap(priv_base, 2 * page_size, page_size, 0), priv_base) << strerror(errno);
  mapped_len = page_size;
  void* grown = mremap(priv_base, page_size, 3 * page_size, 0);
  ASSERT_EQ(grown, priv_base) << strerror(errno);
  mapped_len = 3 * page_size;
  ExpectBytesEqual(grown, page_size, 0x11);
  ExpectBytesEqual(static_cast<uint8_t*>(grown) + page_size, 2 * page_size, 0);

  // MAP_SHARED /dev/zero rejects MADV_WIPEONFORK and shares writes with forked children, while
  // separate mmap() calls do not share state.
  auto shared_a = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                                MAP_SHARED, dev_zero.get(), /* offset = */ 0);
  auto shared_b = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                                MAP_SHARED, dev_zero.get(), /* offset = */ 0);
  ASSERT_THAT(shared_a, SyscallResultIsOk());
  ASSERT_THAT(shared_b, SyscallResultIsOk());
  EXPECT_THAT(madvise(shared_a->mapping(), page_size, MADV_WIPEONFORK),
              SyscallFailsWithErrno(EINVAL));

  memset(shared_a->mapping(), 0x55, page_size);
  ExpectBytesEqual(shared_b->mapping(), page_size, 0);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ExpectBytesEqual(shared_a->mapping(), page_size, 0x55);
    memset(shared_a->mapping(), 0x66, page_size);
  });
  EXPECT_TRUE(helper.WaitForChildren());
  ExpectBytesEqual(shared_a->mapping(), page_size, 0x66);
  ExpectBytesEqual(shared_b->mapping(), page_size, 0);
}

TEST(Mremap, RemapMayMoveSpanningMappings) {
  if (test_helper::IsKernelVersionAtLeast(6, 17)) {
    GTEST_SKIP() << "Moving multiple mappings is supported in Linux 6.17 and newer, skipping.";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* mapping =
      mmap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(mapping, MAP_FAILED);

  SAFE_SYSCALL(mprotect(mapping, page_size, PROT_READ));

  void* destination =
      mmap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(destination, MAP_FAILED);

  SAFE_SYSCALL(munmap(destination, 2 * page_size));

  void* remapped =
      mremap(mapping, 2 * page_size, 2 * page_size, MREMAP_MAYMOVE | MREMAP_FIXED, destination);
  EXPECT_EQ(remapped, MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  SAFE_SYSCALL(munmap(mapping, 2 * page_size));
}

TEST(Mremap, BadAddressReturnsEfault) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // Map and immediately unmap a 2-page region so we can obtain two guaranteed
  // unmapped, non-overlapping addresses (`addr` and `dst`).
  void* base = mmap(nullptr, 2 * page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(base, MAP_FAILED);
  SAFE_SYSCALL(munmap(base, 2 * page_size));

  void* addr = base;
  void* dst = reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(base) + page_size);

  // Expanding unmapped address should return EFAULT.
  EXPECT_EQ(mremap(addr, page_size, 2 * page_size, 0), MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  EXPECT_EQ(mremap(addr, page_size, 2 * page_size, MREMAP_MAYMOVE), MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  // Shrinking unmapped address should return EFAULT.
  EXPECT_EQ(mremap(addr, 2 * page_size, page_size, 0), MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  // Remapping with the same size on unmapped address should return EFAULT.
  EXPECT_EQ(mremap(addr, page_size, page_size, 0), MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  // Moving unmapped address to a non-overlapping destination with FIXED should return EFAULT.
  EXPECT_EQ(mremap(addr, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst), MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  // Remapping with old_length == 0 on unmapped address should return EFAULT.
  EXPECT_EQ(mremap(addr, 0, page_size, MREMAP_MAYMOVE), MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  EXPECT_EQ(mremap(addr, 0, page_size, 0), MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  // Unaligned address should return EINVAL, not EFAULT (alignment check happens first).
  void* unaligned_addr = reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(addr) + 1);
  EXPECT_EQ(mremap(unaligned_addr, page_size, 2 * page_size, 0), MAP_FAILED);
  EXPECT_EQ(errno, EINVAL);
}

TEST(Mremap, RemapPartOfMapping) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* mapping =
      mmap(nullptr, 3 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(mapping, MAP_FAILED);

  reinterpret_cast<volatile char*>(mapping)[0] = 'a';
  reinterpret_cast<volatile char*>(mapping)[page_size] = 'b';
  reinterpret_cast<volatile char*>(mapping)[2 * page_size] = 'c';

  void* target =
      mmap(nullptr, 3 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(target, MAP_FAILED);

  reinterpret_cast<volatile char*>(target)[0] = 'x';
  reinterpret_cast<volatile char*>(target)[page_size] = 'y';
  reinterpret_cast<volatile char*>(target)[2 * page_size] = 'z';

  void* remap_source = reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(mapping) + page_size);
  void* remap_destination =
      reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(target) + page_size);

  void* remapped =
      mremap(remap_source, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, remap_destination);
  ASSERT_EQ(remapped, remap_destination);

  EXPECT_EQ('a', reinterpret_cast<volatile char*>(mapping)[0]);
  EXPECT_TRUE(test_helper::TestThatAccessSegfaults(static_cast<std::byte*>(mapping) + page_size,
                                                   test_helper::AccessType::Read));
  EXPECT_EQ('c', reinterpret_cast<volatile char*>(mapping)[2 * page_size]);

  EXPECT_EQ('x', reinterpret_cast<volatile char*>(target)[0]);
  EXPECT_EQ('b', reinterpret_cast<volatile char*>(target)[page_size]);
  EXPECT_EQ('z', reinterpret_cast<volatile char*>(target)[2 * page_size]);
}

TEST(Mremap, MremapSharedCopy) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* source =
      mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(source, MAP_FAILED);
  reinterpret_cast<volatile char*>(source)[0] = 'a';

  void* remapped = mremap(source, 0, page_size, MREMAP_MAYMOVE);
  ASSERT_NE(remapped, MAP_FAILED);
  ASSERT_NE(remapped, source);
  EXPECT_EQ('a', reinterpret_cast<volatile char*>(remapped)[0]);
  EXPECT_EQ('a', reinterpret_cast<volatile char*>(source)[0]);

  // Changes are shared
  reinterpret_cast<volatile char*>(remapped)[0] = 'b';
  EXPECT_EQ('b', reinterpret_cast<volatile char*>(source)[0]);

  SAFE_SYSCALL(munmap(source, page_size));
  SAFE_SYSCALL(munmap(remapped, page_size));
}

TEST(Mremap, MremapDontUnmap) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* source =
      mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(source, MAP_FAILED);
  reinterpret_cast<volatile char*>(source)[1] = 'a';

  void* remapped = mremap(source, page_size, page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, 0);
  ASSERT_NE(remapped, MAP_FAILED);
  ASSERT_NE(remapped, source);
  EXPECT_EQ('a', reinterpret_cast<volatile char*>(remapped)[1]);
  // MREMAP_DONTUNMAP leaves the source mapped but makes any new access to the unmapped range a
  // pagefault that will be zero-filled in the absence of userfaultfd.
  EXPECT_EQ('\0', reinterpret_cast<volatile char*>(source)[1]);

  SAFE_SYSCALL(munmap(source, page_size));
  SAFE_SYSCALL(munmap(remapped, page_size));
}

TEST(Mremap, MremapDontUnmapFixed) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* source =
      mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(source, MAP_FAILED);

  void* available =
      mmap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(available, MAP_FAILED);
  SAFE_SYSCALL(munmap(available, 2 * page_size));

  // Check that the specified address wasn't ignored: if it was, remap would land on
  // available + page_size instead as this is the next unused range.
  void* remapped = mremap(source, page_size, page_size,
                          MREMAP_MAYMOVE | MREMAP_DONTUNMAP | MREMAP_FIXED, available);
  ASSERT_EQ(remapped, available);

  SAFE_SYSCALL(munmap(source, page_size));
  SAFE_SYSCALL(munmap(remapped, page_size));
}

TEST(Mremap, MremapDontUnmapSharedAnon) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 13)) {
    GTEST_SKIP()
        << "MREMAP_DONTUNMAP on shared memory isn't supported on Linux with kernel version older"
        << " than 5.13, skipping.";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* source =
      mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(source, MAP_FAILED);
  reinterpret_cast<volatile char*>(source)[0] = 'a';

  void* remapped = mremap(source, page_size, page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, 0);
  ASSERT_NE(remapped, MAP_FAILED);
  ASSERT_NE(remapped, source);
  EXPECT_EQ('a', reinterpret_cast<volatile char*>(remapped)[0]);
  // MREMAP_DONTUNMAP on shared anonymous memory creates a new mapping of the same memory.
  EXPECT_EQ('a', reinterpret_cast<volatile char*>(source)[0]);

  SAFE_SYSCALL(munmap(source, page_size));
  SAFE_SYSCALL(munmap(remapped, page_size));
}

TEST(Mremap, MremapDontUnmapGap) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* source =
      mmap(nullptr, 3 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(source, MAP_FAILED);
  SAFE_SYSCALL(
      munmap(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(source) + page_size), page_size));

  void* remapped =
      mremap(source, 3 * page_size, 3 * page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, 0);
  ASSERT_EQ(remapped, MAP_FAILED);
  SAFE_SYSCALL(munmap(source, 3 * page_size));
}

TEST(Mremap, MremapDontUnmapTwoSharedAnon) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 13)) {
    GTEST_SKIP()
        << "MREMAP_DONTUNMAP on shared memory isn't supported on Linux with kernel version older"
        << " than 5.13, skipping.";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* source =
      mmap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(source, MAP_FAILED);
  SAFE_SYSCALL(munmap(source, 2 * page_size));
  void* page1 = mmap(source, page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(page1, MAP_FAILED);
  void* page2 = mmap(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(source) + page_size),
                     page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(page2, MAP_FAILED);

  void* remapped =
      mremap(source, 2 * page_size, 2 * page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, 0);
  ASSERT_EQ(remapped, MAP_FAILED);
  SAFE_SYSCALL(munmap(source, 2 * page_size));
}

TEST(Mremap, GrowThenGrow) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* space =
      mmap(nullptr, 3 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(space, MAP_FAILED);
  munmap(space, 3 * page_size);

  void* mapping = mmap(space, page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
  ASSERT_EQ(mapping, space);

  void* first_remap = mremap(mapping, page_size, 2 * page_size, 0);
  ASSERT_EQ(first_remap, mapping);

  void* second_remap = mremap(mapping, 2 * page_size, 3 * page_size, 0);
  ASSERT_EQ(second_remap, mapping);

  munmap(mapping, 3 * page_size);
}

TEST(Mmap, ProtExecInChild) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    void* mapped =
        mmap(nullptr, page_size, PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(mapped, MAP_FAILED);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(Mmap, ChoosesSameAddress) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* addr1 = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(addr1, MAP_FAILED);
  ASSERT_EQ(munmap(addr1, page_size), 0);
  void* addr2 = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_EQ(addr1, addr2);
  ASSERT_EQ(munmap(addr2, page_size), 0);
}

TEST(Mmap, AddressesAreInDescendingOrder) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::vector<void*> addresses;
  auto restorer = fit::defer([&]() {
    for (auto addr : addresses) {
      EXPECT_EQ(munmap(addr, page_size), 0);
    }
  });

  for (size_t i = 0; i < 10; i++) {
    void* addr = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(addr, MAP_FAILED);
    addresses.push_back(addr);
  }

  for (size_t i = 1; i < addresses.size(); i++) {
    EXPECT_LT(addresses[i], addresses[i - 1]);
  }
}

TEST(Mmap, HintIgnoredIfInUse) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* page_in_use = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(page_in_use, MAP_FAILED);

  // Probe for the next available address
  void* next_addr = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(next_addr, page_in_use);
  ASSERT_EQ(munmap(next_addr, page_size), 0);

  // Try to mmap at the address that is unavailable, without an overwrite flag.
  void* hint_result = mmap(page_in_use, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  // mmap should have given us the next available address, ignoring the hint
  EXPECT_EQ(hint_result, next_addr);
  ASSERT_EQ(munmap(hint_result, page_size), 0);

  ASSERT_EQ(munmap(page_in_use, page_size), 0);
}

TEST(Mmap, HintRoundedDownIfMisaligned) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // Probe for a next available 1-page and 2-page gaps
  void* next_onepage = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(next_onepage, MAP_FAILED);
  void* next_twopage = mmap(nullptr, 2 * page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(next_twopage, MAP_FAILED);
  ASSERT_EQ(munmap(next_onepage, page_size), 0);
  ASSERT_EQ(munmap(next_twopage, 2 * page_size), 0);

  void* hint_result = mmap(static_cast<char*>(next_twopage) + 1, page_size, PROT_NONE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(hint_result, MAP_FAILED);
  EXPECT_NE(hint_result,
            next_onepage);  // Not ignoring the hint by allocating the next available 1-page gap
  EXPECT_EQ(hint_result, next_twopage);  // Instead, rounding down the hinted address and using it.
  ASSERT_EQ(munmap(hint_result, page_size), 0);

  hint_result = mmap(static_cast<char*>(next_twopage) + page_size - 1, page_size, PROT_NONE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(hint_result, MAP_FAILED);
  EXPECT_NE(hint_result,
            next_onepage);  // Not ignoring the hint by allocating the next available 1-page gap
  EXPECT_EQ(hint_result, next_twopage);  // Instead, rounding down the hinted address and using it.
  ASSERT_EQ(munmap(hint_result, page_size), 0);
}

TEST(Mmap, FixedAddressTooLow) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* low_addr = reinterpret_cast<void*>(page_size);
  void* addr = mmap(low_addr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
  ASSERT_EQ(addr, MAP_FAILED);
}

TEST(Mmap, HintedAddressTooLow) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* low_addr = reinterpret_cast<void*>(page_size);
  void* addr = mmap(low_addr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(addr, MAP_FAILED);
  ASSERT_NE(addr, low_addr);
  ASSERT_EQ(munmap(addr, page_size), 0);
}

TEST(Madvise, MadvRemoveZeroesMemory) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::vector<char> test_data(page_size, 'a');
  std::vector<char> zero_data(page_size, '\0');

  int fd = SAFE_SYSCALL(test_helper::MemFdCreate("madv_remove", 0));
  SAFE_SYSCALL(write(fd, test_data.data(), test_data.size()));

  void* addr = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  ASSERT_NE(addr, MAP_FAILED);
  close(fd);

  EXPECT_THAT(madvise(addr, page_size, MADV_REMOVE), SyscallSucceeds());
  EXPECT_EQ(memcmp(addr, zero_data.data(), zero_data.size()), 0);
  SAFE_SYSCALL(munmap(addr, page_size));
}

TEST(MMapTest, MsyncFlags) {
  char* mutable_storage = getenv("MUTABLE_STORAGE");
  // TODO(https://fxbug.dev/317285180) Fallback to /tmp if "MUTABLE_STORAGE" isn't set. This env var
  // is required once bare host tests removed.
  std::string dir = (mutable_storage != nullptr) ? std::string(mutable_storage) : "/tmp";
  ASSERT_FALSE(dir.empty());

  std::string test_folder = dir + "/msync_flags_XXXXXX";
  ASSERT_NE(mkdtemp(test_folder.data()), nullptr)
      << "failed to create test folder: " << std::strerror(errno);

  std::string path = test_folder + "/msync_flags_test";

  auto cleanup = fit::defer([&]() {
    remove(path.c_str());
    rmdir(test_folder.c_str());
  });

  int fd = open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0777);
  ASSERT_GE(fd, 0) << "Failed to open test file: " << strerror(errno);

  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  SAFE_SYSCALL(ftruncate(fd, page_size));

  void* addr = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  ASSERT_NE(addr, MAP_FAILED);

  // Test MS_ASYNC
  // Should return immediately (handled as no-op or scheduled).
  *reinterpret_cast<volatile char*>(addr) = 'a';
  EXPECT_THAT(msync(addr, page_size, MS_ASYNC), SyscallSucceeds());

  // Test MS_SYNC
  // Should persist data.
  *reinterpret_cast<volatile char*>(addr) = 'b';
  EXPECT_THAT(msync(addr, page_size, MS_SYNC), SyscallSucceeds());

  // Verify data on disk
  char file_content;
  EXPECT_EQ(pread(fd, &file_content, 1, 0), 1);
  EXPECT_EQ(file_content, 'b');

  // Test MS_INVALIDATE (combined with MS_SYNC)
  *reinterpret_cast<volatile char*>(addr) = 'c';
  EXPECT_THAT(msync(addr, page_size, MS_SYNC | MS_INVALIDATE), SyscallSucceeds());
  EXPECT_EQ(pread(fd, &file_content, 1, 0), 1);
  EXPECT_EQ(file_content, 'c');

  // Test MS_SYNC | MS_ASYNC (invalid)
  EXPECT_THAT(msync(addr, page_size, MS_SYNC | MS_ASYNC), SyscallFailsWithErrno(EINVAL));

  // Test MS_INVALIDATE only (should be like MS_ASYNC)
  *reinterpret_cast<volatile char*>(addr) = 'd';
  EXPECT_THAT(msync(addr, page_size, MS_INVALIDATE), SyscallSucceeds());
  // Data might not be synced

  // Test 0 flags (should be like MS_ASYNC)
  *reinterpret_cast<volatile char*>(addr) = 'e';
  EXPECT_THAT(msync(addr, page_size, 0), SyscallSucceeds());
  // Data might not be synced

  // Final sync to check last write if needed
  *reinterpret_cast<volatile char*>(addr) = 'f';
  EXPECT_THAT(msync(addr, page_size, MS_SYNC), SyscallSucceeds());
  EXPECT_EQ(pread(fd, &file_content, 1, 0), 1);
  EXPECT_EQ(file_content, 'f');

  SAFE_SYSCALL(munmap(addr, page_size));
  close(fd);
}

// Tests that mmap_min_addr specifies the minimum address that unprivileged processes can mmap.
TEST(MmapTest, MmapMinAddr) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Need CAP_SYS_ADMIN to run MmapTest.MmapMinAddr";
  }

  constexpr char kMmapMinAddr[] = "/proc/sys/vm/mmap_min_addr";
  // Write 10MB to mmap_min_addr and restore the original value after the test.
  auto mmap_min_addr = test_helper::ScopedSysctl::Create(kMmapMinAddr, "10485760\n");
  ASSERT_THAT(mmap_min_addr, SyscallResultIsOk());

  // Tries to mmap at `target_addr` as an unprivileged process.
  // Returns 0 on success, and the error number on failure.
  auto try_mmap_unprivileged = [](size_t target_addr) -> int {
    test_helper::ForkHelper helper;
    helper.OnlyWaitForForkedChildren();
    pid_t pid = helper.RunInForkedProcess([target_addr] {
      // Drop all capabilities to become unprivileged.
      test_helper::DropAllCapabilities();
      fit::result<int, test_helper::ScopedMMap> mmap_result = test_helper::ScopedMMap::MMap(
          reinterpret_cast<void*>(target_addr), 4096, PROT_READ | PROT_WRITE,
          MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
      if (mmap_result.is_error()) {
        _exit(mmap_result.error_value());
      }
      _exit(0);
    });
    test_helper::ForkResult result = helper.WaitForChild(pid);
    if (result.determined_result == testing::AssertionSuccess()) {
      return 0;
    }
    return result.subprocess_exit_status;
  };

  constexpr size_t k5Mb = 5242880;

  // mmap at 5MB should fail because 5MB < 10MB.
  EXPECT_EQ(try_mmap_unprivileged(k5Mb), EPERM);

  // Write 0MB to mmap_min_addr.
  EXPECT_TRUE(files::WriteFile(kMmapMinAddr, "0\n"));

  // mmap at 5MB should succeed now.
  EXPECT_EQ(try_mmap_unprivileged(k5Mb), 0);
}

TEST(MmapTest, MapFixedBelowMmapMinAddrFailsWithEperm) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::string min_addr_str;
  ASSERT_TRUE(files::ReadFileToString("/proc/sys/vm/mmap_min_addr", &min_addr_str));
  size_t mmap_min_addr = std::stoul(min_addr_str);
  ASSERT_GE(mmap_min_addr, page_size);
  void* low_addr = reinterpret_cast<void*>(mmap_min_addr - page_size);

  if (test_helper::IsStarnix() && test_helper::HasCapability(CAP_SYS_RAWIO)) {
    // On Starnix, [0, RESTRICTED_ASPACE_BASE) is reserved outside the user VMAR, so when
    // CAP_SYS_RAWIO is held, fixed mappings below mmap_min_addr pass the capability check and
    // fail with EINVAL.
    EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mmap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)),
        SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(low_addr, page_size, PROT_READ | PROT_WRITE,
                                                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mmap(low_addr, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)),
        SyscallFailsWithErrno(EINVAL));
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([page_size, mmap_min_addr, low_addr] {
    test_helper::DropAllCapabilities();

    // Unaligned fixed mappings below mmap_min_addr must fail with EINVAL even without
    // CAP_SYS_RAWIO.
    EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(reinterpret_cast<void*>(1), page_size,
                                                PROT_READ | PROT_WRITE,
                                                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0)),
                SyscallFailsWithErrno(EINVAL));

    // Fixed mappings at NULL (0) without CAP_SYS_RAWIO must fail with EPERM.
    EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0)),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mmap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)),
        SyscallFailsWithErrno(EPERM));

    // Fixed mappings below mmap_min_addr without CAP_SYS_RAWIO must fail with EPERM (not ENOMEM).
    EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(low_addr, page_size, PROT_READ | PROT_WRITE,
                                                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0)),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mmap(low_addr, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)),
        SyscallFailsWithErrno(EPERM));

    // Non-fixed mapping with a hint below mmap_min_addr must succeed and map at >= mmap_min_addr.
    if (mmap_min_addr > page_size) {
      void* hinted = mmap(reinterpret_cast<void*>(page_size), page_size, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
      ASSERT_NE(hinted, MAP_FAILED);
      EXPECT_GE(reinterpret_cast<uintptr_t>(hinted), mmap_min_addr);
      SAFE_SYSCALL(munmap(hinted, page_size));
    }
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// Verifies that closing a file descriptor while it remains mapped defers the
// close event until the memory mapping is unmapped.
//
// When a file is mapped and its file descriptor is closed, the underlying file
// description remains open for the lifetime of the mapping.
//
// An inotify watch is used to observe this deferred-close behavior: closing the
// file descriptor does not trigger an IN_CLOSE_* event while the mapping is
// active; the event is delivered only after unmapping the memory.
TEST(MmapTest, FileCloseDeferredWhileMapped) {
  test_helper::ScopedTempDir temp_dir;
  const std::string test_file_path = temp_dir.path() + "/mapped_file";

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::string file_contents(page_size, 'a');
  ASSERT_TRUE(files::WriteFile(test_file_path, file_contents));

  // Use an inotify watch to observe when the close event occurs.
  fbl::unique_fd inotify_fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_THAT(inotify_fd.get(), SyscallSucceeds());

  int wd = inotify_add_watch(inotify_fd.get(), test_file_path.c_str(),
                             IN_CLOSE_NOWRITE | IN_CLOSE_WRITE);
  ASSERT_THAT(wd, SyscallSucceeds());

  // Open the file and map it into memory.
  fbl::unique_fd file_fd(open(test_file_path.c_str(), O_RDONLY));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());

  void* mapped_addr = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, file_fd.get(), 0);
  ASSERT_NE(mapped_addr, MAP_FAILED) << strerror(errno);

  // Close the file descriptor while the mapping is still active.
  file_fd.reset();

  // No close event should be emitted yet while the mapping exists.
  char event_buf[sizeof(struct inotify_event) + NAME_MAX + 1];
  EXPECT_THAT(read(inotify_fd.get(), event_buf, sizeof(event_buf)), SyscallFailsWithErrno(EAGAIN));

  // Unmap the memory.
  ASSERT_THAT(munmap(mapped_addr, page_size), SyscallSucceeds());

  // The close event should now be delivered.
  ssize_t bytes_read = read(inotify_fd.get(), event_buf, sizeof(event_buf));
  ASSERT_THAT(bytes_read, SyscallSucceeds());
  ASSERT_GE(bytes_read, static_cast<ssize_t>(sizeof(struct inotify_event)));
  const auto* event = reinterpret_cast<const struct inotify_event*>(event_buf);
  EXPECT_EQ(event->wd, wd);
  EXPECT_TRUE(event->mask & IN_CLOSE_NOWRITE);
}

// Regression test for https://fxbug.dev/297433933: When a file is mapped twice
// (once read-only and once read-write with MAP_PRIVATE) and the process forks,
// writing to the writable MAP_PRIVATE mapping in the parent after fork() must
// not be visible through either the read-only mapping or the writable mapping
// in the child.
TEST(MmapTest, PrivateReadAndWriteFileMappingsIsolatedAcrossFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  const std::string initial_contents(page_size, 'a');
  ASSERT_THAT(pwrite(temp_file.fd(), initial_contents.data(), initial_contents.size(),
                     /* offset = */ 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(page_size)));

  for (int read_map_flags : {MAP_PRIVATE, MAP_SHARED}) {
    SCOPED_TRACE(read_map_flags == MAP_PRIVATE ? "read_mapping=MAP_PRIVATE"
                                               : "read_mapping=MAP_SHARED");

    auto read_mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, page_size, PROT_READ, read_map_flags, temp_file.fd(),
        /* offset = */ 0);
    ASSERT_THAT(read_mapping, SyscallResultIsOk());

    auto write_mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, temp_file.fd(),
        /* offset = */ 0);
    ASSERT_THAT(write_mapping, SyscallResultIsOk());

    volatile char* read_bytes = static_cast<volatile char*>(read_mapping->mapping());
    volatile char* write_bytes = static_cast<volatile char*>(write_mapping->mapping());

    // Fault in both mappings before fork().
    ASSERT_EQ(read_bytes[0], 'a');
    ASSERT_EQ(write_bytes[0], 'a');

    auto [parent_wrote, wait_for_parent_write] = test_helper::MakeRendezvous();
    test_helper::ForkHelper helper;
    helper.KillChildrenOnDestroy();
    helper.RunInForkedProcess([&] {
      wait_for_parent_write.hold();
      EXPECT_EQ(read_bytes[0], 'a');
      EXPECT_EQ(write_bytes[0], 'a');

      // Writing to the child's writable MAP_PRIVATE mapping must not affect its
      // read-only mapping or the parent's mappings.
      write_bytes[0] = 'c';
      EXPECT_EQ(read_bytes[0], 'a');
      EXPECT_EQ(write_bytes[0], 'c');
    });

    // Write to the writable MAP_PRIVATE mapping in the parent after fork().
    write_bytes[0] = 'b';
    parent_wrote.poke();

    ASSERT_TRUE(helper.WaitForChildren());
    EXPECT_EQ(write_bytes[0], 'b');
    EXPECT_EQ(read_bytes[0], 'a');
  }

  char file_byte = 0;
  ASSERT_THAT(pread(temp_file.fd(), &file_byte, /* count = */ 1, /* offset = */ 0),
              SyscallSucceedsWithValue(1));
  EXPECT_EQ(file_byte, 'a');
}

// Regression test for https://fxbug.dev/297433933: When a single MAP_PRIVATE
// file mapping is split via mprotect() into a read-only page and a read-write
// page, forking and writing in the parent must keep both pages isolated in the
// child.
TEST(MmapTest, SplitPrivateReadAndWriteFileMappingIsolatedAcrossFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  const std::string initial_contents(page_size * 2, 'a');
  ASSERT_THAT(pwrite(temp_file.fd(), initial_contents.data(), initial_contents.size(),
                     /* offset = */ 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(page_size * 2)));

  // Test both starting with PROT_READ (promoting page 1 to PROT_READ | PROT_WRITE)
  // and starting with PROT_READ | PROT_WRITE (writing a private copy-on-write
  // value to page 0 before downgrading it to PROT_READ).
  for (int initial_prot : {PROT_READ, PROT_READ | PROT_WRITE}) {
    SCOPED_TRACE(initial_prot == PROT_READ ? "initial_prot=PROT_READ"
                                           : "initial_prot=PROT_READ|PROT_WRITE");

    auto mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, page_size * 2, initial_prot, MAP_PRIVATE, temp_file.fd(),
        /* offset = */ 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());

    char* base = static_cast<char*>(mapping->mapping());
    volatile char* read_page = base;
    volatile char* write_page = base + page_size;

    const char expected_read_byte = (initial_prot & PROT_WRITE) ? 'p' : 'a';
    if (initial_prot == PROT_READ) {
      ASSERT_THAT(mprotect(base + page_size, page_size, PROT_READ | PROT_WRITE), SyscallSucceeds());
    } else {
      // Trigger a private CoW copy before downgrading page 0 to PROT_READ.
      read_page[0] = expected_read_byte;
      ASSERT_THAT(mprotect(base, page_size, PROT_READ), SyscallSucceeds());
    }

    // Fault in both pages before fork().
    ASSERT_EQ(read_page[0], expected_read_byte);
    ASSERT_EQ(write_page[0], 'a');

    auto [parent_wrote, wait_for_parent_write] = test_helper::MakeRendezvous();
    test_helper::ForkHelper helper;
    helper.KillChildrenOnDestroy();
    helper.RunInForkedProcess([&] {
      wait_for_parent_write.hold();
      EXPECT_EQ(read_page[0], expected_read_byte);
      EXPECT_EQ(write_page[0], 'a');

      write_page[0] = 'd';
      EXPECT_EQ(read_page[0], expected_read_byte);
      EXPECT_EQ(write_page[0], 'd');
    });

    // Modify the writable page in the parent, and also make page 0 writable in
    // the parent and modify it, verifying that the child's read-only page 0 is
    // isolated from post-fork writes in the parent.
    write_page[0] = 'b';
    SAFE_SYSCALL(mprotect(base, page_size, PROT_READ | PROT_WRITE));
    read_page[0] = 'c';
    parent_wrote.poke();

    ASSERT_TRUE(helper.WaitForChildren());
    EXPECT_EQ(read_page[0], 'c');
    EXPECT_EQ(write_page[0], 'b');
  }
}

TEST(MmapTest, MremapGrowInPlaceMergedPrivateAnonymousSubrange) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // Use 8 MiB PROT_NONE outer guards so ASLR neighbors cannot interfere and so post-fork user-mode
  // faults in libc/TLS do not batch-materialize `[page1, page3)` before `mremap` runs.
  constexpr size_t kGuardSize = size_t{8} * 1024 * 1024;
  const size_t reserved_size = (2 * kGuardSize) + (3 * page_size);

  auto reserved = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, reserved_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  auto* page1 = static_cast<uint8_t*>(reserved.mapping()) + kGuardSize;
  uint8_t* page2 = page1 + page_size;
  uint8_t* page3 = page1 + (2 * page_size);
  SAFE_SYSCALL(munmap(page1, 3 * page_size));

  ASSERT_EQ(mmap(page1, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                 -1, 0),
            page1)
      << strerror(errno);
  memset(page1, 0x11, page_size);

  ASSERT_EQ(mmap(page2, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                 -1, 0),
            page2)
      << strerror(errno);
  memset(page2, 0x22, page_size);

  // Verify a forked child whose coalesced [page1, page3) VMA has not yet been faulted in grows
  // `page2` in place and returns `page2` rather than `page1`.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_EQ(mremap(page2, page_size, 2 * page_size, MREMAP_MAYMOVE), page2) << strerror(errno);
    volatile uint8_t* child_page1 = page1;
    volatile uint8_t* child_page2 = page2;
    volatile uint8_t* child_page3 = page3;
    EXPECT_EQ(child_page1[0], 0x11);
    EXPECT_EQ(child_page2[0], 0x22);
    EXPECT_EQ(child_page3[0], 0x00);
    child_page1[0] = 0x44;
    child_page3[0] = 0x33;
    EXPECT_EQ(child_page1[0], 0x44);
    EXPECT_EQ(child_page3[0], 0x33);
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_FALSE(IsMapped(reinterpret_cast<uintptr_t>(page3)));

  // Grow `page2` from 1 page to 2 pages in place in the parent (eagerly mapped).
  ASSERT_EQ(mremap(page2, page_size, 2 * page_size, MREMAP_MAYMOVE), page2) << strerror(errno);
  EXPECT_EQ(page1[0], 0x11);
  EXPECT_EQ(page2[0], 0x22);
  EXPECT_EQ(page3[0], 0x00);
  EXPECT_EQ(page3[page_size - 1], 0x00);
  memset(page3, 0x33, page_size);

  // Growing [page2, page4) to 3 pages must relocate because page 4 is inside the upper PROT_NONE
  // guard, leaving `page1` mapped and intact while moving `page2` and `page3`.
  auto* relocated =
      static_cast<uint8_t*>(mremap(page2, 2 * page_size, 3 * page_size, MREMAP_MAYMOVE));
  ASSERT_NE(relocated, MAP_FAILED) << strerror(errno);
  auto cleanup_relocated = fit::defer([&] { SAFE_SYSCALL(munmap(relocated, 3 * page_size)); });
  EXPECT_NE(relocated, page2);
  EXPECT_NE(relocated, page1);

  EXPECT_TRUE(IsMapped(reinterpret_cast<uintptr_t>(page1)));
  EXPECT_FALSE(IsMapped(reinterpret_cast<uintptr_t>(page2)));
  EXPECT_FALSE(IsMapped(reinterpret_cast<uintptr_t>(page3)));
  EXPECT_EQ(page1[0], 0x11);
  EXPECT_EQ(relocated[0], 0x22);
  EXPECT_EQ(relocated[page_size], 0x33);
  EXPECT_EQ(relocated[2 * page_size], 0x00);
}

TEST(MmapTest, MremapGrowInPlaceFileSubrange) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  for (bool is_shared : {true, false}) {
    SCOPED_TRACE(is_shared ? "MAP_SHARED" : "MAP_PRIVATE");

    test_helper::ScopedTempFD temp_file;
    ASSERT_TRUE(temp_file);
    std::string contents(page_size, 'a');
    contents.append(page_size, 'b');
    contents.append(page_size, 'c');
    ASSERT_THAT(pwrite(temp_file.fd(), contents.data(), contents.size(), 0),
                SyscallSucceedsWithValue(static_cast<ssize_t>(contents.size())));

    auto reserved = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, 5 * page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    auto* page1 = static_cast<char*>(reserved.mapping()) + page_size;
    char* page2 = page1 + page_size;
    SAFE_SYSCALL(munmap(page1, 3 * page_size));

    if (is_shared) {
      ASSERT_EQ(
          mmap(page1, page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, temp_file.fd(), 0),
          page1)
          << strerror(errno);
      ASSERT_EQ(mmap(page2, page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED,
                     temp_file.fd(), static_cast<off_t>(page_size)),
                page2)
          << strerror(errno);
    } else {
      ASSERT_EQ(mmap(page1, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED,
                     temp_file.fd(), 0),
                page1)
          << strerror(errno);
      page1[0] = '1';
      page2[0] = '2';
    }

    ASSERT_EQ(mremap(page2, page_size, 2 * page_size, MREMAP_MAYMOVE), page2) << strerror(errno);

    EXPECT_EQ(page1[0], is_shared ? 'a' : '1');
    EXPECT_EQ(page1[1], 'a');
    EXPECT_EQ(page2[0], is_shared ? 'b' : '2');
    EXPECT_EQ(page2[1], 'b');
    EXPECT_EQ(page2[page_size], 'c');

    volatile char* vpage2 = page2;
    vpage2[page_size] = '3';
    char file_byte = 0;
    ASSERT_THAT(pread(temp_file.fd(), &file_byte, 1, static_cast<off_t>(2 * page_size)),
                SyscallSucceedsWithValue(1));
    EXPECT_EQ(file_byte, is_shared ? '3' : 'c');
    EXPECT_EQ(vpage2[page_size], '3');
  }
}

uintptr_t FindHighestMappablePage(size_t page_size) {
  auto in_address_space = [page_size](uintptr_t addr) {
    if (msync(reinterpret_cast<void*>(addr), page_size, MS_ASYNC) == 0) {
      return true;
    }
    void* mapped = mmap(reinterpret_cast<void*>(addr), page_size, PROT_NONE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (mapped != MAP_FAILED) {
      SAFE_SYSCALL(munmap(mapped, page_size));
      return true;
    }
    return errno == EEXIST;
  };

  // Pages from the stack up to the top of the address space are mappable, and none are above it.
  int stack_var = 0;
  auto pages = std::views::iota(reinterpret_cast<uintptr_t>(&stack_var) / page_size,
                                std::numeric_limits<uintptr_t>::max() / page_size);
  auto first_unmappable = std::ranges::partition_point(
      pages, [&](uintptr_t page) { return in_address_space(page * page_size); });
  return (*first_unmappable - 1) * page_size;
}

TEST(MmapTest, MremapGrowAtTopOfAddressSpace) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const uintptr_t top_addr = FindHighestMappablePage(page_size);
  ASSERT_NE(top_addr + page_size, uintptr_t{0});
  void* top_page = reinterpret_cast<void*>(top_addr);

  // Confirm the page immediately above `top_addr` is outside the user address space.
  ASSERT_EQ(mmap(reinterpret_cast<void*>(top_addr + page_size), page_size, PROT_NONE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0),
            MAP_FAILED);
  EXPECT_EQ(errno, ENOMEM);

  for (bool is_file : {false, true}) {
    SCOPED_TRACE(is_file ? "MAP_SHARED file" : "MAP_PRIVATE | MAP_ANONYMOUS");

    std::optional<test_helper::ScopedTempFD> temp_file;
    int fd = -1;
    int flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE;
    if (is_file) {
      temp_file.emplace();
      ASSERT_TRUE(*temp_file);
      std::string contents(page_size, 'a');
      contents.append(page_size, 'b');
      ASSERT_THAT(pwrite(temp_file->fd(), contents.data(), contents.size(), 0),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(contents.size())));
      fd = temp_file->fd();
      flags = MAP_SHARED | MAP_FIXED_NOREPLACE;
    }

    void* mapped = mmap(top_page, page_size, PROT_READ | PROT_WRITE, flags, fd, 0);
    if (!is_file && mapped == MAP_FAILED && errno == EEXIST) {
      GTEST_SKIP() << "The highest mappable page is already mapped (e.g. stack ASLR offset 0).";
    }
    ASSERT_EQ(mapped, top_page) << strerror(errno);
    auto cleanup_top = fit::defer([&] { SAFE_SYSCALL(munmap(top_page, page_size)); });

    auto* bytes = static_cast<char*>(mapped);
    if (!is_file) {
      memset(bytes, 'a', page_size);
    }

    // Without MREMAP_MAYMOVE, expanding past the top of the address space must fail with ENOMEM
    // and leave the original mapping intact.
    EXPECT_EQ(mremap(top_page, page_size, 2 * page_size, 0), MAP_FAILED);
    EXPECT_EQ(errno, ENOMEM);
    EXPECT_TRUE(IsMapped(top_addr));
    EXPECT_EQ(bytes[0], 'a');

    // With MREMAP_MAYMOVE, expanding past the top of the address space must relocate instead of
    // failing.
    auto* relocated =
        static_cast<char*>(mremap(top_page, page_size, 2 * page_size, MREMAP_MAYMOVE));
    ASSERT_NE(relocated, MAP_FAILED) << strerror(errno);
    cleanup_top.cancel();
    auto cleanup_relocated = fit::defer([&] { SAFE_SYSCALL(munmap(relocated, 2 * page_size)); });
    EXPECT_NE(relocated, top_page);
    EXPECT_FALSE(IsMapped(top_addr));

    EXPECT_EQ(relocated[0], 'a');
    EXPECT_EQ(relocated[page_size - 1], 'a');
    EXPECT_EQ(relocated[page_size], is_file ? 'b' : '\0');
    EXPECT_EQ(relocated[(2 * page_size) - 1], is_file ? 'b' : '\0');

    if (is_file) {
      volatile char* vrelocated = relocated;
      vrelocated[page_size] = 'c';
      char file_byte = 0;
      ASSERT_THAT(pread(temp_file->fd(), &file_byte, 1, static_cast<off_t>(page_size)),
                  SyscallSucceedsWithValue(1));
      EXPECT_EQ(file_byte, 'c');
    }
  }
}

TEST(MmapTest, MapFixedNoreplaceOverForkedLazyMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto anon_mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS,
      /* fd = */ -1, /* offset = */ 0);
  ASSERT_THAT(anon_mapping, SyscallResultIsOk());

  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);
  const std::string file_contents(2 * page_size, 'b');
  ASSERT_THAT(pwrite(temp_file.fd(), file_contents.data(), file_contents.size(), /* offset = */ 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(file_contents.size())));
  auto file_mapping = test_helper::ScopedMMap::MMap(
      /* addr = */ nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, temp_file.fd(),
      /* offset = */ 0);
  ASSERT_THAT(file_mapping, SyscallResultIsOk());

  char* anon_bytes = static_cast<char*>(anon_mapping->mapping());
  char* file_bytes = static_cast<char*>(file_mapping->mapping());
  anon_bytes[0] = 'a';
  ASSERT_EQ(file_bytes[0], 'b');

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Before touching either mapping in the child, MAP_FIXED_NOREPLACE must still reject overlaps
    // with EEXIST and preserve the inherited mappings.
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mmap(anon_bytes, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)),
        SyscallFailsWithErrno(EEXIST));
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mmap(anon_bytes + page_size, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)),
        SyscallFailsWithErrno(EEXIST));
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mmap(file_bytes, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)),
        SyscallFailsWithErrno(EEXIST));

    EXPECT_EQ(anon_bytes[0], 'a');
    EXPECT_EQ(file_bytes[0], 'b');
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(MmapTest, MapFixedNoreplaceOverVdso) {
  const uintptr_t vdso_addr = static_cast<uintptr_t>(getauxval(AT_SYSINFO_EHDR));
  if (vdso_addr == 0) {
    GTEST_SKIP() << "AT_SYSINFO_EHDR is not present";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* vdso_base = reinterpret_cast<void*>(vdso_addr);

  EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(vdso_base, page_size, PROT_READ,
                                              MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                                              /* fd = */ -1, /* offset = */ 0)),
              SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(vdso_base, /* length = */ 1, PROT_READ,
                                              MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                                              /* fd = */ -1, /* offset = */ 0)),
              SyscallFailsWithErrno(EEXIST));
}

TEST(MmapTest, MprotectOverflowLengthReturnsEnomem) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                               MAP_PRIVATE | MAP_ANONYMOUS, /* fd = */ -1,
                                               /* offset = */ 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  EXPECT_THAT(mprotect(nullptr, SIZE_MAX, PROT_READ), SyscallFailsWithErrno(ENOMEM));
  EXPECT_THAT(mprotect(mapping->mapping(),
                       SIZE_MAX - reinterpret_cast<uintptr_t>(mapping->mapping()), PROT_READ),
              SyscallFailsWithErrno(ENOMEM));
}

TEST(Mremap, SharedZeroOldSizeFixedOverlapAndAdjacent) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* space =
      mmap(nullptr, 3 * page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, /* fd = */ -1, 0);
  ASSERT_NE(space, MAP_FAILED);
  ASSERT_THAT(munmap(space, 3 * page_size), SyscallSucceeds());

  char* page0 = static_cast<char*>(space);
  char* src = page0 + page_size;
  auto src_map = test_helper::ScopedMMap::MMap(src, 2 * page_size, PROT_READ | PROT_WRITE,
                                               MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                                               /* fd = */ -1, /* offset = */ 0);
  ASSERT_THAT(src_map, SyscallResultIsOk());
  ASSERT_EQ(src_map->mapping(), src);
  src[0] = 's';

  // A destination range strictly straddling `src` (`page0 < src < page0 + 2 * page_size`) when
  // `old_size == 0` must fail with EINVAL without unmapping `src`.
  EXPECT_THAT(reinterpret_cast<intptr_t>(
                  mremap(src, 0, 2 * page_size, MREMAP_MAYMOVE | MREMAP_FIXED, page0)),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(src[0], 's');

  // Destination ending immediately below `src` (`page0 + page_size == src`) does not overlap.
  ASSERT_EQ(mremap(src, 0, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, page0), page0);
  auto unmap_page0 = fit::defer([&] { EXPECT_THAT(munmap(page0, page_size), SyscallSucceeds()); });
  volatile char* vpage0 = page0;
  volatile char* vsrc = static_cast<volatile char*>(src_map->mapping());
  EXPECT_EQ(vpage0[0], 's');
  vpage0[0] = 't';
  EXPECT_EQ(vsrc[0], 't');

  // When `dst == src` with `old_size == 0`, `[src, src + page_size)` is unmapped first and the
  // remap then fails with EFAULT because `src` is no longer mapped.
  EXPECT_THAT(
      reinterpret_cast<intptr_t>(mremap(src, 0, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, src)),
      SyscallFailsWithErrno(EFAULT));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(src, page_size, PROT_NONE,
                                            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                                            /* fd = */ -1, /* offset = */ 0),
              SyscallResultIsOk());
}

TEST_F(MMapProcTest, DevZeroPrivateMremapDontUnmapAndForkIsolation) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 7)) {
    GTEST_SKIP() << "MREMAP_DONTUNMAP requires Linux 5.7+";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  fbl::unique_fd dev_zero(open("/dev/zero", O_RDWR));
  ASSERT_TRUE(dev_zero.is_valid()) << strerror(errno);

  auto src_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, dev_zero.get(), 0));
  volatile char* src = static_cast<volatile char*>(src_map.mapping());
  src[0] = 'A';

  auto expect_dev_zero_mapping = [this](void* addr) -> testing::AssertionResult {
    std::string maps;
    std::string maps_path = proc_path() + "/self/maps";
    if (!files::ReadFileToString(maps_path, &maps)) {
      return testing::AssertionFailure() << "Failed to read " << maps_path;
    }
    auto mapping = test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(addr), maps);
    if (!mapping.has_value()) {
      return testing::AssertionFailure() << "Missing mapping for " << addr;
    }
    if (mapping->pathname != "/dev/zero") {
      return testing::AssertionFailure()
             << "Expected /dev/zero pathname for " << addr << ", got " << mapping->pathname;
    }
    return testing::AssertionSuccess();
  };
  ASSERT_TRUE(expect_dev_zero_mapping(src_map.mapping()));

  // `MREMAP_DONTUNMAP` on private `/dev/zero` must move the pages to the new mapping and leave
  // the source as fresh zeroed private memory without VMO aliasing.
  void* remapped =
      mremap(src_map.mapping(), page_size, page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr);
  ASSERT_NE(remapped, MAP_FAILED) << strerror(errno);
  auto cleanup_dst = fit::defer([&] { munmap(remapped, page_size); });

  ASSERT_TRUE(expect_dev_zero_mapping(src_map.mapping()));
  ASSERT_TRUE(expect_dev_zero_mapping(remapped));

  volatile char* dst = static_cast<volatile char*>(remapped);
  EXPECT_EQ(dst[0], 'A');
  EXPECT_EQ(src[0], '\0');
  src[0] = 'B';
  EXPECT_EQ(dst[0], 'A');

  // Private `/dev/zero` mappings remain copy-on-write across `fork(2)`.
  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess([dst] {
    EXPECT_EQ(dst[0], 'A');
    dst[0] = 'C';
    EXPECT_EQ(dst[0], 'C');
  });
  EXPECT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(dst[0], 'A');
}

// Finds the exclusive upper bound of the process's mappable user address space using
// `MAP_FIXED_NOREPLACE` probes (treating both a successful probe and `EEXIST` as in-range).
std::optional<uintptr_t> FindUserAspaceCeiling(size_t page_size) {
  auto anchor = test_helper::ScopedMMap::MMapAnon(page_size, PROT_NONE);
  if (anchor.is_error()) {
    return std::nullopt;
  }

  auto is_in_aspace = [page_size](size_t page_idx) -> bool {
    void* addr = reinterpret_cast<void*>(page_idx * page_size);
    auto mapping = test_helper::ScopedMMap::MMap(
        addr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    return mapping.is_ok() || mapping.error_value() == EEXIST;
  };

  const size_t max_page = std::numeric_limits<uintptr_t>::max() / page_size;
  size_t low_page = reinterpret_cast<uintptr_t>(anchor->mapping()) / page_size;
  size_t high_page = low_page;
  while (high_page < max_page && is_in_aspace(high_page)) {
    low_page = high_page;
    high_page = (high_page <= max_page / 2) ? (high_page * 2) : max_page;
  }
  if (is_in_aspace(high_page)) {
    return std::nullopt;
  }

  while (low_page + 1 < high_page) {
    const size_t mid_page = low_page + ((high_page - low_page) / 2);
    if (is_in_aspace(mid_page)) {
      low_page = mid_page;
    } else {
      high_page = mid_page;
    }
  }
  return high_page * page_size;
}

class UsercopyAspaceBoundaryTest : public ::testing::Test {
 protected:
  void SetUp() override {
    page_size_ = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    std::optional<uintptr_t> ceiling = FindUserAspaceCeiling(page_size_);
    ASSERT_TRUE(ceiling.has_value()) << "Failed to locate user address-space ceiling";
    ASSERT_GT(*ceiling, page_size_);

    auto mapping = test_helper::ScopedMMap::MMap(
        reinterpret_cast<void*>(*ceiling - page_size_), page_size_, PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (mapping.is_error() && mapping.error_value() == EEXIST) {
      GTEST_SKIP() << "Top user page is already mapped";
    }
    ASSERT_THAT(mapping, SyscallResultIsOk());
    top_page_ = std::move(mapping.value());
  }

  uint8_t* PtrBelowCeiling(size_t offset) const {
    return static_cast<uint8_t*>(top_page_.mapping()) + (page_size_ - offset);
  }

 private:
  size_t page_size_ = 0;
  test_helper::ScopedMMap top_page_;
};

TEST_F(UsercopyAspaceBoundaryTest, ControlValidAccessInsideTopPageSucceeds) {
  auto* ts = reinterpret_cast<struct timespec*>(PtrBelowCeiling(sizeof(struct timespec)));
  ASSERT_THAT(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, ts), SyscallSucceeds());

  *ts = {.tv_sec = 0, .tv_nsec = 0};
  ASSERT_THAT(HANDLE_EINTR(syscall(SYS_nanosleep, ts, nullptr)), SyscallSucceeds());

  constexpr char kDevNull[] = "/dev/null";
  char* path = reinterpret_cast<char*>(PtrBelowCeiling(sizeof(kDevNull)));
  memcpy(path, kDevNull, sizeof(kDevNull));
  fbl::unique_fd fd(openat(AT_FDCWD, path, O_RDONLY));
  EXPECT_THAT(fd.get(), SyscallSucceeds());
}

// Byte preservation after EFAULT is intentionally not asserted in the straddling-ceiling
// write/zero tests below: Linux's copy_to_user/put_user can partially write
// [ceiling - offset, ceiling) before faulting at the unmapped boundary. Starnix Usercopy's
// non-partial-mutation invariant is covered by usercopy unit tests.
TEST_F(UsercopyAspaceBoundaryTest, CopyoutStraddlingCeilingReturnsEfault) {
  static_assert(sizeof(struct timespec) == 16);
  constexpr size_t kOffset = 8;
  uint8_t* buf = PtrBelowCeiling(kOffset);

  EXPECT_THAT(syscall(SYS_clock_gettime, CLOCK_MONOTONIC, buf), SyscallFailsWithErrno(EFAULT));
}

TEST_F(UsercopyAspaceBoundaryTest, CopyinStraddlingCeilingReturnsEfault) {
  static_assert(sizeof(struct timespec) == 16);
  constexpr size_t kOffset = 8;
  uint8_t* buf = PtrBelowCeiling(kOffset);
  memset(buf, 0, kOffset);

  EXPECT_THAT(syscall(SYS_nanosleep, buf, nullptr), SyscallFailsWithErrno(EFAULT));
}

TEST_F(UsercopyAspaceBoundaryTest, CopyinUntilNullByteStraddlingCeilingReturnsEfault) {
  constexpr size_t kOffset = 16;
  char* path = reinterpret_cast<char*>(PtrBelowCeiling(kOffset));
  memset(path, 'a', kOffset);

  EXPECT_THAT(openat(AT_FDCWD, path, O_RDONLY), SyscallFailsWithErrno(EFAULT));
}

TEST_F(UsercopyAspaceBoundaryTest, UnameCopyoutStraddlingCeilingReturnsEfault) {
  static_assert(sizeof(struct utsname) > 16);
  constexpr size_t kOffset = 16;
  uint8_t* buf = PtrBelowCeiling(kOffset);

  // See CopyoutStraddlingCeilingReturnsEfault regarding byte preservation after EFAULT.
  EXPECT_THAT(syscall(SYS_uname, buf), SyscallFailsWithErrno(EFAULT));
}

TEST_F(UsercopyAspaceBoundaryTest, ZeroStraddlingCeilingViaWaitidReturnsEfault) {
  static_assert(sizeof(siginfo_t) > 8);
  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t child = helper.RunInForkedProcess([] { pause(); });
  helper.ExpectSignal(SIGKILL);

  auto* valid_siginfo = reinterpret_cast<siginfo_t*>(PtrBelowCeiling(sizeof(siginfo_t)));
  memset(valid_siginfo, 0x3c, sizeof(siginfo_t));
  ASSERT_THAT(
      HANDLE_EINTR(syscall(SYS_waitid, P_PID, child, valid_siginfo, WEXITED | WNOHANG, nullptr)),
      SyscallSucceeds());
  EXPECT_EQ(valid_siginfo->si_signo, 0);
  EXPECT_EQ(valid_siginfo->si_code, 0);
  EXPECT_EQ(valid_siginfo->si_pid, 0);

  constexpr size_t kOffset = 8;
  uint8_t* straddling_siginfo = PtrBelowCeiling(kOffset);

  // See CopyoutStraddlingCeilingReturnsEfault regarding byte preservation after EFAULT.
  EXPECT_THAT(HANDLE_EINTR(syscall(SYS_waitid, P_PID, child, straddling_siginfo, WEXITED | WNOHANG,
                                   nullptr)),
              SyscallFailsWithErrno(EFAULT));

  ASSERT_THAT(kill(child, SIGKILL), SyscallSucceeds());
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(MmapTest, MremapForkedBlockedGrowsdownRelocates) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  constexpr size_t kGrowsdownSize = size_t{1024} * 1024;
  constexpr size_t kReservationSize = 2 * kGrowsdownSize;

  auto reservation = test_helper::ScopedMMap::MMap(
      nullptr, kReservationSize, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
  ASSERT_THAT(reservation, SyscallResultIsOk());

  // Replace the lower half of the reservation with a MAP_GROWSDOWN mapping so the upper half
  // remains a PROT_NONE blocker preventing in-place growth.
  void* growsdown = mmap(reservation->mapping(), kGrowsdownSize, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS | MAP_GROWSDOWN | MAP_FIXED, -1, 0);
  ASSERT_EQ(growsdown, reservation->mapping()) << strerror(errno);

  auto* bytes = static_cast<char*>(growsdown);
  bytes[0] = 'a';
  bytes[kGrowsdownSize - 1] = 'z';

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess([growsdown, page_size] {
    void* moved = mremap(growsdown, kGrowsdownSize, kReservationSize, MREMAP_MAYMOVE);
    ASSERT_NE(moved, MAP_FAILED) << strerror(errno);
    auto cleanup_moved = fit::defer([&] { SAFE_SYSCALL(munmap(moved, kReservationSize)); });

    EXPECT_NE(moved, growsdown);
    EXPECT_NE(moved, nullptr);
    EXPECT_THAT(mprotect(moved, page_size, PROT_READ | PROT_GROWSDOWN), SyscallSucceeds());

    const auto* moved_bytes = static_cast<const char*>(moved);
    EXPECT_EQ(moved_bytes[0], 'a');
    EXPECT_EQ(moved_bytes[kGrowsdownSize - 1], 'z');
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(MmapTest, MremapForkedBlockedGrowsdownExhaustedAspaceReturnsEnomem) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const std::optional<uintptr_t> ceiling = FindUserAspaceCeiling(page_size);
  ASSERT_TRUE(ceiling.has_value()) << "Failed to locate user address-space ceiling";

  constexpr uintptr_t kAspaceBase = 0x200000;
  constexpr size_t kGrowsdownSize = size_t{1024} * 1024;
  constexpr size_t kTargetSize = 2 * kGrowsdownSize;
  constexpr int kGrandchildTimeoutMs = 5000;

  struct GrandchildOutcome {
    bool remap_failed;
    uintptr_t moved_addr;
    int remap_errno;
    int mprotect_ret;
    int mprotect_errno;
    int clone_errno;
    bool timed_out;
    bool read_ok;
    int grandchild_wstatus;
  };

  test_helper::ScopedPipe result_pipe;
  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.OnlyWaitForForkedChildren();

  // Exhaust the address space inside a helper child so the test runner's address space stays
  // untouched.
  helper.RunInForkedProcess([&] {
    result_pipe.ReadSide().reset();
    test_helper::ScopedPipe grandchild_pipe;

    // Anchor 0x200000 so no gap >= 2 MiB can exist below it on either Starnix or Linux.
    void* anchor = mmap(reinterpret_cast<void*>(kAspaceBase),  // NOLINT(performance-no-int-to-ptr)
                        page_size, PROT_NONE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED_NOREPLACE, -1, 0);
    ASSERT_TRUE(anchor != MAP_FAILED || errno == EEXIST) << strerror(errno);

    // Allocate a 1 MiB MAP_GROWSDOWN mapping immediately followed by a 1 MiB PROT_NONE blocker.
    void* reservation =
        mmap(nullptr, kTargetSize, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    ASSERT_NE(reservation, MAP_FAILED) << strerror(errno);
    void* growsdown = mmap(reservation, kGrowsdownSize, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS | MAP_GROWSDOWN | MAP_FIXED, -1, 0);
    ASSERT_EQ(growsdown, reservation) << strerror(errno);

    size_t chunk = kTargetSize;
    while (chunk <= *ceiling / 2) {
      chunk <<= 1U;
    }

    const int c2_read_fd = grandchild_pipe.ReadSide().get();
    const int c2_write_fd = grandchild_pipe.WriteSide().get();
    const int res_write_fd = result_pipe.WriteSide().get();

    // Exhaust all remaining gaps >= 2 MiB using halving PROT_NONE | MAP_NORESERVE chunks.
    for (; chunk >= kTargetSize; chunk >>= 1U) {
      while (mmap(nullptr, chunk, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0) !=
             MAP_FAILED) {
      }
    }

    // Fork grandchild via raw SYS_clone so all inherited mappings start Lazy without libc heap
    // allocations under an exhausted address space.
    const pid_t c2_pid =
        static_cast<pid_t>(syscall(SYS_clone, SIGCHLD, nullptr, nullptr, nullptr, 0));
    if (c2_pid == 0) {
      close(c2_read_fd);
      close(res_write_fd);

      GrandchildOutcome out{};
      void* moved = mremap(growsdown, kGrowsdownSize, kTargetSize, MREMAP_MAYMOVE);
      if (moved == MAP_FAILED) {
        out.remap_failed = true;
        out.remap_errno = errno;
      } else {
        out.remap_failed = false;
        out.moved_addr = reinterpret_cast<uintptr_t>(moved);
      }

      // Exercise mprotect(0, ..., PROT_GROWSDOWN) both to verify it fails promptly when mremap
      // fails and to catch an infinite loop if mremap regresses and returns NULL.
      if (out.remap_failed || out.moved_addr == 0) {
        out.mprotect_ret = mprotect(nullptr, page_size, PROT_READ | PROT_GROWSDOWN);
        out.mprotect_errno = (out.mprotect_ret == -1) ? errno : 0;
      }

      const bool ok =
          fxl::WriteFileDescriptor(c2_write_fd, reinterpret_cast<const char*>(&out), sizeof(out));
      close(c2_write_fd);
      _exit(ok ? 0 : 1);
    }

    close(c2_write_fd);
    GrandchildOutcome out{};
    if (c2_pid < 0) {
      out.clone_errno = errno;
    } else {
      struct pollfd pfd = {
          .fd = c2_read_fd,
          .events = POLLIN,
      };
      const int poll_ret = HANDLE_EINTR(poll(&pfd, 1, kGrandchildTimeoutMs));
      if (poll_ret == 0) {
        out.timed_out = true;
        kill(c2_pid, SIGKILL);
        int wstatus = 0;
        HANDLE_EINTR(waitpid(c2_pid, &wstatus, WNOHANG));
        out.grandchild_wstatus = wstatus;
      } else {
        if (poll_ret > 0) {
          GrandchildOutcome child_out{};
          if (fxl::ReadFileDescriptor(c2_read_fd, reinterpret_cast<char*>(&child_out),
                                      sizeof(child_out)) ==
              static_cast<ssize_t>(sizeof(child_out))) {
            out = child_out;
            out.read_ok = true;
          }
        }
        int wstatus = 0;
        HANDLE_EINTR(waitpid(c2_pid, &wstatus, 0));
        out.grandchild_wstatus = wstatus;
      }
    }
    close(c2_read_fd);

    const bool wrote =
        fxl::WriteFileDescriptor(res_write_fd, reinterpret_cast<const char*>(&out), sizeof(out));
    close(res_write_fd);
    _exit(wrote ? 0 : 1);
  });

  result_pipe.WriteSide().reset();
  ASSERT_TRUE(helper.WaitForChildren());

  GrandchildOutcome outcome{};
  ASSERT_EQ(fxl::ReadFileDescriptor(result_pipe.ReadSide().get(), reinterpret_cast<char*>(&outcome),
                                    sizeof(outcome)),
            static_cast<ssize_t>(sizeof(outcome)));
  ASSERT_EQ(outcome.clone_errno, 0) << "SYS_clone failed: " << strerror(outcome.clone_errno);
  ASSERT_FALSE(outcome.timed_out) << "grandchild hung in mremap/mprotect";
  ASSERT_TRUE(outcome.read_ok) << "failed to read outcome from grandchild, wstatus="
                               << outcome.grandchild_wstatus;
  ASSERT_TRUE(WIFEXITED(outcome.grandchild_wstatus))
      << "grandchild did not exit normally, wstatus=" << outcome.grandchild_wstatus;
  EXPECT_EQ(WEXITSTATUS(outcome.grandchild_wstatus), 0);

  EXPECT_TRUE(outcome.remap_failed)
      << "mremap unexpectedly succeeded with addr=0x" << std::hex << outcome.moved_addr << std::dec;
  EXPECT_EQ(outcome.remap_errno, ENOMEM) << strerror(outcome.remap_errno);
  if (outcome.remap_failed) {
    EXPECT_EQ(outcome.mprotect_ret, -1);
    EXPECT_THAT(outcome.mprotect_errno, testing::AnyOf(ENOMEM, EINVAL))
        << strerror(outcome.mprotect_errno);
  }
}

}  // namespace
