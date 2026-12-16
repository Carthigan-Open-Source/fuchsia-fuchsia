// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <algorithm>
#include <charconv>
#include <optional>
#include <string>
#include <string_view>
#include <system_error>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/bpf.h>
#include <linux/capability.h>

#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/proc_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#ifndef MLOCK_ONFAULT
#define MLOCK_ONFAULT 0x01
#endif

#ifndef MREMAP_DONTUNMAP
#define MREMAP_DONTUNMAP 4
#endif

#ifndef MCL_ONFAULT
#define MCL_ONFAULT 0x04
#endif

// Whether the container is configured to never populate memory on mlock().
#ifdef MLOCK_ALWAYS_ONFAULT
constexpr bool kMlockAlwaysOnFault = true;
#else
constexpr bool kMlockAlwaysOnFault = false;
#endif

// Creates a BPF ring buffer of `size` bytes. Returns an invalid fd on failure, with `errno` set.
static fbl::unique_fd CreateRingBuffer(size_t size) {
  // BPF_MAP_TYPE_RINGBUF, which the host sysroot's headers predate.
  constexpr uint32_t kBpfMapTypeRingbuf = 27;
  union bpf_attr attr = {};
  attr.map_type = kBpfMapTypeRingbuf;
  attr.max_entries = static_cast<uint32_t>(size);
  return fbl::unique_fd(static_cast<int>(syscall(SYS_bpf, BPF_MAP_CREATE, &attr, sizeof(attr))));
}

class MlockProcTest : public ProcTestBase {
 protected:
  // Returns the RSS in bytes of the mapping that contains `addr`, from /proc/self/smaps.
  std::optional<size_t> GetRss(const volatile void* addr) const {
    auto mapping = FindMemoryMappingExt(addr);
    if (!mapping) {
      return std::nullopt;
    }
    return mapping->rss * 1024;
  }

  // Reserves `[guard, mapping(initial_size), free(free_size), guard]` and maps `mapping` with
  // `prot`, `flags`, and `fd`, leaving `free_size` unmapped immediately after it for in-place
  // `mremap()` growth. Returns the start of `mapping` in `*start`.
  static fit::result<int, test_helper::ScopedMMap> MapWithFreeSpace(size_t initial_size,
                                                                    size_t free_size, int prot,
                                                                    int flags, int fd,
                                                                    uint8_t** start) {
    const size_t page_size = sysconf(_SC_PAGE_SIZE);
    const size_t total = page_size + initial_size + free_size + page_size;
    auto reservation = test_helper::ScopedMMap::MMapAnon(total, PROT_NONE);
    if (reservation.is_error()) {
      return reservation;
    }
    *start = reservation->as<uint8_t>() + page_size;
    if (munmap(*start, initial_size + free_size) != 0) {
      return fit::error(errno);
    }
    if (mmap(*start, initial_size, prot, flags | MAP_FIXED, fd, 0) == MAP_FAILED) {
      return fit::error(errno);
    }
    return reservation;
  }

  // Maps `size` bytes between two PROT_NONE guard pages so its /proc/self/smaps entry is not
  // merged with neighboring mappings. Returns the start of the mapping in `start`.
  static fit::result<int, test_helper::ScopedMMap> MapIsolated(size_t size, uint8_t** start,
                                                               int prot = PROT_READ | PROT_WRITE,
                                                               int flags = MAP_PRIVATE |
                                                                           MAP_ANONYMOUS,
                                                               int fd = -1) {
    return MapWithFreeSpace(size, 0, prot, flags, fd, start);
  }

  // Wraps `mremap(2)` in a `fit::result`, always passing a 5th argument when `MREMAP_FIXED` or
  // `MREMAP_DONTUNMAP` is set so glibc's variadic wrapper never reads an uninitialized argument.
  static fit::result<int, void*> Mremap(void* old_addr, size_t old_size, size_t new_size, int flags,
                                        void* new_addr = nullptr) {
    void* rv = (flags & (MREMAP_FIXED | MREMAP_DONTUNMAP))
                   ? mremap(old_addr, old_size, new_size, flags, new_addr)
                   : mremap(old_addr, old_size, new_size, flags);
    if (rv == MAP_FAILED) {
      return fit::error(errno);
    }
    return fit::ok(rv);
  }

  ::testing::AssertionResult ExpectMappingLocked(
      const volatile void* addr, bool expected_locked = true,
      std::optional<size_t> expected_size = std::nullopt) const {
    auto smap = FindMemoryMappingExt(addr);
    if (!smap.has_value()) {
      return ::testing::AssertionFailure() << "no mapping at " << addr;
    }
    if (expected_size.has_value() && smap->end - smap->start != *expected_size) {
      return ::testing::AssertionFailure() << "expected mapping size " << *expected_size << ", got "
                                           << (smap->end - smap->start) << " (" << *smap << ")";
    }
    if (smap->ContainsFlag("lo") != expected_locked) {
      return ::testing::AssertionFailure()
             << "expected VmFlags 'lo' " << (expected_locked ? "present" : "absent") << " ("
             << *smap << ")";
    }
    return ::testing::AssertionSuccess();
  }

  // Runs `fn(page_size, child_rlim)` in a forked child without `CAP_IPC_LOCK` after setting
  // `RLIMIT_MEMLOCK` to `initial_pages * page_size` (with `rlim_max` at least
  // `required_pages * page_size`), or skips if the parent cannot raise `rlim_max` that high.
  template <typename Fn>
  void RunWithoutCapIpcLock(size_t required_pages, size_t initial_pages, Fn&& fn) {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    struct rlimit rlim;
    ASSERT_THAT(getrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());
    if (rlim.rlim_max < required_pages * page_size &&
        !test_helper::HasCapabilityEffective(CAP_SYS_RESOURCE)) {
      GTEST_SKIP() << "RLIMIT_MEMLOCK max too small";
    }

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess(
        [page_size, required_pages, initial_pages, rlim, fn = std::forward<Fn>(fn)] {
          struct rlimit child_rlim = {
              .rlim_cur = initial_pages * page_size,
              .rlim_max = std::max<rlim_t>(rlim.rlim_max, required_pages * page_size),
          };
          ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &child_rlim), SyscallSucceeds());
          test_helper::UnsetCapabilityEffective(CAP_IPC_LOCK);
          ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_IPC_LOCK));

          fn(page_size, child_rlim);
        });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  std::optional<size_t> GetVmLckInKb() const { return GetStatusFieldInKb("VmLck"); }
};

TEST_F(MlockProcTest, UnalignedAddress) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto mapping = test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  auto mapped_page = mapping->as<uint8_t>();
  ASSERT_EQ(mlock(mapped_page + 10, page_size - 10), 0) << strerror(errno);

  auto smap = FindMemoryMappingExt(mapping->mapping());
  ASSERT_NE(smap, std::nullopt);
  ASSERT_TRUE(smap->ContainsFlag("lo")) << *smap;
}

TEST_F(MlockProcTest, UnlignedLength) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto mapping = test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  ASSERT_EQ(mlock(mapping->mapping(), page_size - 10), 0) << strerror(errno);

  auto smap = FindMemoryMappingExt(mapping->mapping());
  ASSERT_NE(smap, std::nullopt);
  ASSERT_TRUE(smap->ContainsFlag("lo")) << *smap;
}

TEST_F(MlockProcTest, RoundingIsCorrect) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto mapping = test_helper::ScopedMMap::MMapAnon(page_size * 2, PROT_READ);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  // Ask to lock two bytes, starting one byte before the page boundary. This should produce a 2-page
  // lock.
  auto midpoint = mapping->as<uint8_t>() + page_size;
  ASSERT_EQ(mlock(midpoint - 1, 2), 0) << strerror(errno);

  auto smap = FindMemoryMappingExt(mapping->mapping());
  ASSERT_NE(smap, std::nullopt);
  ASSERT_EQ(smap->start, mapping->address());
  ASSERT_EQ(smap->end, mapping->address() + (2 * page_size));
  ASSERT_TRUE(smap->ContainsFlag("lo")) << *smap;
}

TEST_F(MlockProcTest, ZeroLengthAligned) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  uint8_t* start;
  auto mapping = MapIsolated(page_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  // With a page-aligned address and length 0, the rounded range is empty, so mlock() and mlock2()
  // succeed as a no-op without locking or populating the mapping, even on PROT_NONE or unmapped
  // addresses.
  EXPECT_THAT(mlock(start, 0), SyscallSucceeds());
  EXPECT_THAT(syscall(SYS_mlock2, start, 0, MLOCK_ONFAULT), SyscallSucceeds());
  auto smap = FindMemoryMappingExt(start);
  ASSERT_TRUE(smap.has_value());
  EXPECT_FALSE(smap->ContainsFlag("lo")) << *smap;
  EXPECT_EQ(GetRss(start), 0u);

  void* guard_page = mapping->mapping();
  EXPECT_THAT(mlock(guard_page, 0), SyscallSucceeds());
  auto guard_smap = FindMemoryMappingExt(guard_page);
  ASSERT_TRUE(guard_smap.has_value());
  EXPECT_FALSE(guard_smap->ContainsFlag("lo")) << *guard_smap;

  EXPECT_THAT(mlock(nullptr, 0), SyscallSucceeds());
  EXPECT_THAT(munlock(nullptr, 0), SyscallSucceeds());
}

TEST_F(MlockProcTest, ZeroLengthUnaligned) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  uint8_t* start;
  auto mapping = MapIsolated(page_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  // With an unaligned address and length 0, rounding start down and end up produces a single-page
  // range, so mlock() locks that page. munlock(..., 0) on the page-aligned start is a no-op,
  // whereas munlock(..., 0) on the unaligned address unlocks the page.
  ASSERT_THAT(mlock(start + 10, 0), SyscallSucceeds());
  auto smap = FindMemoryMappingExt(start);
  ASSERT_TRUE(smap.has_value());
  EXPECT_TRUE(smap->ContainsFlag("lo")) << *smap;

  ASSERT_THAT(munlock(start, 0), SyscallSucceeds());
  smap = FindMemoryMappingExt(start);
  ASSERT_TRUE(smap.has_value());
  EXPECT_TRUE(smap->ContainsFlag("lo")) << *smap;

  ASSERT_THAT(munlock(start + 10, 0), SyscallSucceeds());
  smap = FindMemoryMappingExt(start);
  ASSERT_TRUE(smap.has_value());
  EXPECT_FALSE(smap->ContainsFlag("lo")) << *smap;

  EXPECT_THAT(mlock(reinterpret_cast<void*>(10), 0), SyscallFailsWithErrno(ENOMEM));
  EXPECT_THAT(munlock(reinterpret_cast<void*>(10), 0), SyscallFailsWithErrno(ENOMEM));
}

TEST_F(MlockProcTest, ZeroLengthRlimitMemlockZeroWithoutCapIpcLock) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  uint8_t* start;
  auto mapping = MapIsolated(page_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  // When RLIMIT_MEMLOCK is 0 and the caller lacks CAP_IPC_LOCK, mlock() and mlock2() fail with
  // EPERM even on empty ranges, whereas munlock() still succeeds.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([start] {
    test_helper::UnsetCapabilityEffective(CAP_IPC_LOCK);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_IPC_LOCK));
    struct rlimit rlim = {.rlim_cur = 0, .rlim_max = 0};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());

    EXPECT_THAT(mlock(start, 0), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(syscall(SYS_mlock2, start, 0, MLOCK_ONFAULT), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(mlock(nullptr, 0), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(mlock(reinterpret_cast<void*>(10), 0), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(munlock(nullptr, 0), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MlockProcTest, ZeroLengthRlimitMemlockZeroWithCapIpcLock) {
  if (!test_helper::HasCapabilityEffective(CAP_IPC_LOCK)) {
    GTEST_SKIP() << "Requires CAP_IPC_LOCK";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  uint8_t* start;
  auto mapping = MapIsolated(page_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this, start] {
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_IPC_LOCK));
    struct rlimit rlim = {.rlim_cur = 0, .rlim_max = 0};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());

    EXPECT_THAT(mlock(start, 0), SyscallSucceeds());
    EXPECT_THAT(syscall(SYS_mlock2, start, 0, MLOCK_ONFAULT), SyscallSucceeds());
    EXPECT_THAT(mlock(nullptr, 0), SyscallSucceeds());
    auto smap = FindMemoryMappingExt(start);
    ASSERT_TRUE(smap.has_value());
    EXPECT_FALSE(smap->ContainsFlag("lo")) << *smap;
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MlockProcTest, ZeroLengthExceedingRlimitMemlock) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  struct rlimit rlim;
  ASSERT_THAT(getrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());
  if (rlim.rlim_max < (2 * page_size) && !test_helper::HasCapabilityEffective(CAP_SYS_RESOURCE)) {
    GTEST_SKIP() << "RLIMIT_MEMLOCK max too small to lock two pages";
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([page_size, rlim] {
    if (rlim.rlim_cur < (2 * page_size)) {
      struct rlimit raised = {
          .rlim_cur = 2 * page_size,
          .rlim_max = std::max<rlim_t>(rlim.rlim_max, 2 * page_size),
      };
      ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &raised), SyscallSucceeds());
    }

    test_helper::UnsetCapabilityEffective(CAP_IPC_LOCK);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_IPC_LOCK));

    uint8_t* start;
    auto mapping = MapIsolated(3 * page_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());

    ASSERT_THAT(mlock(start, 2 * page_size), SyscallSucceeds());

    struct rlimit lowered = {.rlim_cur = page_size, .rlim_max = page_size};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &lowered), SyscallSucceeds());

    EXPECT_THAT(mlock(start + (2 * page_size), 0), SyscallFailsWithErrno(ENOMEM));
    EXPECT_THAT(syscall(SYS_mlock2, start + (2 * page_size), 0, MLOCK_ONFAULT),
                SyscallFailsWithErrno(ENOMEM));
    EXPECT_THAT(mlock(nullptr, 0), SyscallFailsWithErrno(ENOMEM));
    EXPECT_THAT(munlock(start + (2 * page_size), 0), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MlockProcTest, SplitMapping) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto mapping = test_helper::ScopedMMap::MMapAnon(page_size * 3, PROT_READ);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  auto first_addr = mapping->address();
  auto second_page = mapping->at(page_size);
  auto second_addr = first_addr + page_size;
  auto third_addr = second_addr + page_size;

  // Lock the middle page of the mapping.
  ASSERT_EQ(mlock(second_page, page_size), 0) << strerror(errno);

  auto first_mapping = FindMemoryMappingExt(first_addr);
  ASSERT_NE(first_mapping, std::nullopt);
  ASSERT_EQ(first_mapping->start, first_addr) << *first_mapping;
  ASSERT_EQ(first_mapping->end, second_addr) << *first_mapping;
  ASSERT_FALSE(first_mapping->ContainsFlag("lo")) << *first_mapping;

  auto second_mapping = FindMemoryMappingExt(second_addr);
  ASSERT_NE(second_mapping, std::nullopt);
  ASSERT_EQ(second_mapping->start, second_addr) << *second_mapping;
  ASSERT_EQ(second_mapping->end, third_addr) << *second_mapping;
  ASSERT_TRUE(second_mapping->ContainsFlag("lo")) << *second_mapping;

  auto third_mapping = FindMemoryMappingExt(third_addr);
  ASSERT_NE(third_mapping, std::nullopt);
  ASSERT_EQ(third_mapping->start, third_addr) << *third_mapping;
  ASSERT_EQ(third_mapping->end, third_addr + page_size) << *third_mapping;
  ASSERT_FALSE(third_mapping->ContainsFlag("lo")) << *third_mapping;
}

TEST_F(MlockProcTest, MlockOnePageIncreasesVmLck) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 2 * page_size;

  // Map 2 private-anonymous pages.
  auto mapping = test_helper::ScopedMMap::MMapAnon(map_size);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  // Touch them to ensure non-zero number of committed bytes.
  mapping->as<volatile char>()[0] = 'a';
  mapping->as<volatile char>()[page_size] = 'a';

  // Record the `VmLck` value.
  auto vmlck_before = GetVmLckInKb();
  ASSERT_NE(vmlck_before, std::nullopt);

  // Test that locking any of the two pages results in the increase of VmLck by one page
  for (size_t i = 0; i < 2; i++) {
    // Lock one page.
    ASSERT_EQ(mlock(mapping->at(i * page_size), page_size), 0) << strerror(errno);

    // Record the `VmLck` value again.
    auto vmlck_after = GetVmLckInKb();
    ASSERT_NE(vmlck_after, std::nullopt);

    // Check that the new value is greater than the base one by exactly one page.
    EXPECT_GT(*vmlck_after, *vmlck_before);
    EXPECT_EQ(*vmlck_after - *vmlck_before, page_size / 1024);

    ASSERT_EQ(munlock(mapping->at(i * page_size), page_size), 0) << strerror(errno);
  }
}

TEST_F(MlockProcTest, SmapsLockedIsPssOfLockedMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 4 * page_size;

  // Private anonymous memory.
  uint8_t* locked;
  auto locked_mapping = MapIsolated(map_size, &locked);
  ASSERT_THAT(locked_mapping, SyscallResultIsOk());
  uint8_t* unlocked;
  auto unlocked_mapping = MapIsolated(map_size, &unlocked);
  ASSERT_THAT(unlocked_mapping, SyscallResultIsOk());
  memset(locked, 1, map_size);
  memset(unlocked, 1, map_size);
  ASSERT_THAT(mlock(locked, map_size), SyscallSucceeds());

  // Each entry is read at once, as the PSS changes as other processes map or unmap the memory.
  auto smap = FindMemoryMappingExt(locked);
  ASSERT_NE(smap, std::nullopt);
  EXPECT_GT(smap->locked, 0u) << *smap;
  EXPECT_EQ(smap->locked, smap->pss) << *smap;
  smap = FindMemoryMappingExt(unlocked);
  ASSERT_NE(smap, std::nullopt);
  EXPECT_EQ(smap->locked, 0u) << *smap;

  // Shared memory that is also mapped in another process, so that its PSS is lower than its RSS.
  auto shared = test_helper::ScopedMMap::MMap(nullptr, map_size, PROT_READ | PROT_WRITE,
                                              MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  ASSERT_THAT(shared, SyscallResultIsOk());
  memset(shared->mapping(), 1, map_size);
  test_helper::ForkHelper helper;
  // If the test fails early, kill the child rather than waiting for it forever.
  helper.KillChildrenOnDestroy();
  // Declared after `helper`, so that an early return closes the pipes before `helper` waits for
  // the child.
  test_helper::ScopedPipe child_pipe;
  ASSERT_TRUE(child_pipe.ReadSide().is_valid() && child_pipe.WriteSide().is_valid());
  test_helper::ScopedPipe ready_pipe;
  ASSERT_TRUE(ready_pipe.ReadSide().is_valid() && ready_pipe.WriteSide().is_valid());
  helper.RunInForkedProcess([&child_pipe, &ready_pipe, &shared, map_size, page_size] {
    child_pipe.WriteSide().reset();
    ready_pipe.ReadSide().reset();
    // The child doesn't map the shared memory until it accesses it.
    auto bytes = static_cast<volatile uint8_t*>(shared->mapping());
    for (size_t offset = 0; offset < map_size; offset += page_size) {
      EXPECT_EQ(bytes[offset], 1);
    }
    char c = 0;
    EXPECT_EQ(write(ready_pipe.WriteSide().get(), &c, 1), 1);
    ready_pipe.WriteSide().reset();
    // Keep the shared memory mapped until the parent closes the pipe.
    EXPECT_EQ(read(child_pipe.ReadSide().get(), &c, 1), 0);
  });
  child_pipe.ReadSide().reset();
  ready_pipe.WriteSide().reset();
  char c;
  ASSERT_EQ(read(ready_pipe.ReadSide().get(), &c, 1), 1);

  ASSERT_THAT(mlock(shared->mapping(), map_size), SyscallSucceeds());
  smap = FindMemoryMappingExt(shared->mapping());
  ASSERT_NE(smap, std::nullopt);
  EXPECT_LT(smap->pss, smap->rss) << *smap;
  EXPECT_GT(smap->locked, 0u) << *smap;
  EXPECT_EQ(smap->locked, smap->pss) << *smap;

  child_pipe.WriteSide().reset();
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MlockProcTest, VmLckCountsNonResidentLockedPages) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 4 * page_size;
  uint8_t* start;
  auto mapping = MapIsolated(map_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  auto vmlck_before = GetVmLckInKb();
  ASSERT_NE(vmlck_before, std::nullopt);

  // Pages locked with MLOCK_ONFAULT are not populated, but they still count in VmLck.
  ASSERT_THAT(syscall(SYS_mlock2, start, map_size, MLOCK_ONFAULT), SyscallSucceeds());
  ASSERT_EQ(GetRss(start), 0u);
  auto vmlck_after = GetVmLckInKb();
  ASSERT_NE(vmlck_after, std::nullopt);
  EXPECT_EQ(*vmlck_after - *vmlck_before, map_size / 1024);

  ASSERT_THAT(munlock(start, map_size), SyscallSucceeds());
  auto vmlck_unlocked = GetVmLckInKb();
  ASSERT_NE(vmlck_unlocked, std::nullopt);
  EXPECT_EQ(*vmlck_unlocked, *vmlck_before);
}

TEST_F(MlockProcTest, MlockPrefaultsPrivateAnonymousMemory) {
  if (kMlockAlwaysOnFault) {
    GTEST_SKIP() << "mlock() does not populate memory in this configuration";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 4 * page_size;
  uint8_t* start;
  auto mapping = MapIsolated(map_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  ASSERT_EQ(GetRss(start), 0u);

  ASSERT_THAT(mlock(start, map_size), SyscallSucceeds());
  EXPECT_EQ(GetRss(start), map_size);
}

TEST_F(MlockProcTest, MlockOnFaultDoesNotPrefault) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 4 * page_size;
  uint8_t* start;
  auto mapping = MapIsolated(map_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  ASSERT_THAT(syscall(SYS_mlock2, start, map_size, MLOCK_ONFAULT), SyscallSucceeds());
  EXPECT_EQ(GetRss(start), 0u);
}

TEST_F(MlockProcTest, MlockAfterMlockOnFaultPrefaults) {
  if (kMlockAlwaysOnFault) {
    GTEST_SKIP() << "mlock() does not populate memory in this configuration";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 2 * page_size;
  uint8_t* start;
  auto mapping = MapIsolated(map_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  ASSERT_THAT(syscall(SYS_mlock2, start, map_size, MLOCK_ONFAULT), SyscallSucceeds());
  ASSERT_EQ(GetRss(start), 0u);

  // Locking the already locked range again without MLOCK_ONFAULT populates it.
  ASSERT_THAT(mlock(start, map_size), SyscallSucceeds());
  EXPECT_EQ(GetRss(start), map_size);
}

TEST_F(MlockProcTest, MlockPrefaultsOnlyWritablePrivateAnonymousMappings) {
  if (kMlockAlwaysOnFault) {
    GTEST_SKIP() << "mlock() does not populate memory in this configuration";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 3 * page_size;
  uint8_t* start;
  auto mapping = MapIsolated(map_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uint8_t* read_only_page = start + 2 * page_size;
  ASSERT_THAT(mprotect(read_only_page, page_size, PROT_READ), SyscallSucceeds());

  ASSERT_THAT(mlock(start, map_size), SyscallSucceeds());
  // Writable pages get their own memory, read-only ones are backed by the shared zero page,
  // which is not accounted in RSS.
  EXPECT_EQ(GetRss(start), 2 * page_size);
  EXPECT_EQ(GetRss(read_only_page), 0u);
}

TEST_F(MlockProcTest, MlockAfterForkCopiesPrivatePages) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t map_size = 2 * page_size;
  uint8_t* start;
  auto mapping = MapIsolated(map_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  auto base = reinterpret_cast<volatile char*>(start);
  base[0] = 'a';
  base[page_size] = 'a';

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(mlock(start, map_size), SyscallSucceeds());
    if (!kMlockAlwaysOnFault) {
      EXPECT_EQ(GetRss(start), map_size);
    }
    // Populating the copy-on-write pages preserves their contents...
    EXPECT_EQ(base[0], 'a');
    EXPECT_EQ(base[page_size], 'a');
    base[0] = 'b';
    EXPECT_EQ(base[0], 'b');
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // ...and does not affect the parent.
  EXPECT_EQ(base[0], 'a');
  EXPECT_EQ(base[page_size], 'a');
}

TEST_F(MlockProcTest, MlockStopsPopulatingAtProtNoneMapping) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  uint8_t* start;
  auto mapping = MapIsolated(3 * page_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  uint8_t* prot_none_page = start + page_size;
  uint8_t* last_page = start + 2 * page_size;
  ASSERT_THAT(mprotect(prot_none_page, page_size, PROT_NONE), SyscallSucceeds());

  EXPECT_THAT(mlock(start, 3 * page_size), SyscallFailsWithErrno(ENOMEM));

  // The whole range is locked, but only the pages before the PROT_NONE mapping are populated.
  for (uint8_t* page : {start, prot_none_page, last_page}) {
    auto smap = FindMemoryMappingExt(page);
    ASSERT_NE(smap, std::nullopt);
    EXPECT_TRUE(smap->ContainsFlag("lo")) << *smap;
  }
  if (!kMlockAlwaysOnFault) {
    EXPECT_EQ(GetRss(start), page_size);
  }
  EXPECT_EQ(GetRss(last_page), 0u);
}

// Tests for mlockall() and munlockall(). Each test runs in a child process, so that the locks and
// the mlockall() mode don't leak into the test process.
class MlockallTest : public MlockProcTest {
 protected:
  static void RunInChild(fit::function<void()> action) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess(std::move(action));
    ASSERT_TRUE(helper.WaitForChildren());
  }

  // Returns whether a child process will be able to lock its whole address space, after raising
  // its RLIMIT_MEMLOCK soft limit with `AllowLockingAllMemory()`.
  static bool CanLockAllMemory() {
    if (test_helper::HasCapability(CAP_IPC_LOCK)) {
      return true;
    }
    struct rlimit limit;
    SAFE_SYSCALL(getrlimit(RLIMIT_MEMLOCK, &limit));
    return limit.rlim_max == RLIM_INFINITY;
  }

  static void AllowLockingAllMemory() {
    struct rlimit limit;
    SAFE_SYSCALL(getrlimit(RLIMIT_MEMLOCK, &limit));
    limit.rlim_cur = limit.rlim_max;
    SAFE_SYSCALL(setrlimit(RLIMIT_MEMLOCK, &limit));
  }

  // Returns whether `DropIpcLockWithMemlockLimit()` can set any soft limit.
  static bool CanSetAnyMemlockLimit() {
    struct rlimit limit;
    SAFE_SYSCALL(getrlimit(RLIMIT_MEMLOCK, &limit));
    return limit.rlim_max == RLIM_INFINITY || test_helper::HasCapability(CAP_SYS_RESOURCE);
  }

  // Makes the calling process subject to RLIMIT_MEMLOCK, with a soft limit of `soft_limit`.
  static void DropIpcLockWithMemlockLimit(rlim_t soft_limit) {
    if (test_helper::HasCapability(CAP_IPC_LOCK)) {
      test_helper::UnsetCapability(CAP_IPC_LOCK);
    }
    struct rlimit limit;
    SAFE_SYSCALL(getrlimit(RLIMIT_MEMLOCK, &limit));
    limit.rlim_cur = soft_limit;
    if (limit.rlim_max != RLIM_INFINITY && limit.rlim_max < soft_limit) {
      // Requires CAP_SYS_RESOURCE.
      limit.rlim_max = soft_limit;
    }
    SAFE_SYSCALL(setrlimit(RLIMIT_MEMLOCK, &limit));
  }

  // Reads `VmSize` (in bytes) from `status_path` into a caller-provided buffer without heap
  // allocations, so reading it cannot grow or trim the heap and change `VmSize` before a
  // subsequent `mlockall()` call.
  static std::optional<size_t> ReadVmSizeBytes(const char* status_path, char* buf,
                                               size_t buf_size) {
    fbl::unique_fd fd(HANDLE_EINTR(open(status_path, O_RDONLY)));
    if (!fd.is_valid()) {
      ADD_FAILURE() << "failed to open " << status_path << ": " << strerror(errno);
      return std::nullopt;
    }
    size_t total = 0;
    while (total < buf_size) {
      ssize_t n = HANDLE_EINTR(read(fd.get(), buf + total, buf_size - total));
      if (n < 0) {
        ADD_FAILURE() << "failed to read " << status_path << ": " << strerror(errno);
        return std::nullopt;
      }
      if (n == 0) {
        break;
      }
      total += static_cast<size_t>(n);
    }
    if (total == buf_size) {
      ADD_FAILURE() << status_path << " exceeded fixed read buffer";
      return std::nullopt;
    }
    std::string_view contents(buf, total);
    constexpr std::string_view kPrefix = "VmSize:";
    while (!contents.empty()) {
      size_t newline = contents.find('\n');
      std::string_view line = contents.substr(0, newline);
      contents =
          (newline == std::string_view::npos) ? std::string_view{} : contents.substr(newline + 1);
      if (!line.starts_with(kPrefix)) {
        continue;
      }
      line.remove_prefix(kPrefix.size());
      while (!line.empty() && (line.front() == ' ' || line.front() == '\t')) {
        line.remove_prefix(1);
      }
      size_t kb = 0;
      auto [ptr, ec] = std::from_chars(line.data(), line.data() + line.size(), kb);
      if (ec != std::errc{}) {
        return std::nullopt;
      }
      std::string_view suffix(ptr, static_cast<size_t>((line.data() + line.size()) - ptr));
      while (!suffix.empty() && (suffix.front() == ' ' || suffix.front() == '\t')) {
        suffix.remove_prefix(1);
      }
      if (suffix != "kB") {
        return std::nullopt;
      }
      return kb * 1024;
    }
    return std::nullopt;
  }

  // Returns the first mapping in /proc/self/smaps whose locked state is `locked`, ignoring the
  // mappings that are never locked: the special mappings provided by the kernel ("[vdso]",
  // "[vvar]", ...) and, on Linux, droppable mappings ("dp" in VmFlags).
  std::optional<test_helper::MemoryMappingExt> FindMapping(bool locked) {
    std::string smaps;
    if (!files::ReadFileToString(proc_path() + "/self/smaps", &smaps)) {
      ADD_FAILURE() << "failed to read smaps";
      return std::nullopt;
    }
    return FindMappingIn(smaps, locked);
  }

  static std::optional<test_helper::MemoryMappingExt> FindMappingIn(std::string_view smaps,
                                                                    bool locked) {
    return test_helper::find_memory_mapping_ext(
        [locked](const test_helper::MemoryMappingExt& mapping) {
          return !mapping.pathname.starts_with("[v") && !mapping.ContainsFlag("dp") &&
                 mapping.ContainsFlag("lo") == locked;
        },
        smaps);
  }
};

TEST_F(MlockallTest, InvalidFlags) {
  RunInChild([] {
    EXPECT_THAT(mlockall(0), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(mlockall(MCL_ONFAULT), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(mlockall(MCL_CURRENT | 0x8), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(mlockall(~(MCL_CURRENT | MCL_FUTURE)), SyscallFailsWithErrno(EINVAL));
    // Invalid flags are reported before a missing permission.
    DropIpcLockWithMemlockLimit(0);
    EXPECT_THAT(mlockall(0), SyscallFailsWithErrno(EINVAL));
  });
}

TEST_F(MlockallTest, UpperFlagBitsAreIgnored) {
#if !defined(__LP64__)
  GTEST_SKIP() << "Syscall arguments are 32-bit";
#else
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([] {
    AllowLockingAllMemory();
    // The flags argument is an int.
    EXPECT_THAT(syscall(SYS_mlockall, (1UL << 32) | MCL_CURRENT), SyscallSucceeds());
  });
#endif
}

TEST_F(MlockallTest, ZeroRlimitFailsWithEperm) {
  RunInChild([] {
    DropIpcLockWithMemlockLimit(0);
    for (int flags : {MCL_CURRENT, MCL_CURRENT | MCL_ONFAULT}) {
      EXPECT_THAT(mlockall(flags), SyscallFailsWithErrno(EPERM)) << "flags: " << flags;
    }
    // munlockall() always succeeds.
    EXPECT_THAT(munlockall(), SyscallSucceeds());
  });
}

TEST_F(MlockallTest, CapIpcLockBypassesRlimit) {
  if (!test_helper::HasCapability(CAP_IPC_LOCK)) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Missing CAP_IPC_LOCK on Starnix";
    GTEST_SKIP() << "Requires CAP_IPC_LOCK";
  }
  RunInChild([this] {
    struct rlimit limit = {0, 0};
    SAFE_SYSCALL(setrlimit(RLIMIT_MEMLOCK, &limit));
    ASSERT_THAT(mlockall(MCL_CURRENT), SyscallSucceeds());
    auto vmlck = GetStatusFieldInKb("VmLck");
    ASSERT_NE(vmlck, std::nullopt);
    EXPECT_GT(*vmlck, 0u);
  });
}

TEST_F(MlockallTest, CurrentChecksTheWholeAddressSpaceAgainstRlimit) {
  if (!CanSetAnyMemlockLimit()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Can't raise RLIMIT_MEMLOCK to the size of the address space on Starnix";
    GTEST_SKIP() << "Can't raise RLIMIT_MEMLOCK to the size of the address space";
  }
  RunInChild([this] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    // PROT_NONE reservations count, as they are part of VmSize.
    auto reservation = test_helper::ScopedMMap::MMapAnon(64 * page_size, PROT_NONE);
    ASSERT_THAT(reservation, SyscallResultIsOk());

    // A non-zero limit lower than a page is not enough.
    DropIpcLockWithMemlockLimit(7);
    EXPECT_THAT(mlockall(MCL_CURRENT), SyscallFailsWithErrno(ENOMEM));

    // Allocate the status path and read buffer beforehand so reading /proc/self/status neither
    // grows nor trims the heap between reporting VmSize and calling mlockall().
    const std::string status_path = proc_path() + "/self/status";
    const size_t status_buf_size = 4 * page_size;
    auto status_buf = test_helper::ScopedMMap::MMapAnon(status_buf_size);
    ASSERT_THAT(status_buf, SyscallResultIsOk());

    auto vm_size = ReadVmSizeBytes(status_path.c_str(), status_buf->as<char>(), status_buf_size);
    ASSERT_NE(vm_size, std::nullopt);
    DropIpcLockWithMemlockLimit(*vm_size - page_size);
    // Call mlockall() before constructing any gMock matcher so heap allocations cannot change
    // VmSize between ReadVmSizeBytes() and mlockall().
    int rv = mlockall(MCL_CURRENT);
    int err = errno;
    EXPECT_EQ(rv, -1);
    EXPECT_EQ(err, ENOMEM) << strerror(err);

    // The failed calls changed nothing.
    EXPECT_EQ(FindMapping(/*locked=*/true), std::nullopt);

    // Locking the whole address space succeeds with a limit of exactly VmSize.
    vm_size = ReadVmSizeBytes(status_path.c_str(), status_buf->as<char>(), status_buf_size);
    ASSERT_NE(vm_size, std::nullopt);
    DropIpcLockWithMemlockLimit(*vm_size);
    rv = mlockall(MCL_CURRENT);
    err = errno;
    EXPECT_EQ(rv, 0) << strerror(err);
  });
}

TEST_F(MlockallTest, CurrentLocksAllMappings) {
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([this] {
    AllowLockingAllMemory();
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    const size_t map_size = 4 * page_size;

    uint8_t* anon;
    auto anon_mapping = MapIsolated(map_size, &anon);
    ASSERT_THAT(anon_mapping, SyscallResultIsOk());
    uint8_t* prot_none = reinterpret_cast<uint8_t*>(anon_mapping->mapping());

    test_helper::ScopedTempFD file;
    ASSERT_TRUE(file);
    std::string contents(map_size, 'f');
    ASSERT_THAT(write(file.fd(), contents.data(), map_size), SyscallSucceedsWithValue(map_size));
    auto shared_file = test_helper::ScopedMMap::MMap(nullptr, map_size, PROT_READ | PROT_WRITE,
                                                     MAP_SHARED, file.fd(), 0);
    ASSERT_THAT(shared_file, SyscallResultIsOk());
    auto private_file =
        test_helper::ScopedMMap::MMap(nullptr, map_size, PROT_READ, MAP_PRIVATE, file.fd(), 0);
    ASSERT_THAT(private_file, SyscallResultIsOk());

    auto vmlck_before = GetStatusFieldInKb("VmLck");
    ASSERT_EQ(vmlck_before, 0u);

    // Read /proc/self/smaps into a buffer allocated beforehand, so that reading it doesn't allocate
    // new, unlocked memory.
    const size_t buffer_size = 4 * 1024 * 1024;
    auto buffer = test_helper::ScopedMMap::MMapAnon(buffer_size);
    ASSERT_THAT(buffer, SyscallResultIsOk());
    fbl::unique_fd smaps_fd(open((proc_path() + "/self/smaps").c_str(), O_RDONLY));
    ASSERT_TRUE(smaps_fd.is_valid());

    const int rv = mlockall(MCL_CURRENT);
    const int err = errno;
    ASSERT_EQ(rv, 0) << strerror(err);

    char* smaps = static_cast<char*>(buffer->mapping());
    size_t smaps_size = 0;
    ssize_t bytes_read;
    while ((bytes_read = HANDLE_EINTR(
                read(smaps_fd.get(), smaps + smaps_size, buffer_size - smaps_size))) > 0) {
      smaps_size += static_cast<size_t>(bytes_read);
    }
    ASSERT_EQ(bytes_read, 0) << strerror(errno);
    ASSERT_GT(smaps_size, 0u);
    ASSERT_LT(smaps_size, buffer_size);
    auto unlocked = FindMappingIn(std::string_view(smaps, smaps_size), /*locked=*/false);
    EXPECT_EQ(unlocked, std::nullopt) << *unlocked;

    for (const volatile void* addr : {static_cast<void*>(anon), static_cast<void*>(prot_none),
                                      shared_file->mapping(), private_file->mapping()}) {
      EXPECT_TRUE(ExpectMappingLocked(addr)) << addr;
    }

    // The special mappings provided by the kernel are not locked.
    auto vdso = getauxval(AT_SYSINFO_EHDR);
    if (vdso) {
      EXPECT_TRUE(ExpectMappingLocked(reinterpret_cast<void*>(vdso), /*expected_locked=*/false));
    }

    auto vmlck_after = GetStatusFieldInKb("VmLck");
    ASSERT_NE(vmlck_after, std::nullopt);
    EXPECT_GE(*vmlck_after * 1024, 3 * map_size + 2 * page_size);

    if (!kMlockAlwaysOnFault) {
      // Writable private memory is populated, PROT_NONE memory is not.
      EXPECT_EQ(GetRss(anon), map_size);
      EXPECT_EQ(GetRss(prot_none), 0u);
    }
  });
}

TEST_F(MlockallTest, CurrentLocksFileMappingsPastEndOfFile) {
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([this] {
    AllowLockingAllMemory();
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    test_helper::ScopedTempFD file;
    ASSERT_TRUE(file);
    const size_t file_size = 2 * page_size;
    std::string contents(file_size, 'f');
    ASSERT_THAT(write(file.fd(), contents.data(), file_size), SyscallSucceedsWithValue(file_size));

    // A two-page file, mapped as four pages, with read-only shared/private and writable private
    // mappings (an untouched writable private mapping exercises pre-lock copy-on-write promotion,
    // and a CoW-modified one exercises clamped COMMIT population on a past-EOF file).
    std::vector<test_helper::ScopedMMap> ro_mappings;
    for (int sharing : {MAP_SHARED, MAP_PRIVATE}) {
      auto mapping =
          test_helper::ScopedMMap::MMap(nullptr, 4 * page_size, PROT_READ, sharing, file.fd(), 0);
      ASSERT_THAT(mapping, SyscallResultIsOk());
      ro_mappings.push_back(std::move(*mapping));
    }
    auto untouched_rw_private = test_helper::ScopedMMap::MMap(
        nullptr, 4 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, file.fd(), 0);
    ASSERT_THAT(untouched_rw_private, SyscallResultIsOk());
    auto rw_private = test_helper::ScopedMMap::MMap(nullptr, 4 * page_size, PROT_READ | PROT_WRITE,
                                                    MAP_PRIVATE, file.fd(), 0);
    ASSERT_THAT(rw_private, SyscallResultIsOk());
    // Write to the first page so the mapping becomes CoW-modified (selecting COMMIT) while the
    // second in-bounds page remains unpopulated until mlockall().
    static_cast<volatile char*>(rw_private->mapping())[0] = 'w';

    // A 0-byte file, mapped as two pages.
    test_helper::ScopedTempFD empty_file;
    ASSERT_TRUE(empty_file);
    auto empty_mapping = test_helper::ScopedMMap::MMap(nullptr, 2 * page_size, PROT_READ,
                                                       MAP_PRIVATE, empty_file.fd(), 0);
    ASSERT_THAT(empty_mapping, SyscallResultIsOk());

    // The pages past the end of the file can't be populated, but the mappings are locked and the
    // valid pages before EOF are populated.
    ASSERT_THAT(mlockall(MCL_CURRENT), SyscallSucceeds());
    EXPECT_TRUE(ExpectMappingLocked(untouched_rw_private->mapping()));
    EXPECT_EQ(static_cast<volatile char*>(untouched_rw_private->mapping())[0], 'f');
    EXPECT_TRUE(ExpectMappingLocked(rw_private->mapping()));
    if (!kMlockAlwaysOnFault) {
      EXPECT_EQ(GetRss(rw_private->mapping()), file_size);
    }
    EXPECT_EQ(static_cast<volatile char*>(rw_private->mapping())[0], 'w');
    EXPECT_EQ(static_cast<volatile char*>(rw_private->mapping())[page_size], 'f');
    for (const auto& mapping : ro_mappings) {
      EXPECT_TRUE(ExpectMappingLocked(mapping.mapping()));
      EXPECT_EQ(static_cast<volatile char*>(mapping.mapping())[0], 'f');
    }
    EXPECT_TRUE(ExpectMappingLocked(empty_mapping->mapping()));
  });
}

TEST_F(MlockallTest, CurrentOnFaultDoesNotPopulate) {
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([this] {
    AllowLockingAllMemory();
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    const size_t map_size = 4 * page_size;
    uint8_t* start;
    auto mapping = MapIsolated(map_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());

    ASSERT_THAT(mlockall(MCL_CURRENT | MCL_ONFAULT), SyscallSucceeds());
    EXPECT_TRUE(ExpectMappingLocked(start));
    EXPECT_EQ(GetRss(start), 0u);

    // Locking again without MCL_ONFAULT populates the memory, unless running on Starnix with
    // mlock_always_onfault enabled.
    ASSERT_THAT(mlockall(MCL_CURRENT), SyscallSucceeds());
    // `MLOCK_ALWAYS_ONFAULT` is a Starnix-only container feature.
    const size_t expected_rss = (kMlockAlwaysOnFault && test_helper::IsStarnix()) ? 0u : map_size;
    EXPECT_EQ(GetRss(start), expected_rss);
  });
}

TEST_F(MlockallTest, CurrentDoesNotLockNewMappings) {
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([this] {
    AllowLockingAllMemory();
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    ASSERT_THAT(mlockall(MCL_CURRENT), SyscallSucceeds());
    uint8_t* start;
    auto mapping = MapIsolated(page_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    EXPECT_TRUE(ExpectMappingLocked(start, /*expected_locked=*/false));
  });
}

TEST_F(MlockallTest, MunlockallUnlocksEverything) {
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([this] {
    AllowLockingAllMemory();
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    uint8_t* start;
    auto mapping = MapIsolated(4 * page_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(syscall(SYS_mlock2, start, page_size, MLOCK_ONFAULT), SyscallSucceeds());

    ASSERT_THAT(mlockall(MCL_CURRENT), SyscallSucceeds());
    auto vmlck = GetStatusFieldInKb("VmLck");
    ASSERT_NE(vmlck, std::nullopt);
    EXPECT_GT(*vmlck, 0u);

    ASSERT_THAT(munlockall(), SyscallSucceeds());
    vmlck = GetStatusFieldInKb("VmLck");
    ASSERT_NE(vmlck, std::nullopt);
    EXPECT_EQ(*vmlck, 0u);
    auto locked = FindMapping(/*locked=*/true);
    EXPECT_EQ(locked, std::nullopt) << *locked;
  });
}

TEST_F(MlockallTest, NotInheritedByFork) {
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([this] {
    AllowLockingAllMemory();
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    ASSERT_THAT(mlockall(MCL_CURRENT), SyscallSucceeds());
    RunInChild([this, page_size] {
      auto vmlck = GetStatusFieldInKb("VmLck");
      ASSERT_NE(vmlck, std::nullopt);
      EXPECT_EQ(*vmlck, 0u);
      uint8_t* start;
      auto mapping = MapIsolated(page_size, &start);
      ASSERT_THAT(mapping, SyscallResultIsOk());
      EXPECT_TRUE(ExpectMappingLocked(start, /*expected_locked=*/false));
    });
  });
}

TEST_F(MlockallTest, SkipsMappingsThatCantBeLocked) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // Like the special mappings provided by the kernel, the data pages of a BPF ring buffer are not
  // locked (they aren't backed by a VMO on Starnix, so they can't be pinned).
  fbl::unique_fd ringbuf = CreateRingBuffer(page_size);
  if (!ringbuf.is_valid()) {
    if (!test_helper::IsStarnix() && (errno == EPERM || errno == EACCES)) {
      GTEST_SKIP() << "Can't create a BPF ring buffer: " << strerror(errno);
    }
    FAIL() << "BPF_MAP_CREATE failed: " << strerror(errno);
  }
  if (!CanLockAllMemory()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Can't lock the whole address space on Starnix";
    GTEST_SKIP() << "Can't lock the whole address space";
  }
  RunInChild([this, &ringbuf, page_size] {
    AllowLockingAllMemory();
    // The producer page and the data pages, mapped twice.
    const size_t size = page_size + 2 * page_size;
    auto data = test_helper::ScopedMMap::MMap(nullptr, size, PROT_READ, MAP_SHARED, ringbuf.get(),
                                              page_size);
    ASSERT_THAT(data, SyscallResultIsOk());
    uint8_t* old_start;
    auto old_mapping = MapIsolated(page_size, &old_start);
    ASSERT_THAT(old_mapping, SyscallResultIsOk());

    ASSERT_THAT(mlockall(MCL_CURRENT), SyscallSucceeds());

    // The ring buffer is skipped, but the rest of the address space is locked and populated.
    EXPECT_TRUE(ExpectMappingLocked(data->mapping(), /*expected_locked=*/false));
    EXPECT_TRUE(ExpectMappingLocked(old_start));
    if (!kMlockAlwaysOnFault) {
      EXPECT_EQ(GetRss(old_start), page_size);
    }
    auto vmlck = GetStatusFieldInKb("VmLck");
    ASSERT_NE(vmlck, std::nullopt);
    EXPECT_GT(*vmlck, 0u);
  });
}

TEST_F(MlockProcTest, MlockSkipsSpecialMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // The special mappings provided by the kernel are never locked.
  auto vdso = reinterpret_cast<void*>(getauxval(AT_SYSINFO_EHDR));
  if (!vdso) {
    GTEST_SKIP() << "No vDSO";
  }
  EXPECT_THAT(mlock(vdso, page_size), SyscallSucceeds());
  auto smap = FindMemoryMappingExt(vdso);
  ASSERT_NE(smap, std::nullopt);
  EXPECT_FALSE(smap->ContainsFlag("lo")) << *smap;
}

TEST_F(MlockProcTest, MlockSkipsRingBuffers) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // The data pages of a BPF ring buffer are never locked (they aren't backed by a VMO on Starnix,
  // so they can't be pinned).
  fbl::unique_fd ringbuf = CreateRingBuffer(page_size);
  if (!ringbuf.is_valid()) {
    if (errno == EPERM || errno == EACCES) {
      GTEST_SKIP() << "Can't create a BPF ring buffer: " << strerror(errno);
    }
    FAIL() << "BPF_MAP_CREATE failed: " << strerror(errno);
  }
  // The producer page and the data pages, mapped twice.
  const size_t size = page_size + 2 * page_size;
  auto data =
      test_helper::ScopedMMap::MMap(nullptr, size, PROT_READ, MAP_SHARED, ringbuf.get(), page_size);
  ASSERT_THAT(data, SyscallResultIsOk());
  EXPECT_THAT(mlock(data->mapping(), size), SyscallSucceeds());
  auto smap = FindMemoryMappingExt(data->mapping());
  ASSERT_NE(smap, std::nullopt);
  EXPECT_FALSE(smap->ContainsFlag("lo")) << *smap;
}

TEST_F(MlockProcTest, MlockSkipsRingBuffersInMixedRange) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  fbl::unique_fd ringbuf = CreateRingBuffer(page_size);
  if (!ringbuf.is_valid()) {
    if (errno == EPERM || errno == EACCES) {
      GTEST_SKIP() << "Can't create a BPF ring buffer: " << strerror(errno);
    }
    FAIL() << "BPF_MAP_CREATE failed: " << strerror(errno);
  }
  // Place a BPF ring buffer between two private anonymous pages in a single contiguous range.
  const size_t ringbuf_size = page_size + 2 * page_size;
  const size_t total_size = page_size + ringbuf_size + page_size;
  uint8_t* start;
  auto mapping = MapIsolated(total_size, &start);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  uint8_t* ringbuf_addr = start + page_size;
  uint8_t* after_addr = ringbuf_addr + ringbuf_size;
  ASSERT_EQ(
      mmap(ringbuf_addr, ringbuf_size, PROT_READ, MAP_SHARED | MAP_FIXED, ringbuf.get(), page_size),
      ringbuf_addr)
      << strerror(errno);

  ASSERT_THAT(mlock(start, total_size), SyscallSucceeds());

  for (uint8_t* page : {start, after_addr}) {
    auto smap = FindMemoryMappingExt(page);
    ASSERT_NE(smap, std::nullopt);
    EXPECT_TRUE(smap->ContainsFlag("lo")) << *smap;
    if (!kMlockAlwaysOnFault) {
      EXPECT_EQ(GetRss(page), page_size);
    }
  }
  auto ringbuf_smap = FindMemoryMappingExt(ringbuf_addr);
  ASSERT_NE(ringbuf_smap, std::nullopt);
  EXPECT_FALSE(ringbuf_smap->ContainsFlag("lo")) << *ringbuf_smap;

  EXPECT_THAT(munlock(start, total_size), SyscallSucceeds());
}

TEST_F(MlockProcTest, MlockSkippedMappingsCountTowardRlimit) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto vdso = reinterpret_cast<void*>(getauxval(AT_SYSINFO_EHDR));
  if (!vdso) {
    GTEST_SKIP() << "No vDSO";
  }

  struct rlimit rlim;
  ASSERT_THAT(getrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());
  if (rlim.rlim_max < page_size && !test_helper::HasCapabilityEffective(CAP_SYS_RESOURCE)) {
    GTEST_SKIP() << "RLIMIT_MEMLOCK max too small to lock one page";
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([page_size, rlim, vdso] {
    struct rlimit target = {
        .rlim_cur = page_size,
        .rlim_max = std::max<rlim_t>(rlim.rlim_max, page_size),
    };
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &target), SyscallSucceeds());

    test_helper::UnsetCapabilityEffective(CAP_IPC_LOCK);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_IPC_LOCK));

    // Under the limit, mlock() on the vDSO succeeds without consuming RLIMIT_MEMLOCK.
    ASSERT_THAT(mlock(vdso, page_size), SyscallSucceeds());

    // Locking an anonymous page fills the 1-page RLIMIT_MEMLOCK quota.
    uint8_t* start;
    auto mapping = MapIsolated(page_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, page_size), SyscallSucceeds());

    // Now the vDSO's size pushes the request past RLIMIT_MEMLOCK.
    EXPECT_THAT(mlock(vdso, page_size), SyscallFailsWithErrno(ENOMEM));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

class MlockProtTest : public MlockProcTest,
                      public ::testing::WithParamInterface<std::tuple<int, int, bool>> {};

TEST_P(MlockProtTest, MlockApplied) {
  const auto [prot, sharing, file_backed] = GetParam();
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t size = 2 * page_size;

  test_helper::ScopedTempFD file;
  int fd = -1;
  int flags = sharing;
  if (file_backed) {
    ASSERT_TRUE(file);
    std::string contents(size, 'f');
    ASSERT_THAT(write(file.fd(), contents.data(), size), SyscallSucceedsWithValue(size));
    fd = file.fd();
  } else {
    flags |= MAP_ANONYMOUS;
  }
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, size, prot, flags, fd, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  auto base = reinterpret_cast<volatile char*>(mapping->mapping());

  // PROT_NONE mappings cannot be populated, so mlock() fails, but the range is locked in all
  // cases.
  EXPECT_THAT(mlock(mapping->mapping(), size),
              SyscallSucceedsOrFailsWithErrno(prot != PROT_NONE, ENOMEM));
  auto smap = FindMemoryMappingExt(base);
  ASSERT_NE(smap, std::nullopt);
  EXPECT_TRUE(smap->ContainsFlag("lo")) << *smap;

  // Locking preserves the contents of the mapping and its sharing semantics.
  const char initial = file_backed ? 'f' : 0;
  if (prot & PROT_READ) {
    EXPECT_EQ(base[0], initial);
    EXPECT_EQ(base[page_size], initial);
  }
  if (prot & PROT_WRITE) {
    base[0] = 'w';
    if (file_backed) {
      char c;
      ASSERT_THAT(pread(fd, &c, 1, 0), SyscallSucceedsWithValue(1));
      EXPECT_EQ(c, sharing == MAP_SHARED ? 'w' : 'f');
    }
  }
}

INSTANTIATE_TEST_SUITE_P(
    All, MlockProtTest,
    ::testing::Combine(::testing::Values(PROT_NONE, PROT_READ, PROT_WRITE, PROT_READ | PROT_WRITE),
                       ::testing::Values(MAP_PRIVATE, MAP_SHARED), ::testing::Bool()),
    [](const ::testing::TestParamInfo<MlockProtTest::ParamType>& info) {
      // Structured bindings would be split by the macro at their commas.
      const int prot = std::get<0>(info.param);
      const int sharing = std::get<1>(info.param);
      const bool file_backed = std::get<2>(info.param);
      std::string name;
      name += (prot & PROT_READ) ? "R" : "";
      name += (prot & PROT_WRITE) ? "W" : "";
      if (prot == PROT_NONE) {
        name += "None";
      }
      name += sharing == MAP_SHARED ? "_Shared" : "_Private";
      name += file_backed ? "_File" : "_Anon";
      return name;
    });

TEST_F(MlockProcTest, MremapGrowLockedExceedingRlimitFailsWithEagain) {
  RunWithoutCapIpcLock(1, 1, [this](size_t page_size, struct rlimit rlim) {
    uint8_t* start;
    auto reservation = MapWithFreeSpace(page_size, 2 * page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS, -1, &start);
    ASSERT_THAT(reservation, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, page_size), SyscallSucceeds());
    auto vmlck_before = GetVmLckInKb();
    ASSERT_NE(vmlck_before, std::nullopt);

    // In-place growth exceeding RLIMIT_MEMLOCK fails with EAGAIN.
    EXPECT_THAT(Mremap(start, page_size, 2 * page_size, 0), SyscallResultIsErrno(EAGAIN));
    EXPECT_EQ(GetVmLckInKb(), vmlck_before);

    // When RLIMIT_MEMLOCK is 0, mremap() still returns EAGAIN (not EPERM).
    struct rlimit zero = {.rlim_cur = 0, .rlim_max = rlim.rlim_max};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &zero), SyscallSucceeds());
    EXPECT_THAT(Mremap(start, page_size, 2 * page_size, 0), SyscallResultIsErrno(EAGAIN));
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());

    // Block in-place growth; both non-moving (preceding ENOMEM) and moving growth fail with EAGAIN.
    ASSERT_EQ(mmap(start + page_size, page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                   -1, 0),
              start + page_size);
    EXPECT_THAT(Mremap(start, page_size, 2 * page_size, 0), SyscallResultIsErrno(EAGAIN));
    EXPECT_THAT(Mremap(start, page_size, 2 * page_size, MREMAP_MAYMOVE),
                SyscallResultIsErrno(EAGAIN));

    // MREMAP_FIXED growth exceeding RLIMIT_MEMLOCK fails with EAGAIN.
    auto dst = test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_READ | PROT_WRITE);
    ASSERT_THAT(dst, SyscallResultIsOk());
    EXPECT_THAT(
        Mremap(start, page_size, 2 * page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst->mapping()),
        SyscallResultIsErrno(EAGAIN));

    // Growing an MLOCK_ONFAULT mapping past RLIMIT_MEMLOCK also fails with EAGAIN.
    ASSERT_THAT(munlock(start, page_size), SyscallSucceeds());
    ASSERT_THAT(syscall(SYS_mlock2, start, page_size, MLOCK_ONFAULT), SyscallSucceeds());
    EXPECT_THAT(Mremap(start, page_size, 2 * page_size, MREMAP_MAYMOVE),
                SyscallResultIsErrno(EAGAIN));
    EXPECT_EQ(GetVmLckInKb(), vmlck_before);
  });
}

TEST_F(MlockProcTest, MremapGrowLockedWithinRlimitSucceeds) {
  RunWithoutCapIpcLock(4, 4, [this](size_t page_size, struct rlimit) {
    uint8_t* start;
    auto reservation = MapWithFreeSpace(page_size, 3 * page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS, -1, &start);
    ASSERT_THAT(reservation, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, page_size), SyscallSucceeds());
    auto vmlck_base = GetVmLckInKb();
    ASSERT_NE(vmlck_base, std::nullopt);

    // Grow in-place from 1 to 2 pages within RLIMIT_MEMLOCK.
    ASSERT_THAT(Mremap(start, page_size, 2 * page_size, 0), SyscallResultIsOkWithValue(start));
    EXPECT_TRUE(ExpectMappingLocked(start, true, 2 * page_size));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_base + page_size / 1024);
    if (!kMlockAlwaysOnFault) {
      EXPECT_EQ(GetRss(start), 2 * page_size);
    }

    // Block in-place growth and grow via relocation from 2 to 4 pages within RLIMIT_MEMLOCK.
    ASSERT_EQ(mmap(start + 2 * page_size, page_size, PROT_READ,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
              start + 2 * page_size);
    auto moved = Mremap(start, 2 * page_size, 4 * page_size, MREMAP_MAYMOVE);
    ASSERT_THAT(moved, SyscallResultIsOk());
    ASSERT_NE(*moved, start);
    EXPECT_TRUE(ExpectMappingLocked(*moved, true, 4 * page_size));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_base + 3 * page_size / 1024);
    if (!kMlockAlwaysOnFault) {
      EXPECT_EQ(GetRss(*moved), 4 * page_size);
    }
    EXPECT_THAT(munmap(*moved, 4 * page_size), SyscallSucceeds());

    // Growing an MLOCK_ONFAULT mapping keeps it locked and does not populate the growth on Linux.
    uint8_t* onfault_start;
    auto onfault_res = MapWithFreeSpace(page_size, page_size, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS, -1, &onfault_start);
    ASSERT_THAT(onfault_res, SyscallResultIsOk());
    ASSERT_THAT(syscall(SYS_mlock2, onfault_start, page_size, MLOCK_ONFAULT), SyscallSucceeds());
    ASSERT_EQ(GetRss(onfault_start), 0u);
    ASSERT_THAT(Mremap(onfault_start, page_size, 2 * page_size, 0),
                SyscallResultIsOkWithValue(onfault_start));
    EXPECT_TRUE(ExpectMappingLocked(onfault_start, true, 2 * page_size));
    if (kMlockAlwaysOnFault || !test_helper::IsStarnix()) {
      EXPECT_EQ(GetRss(onfault_start), 0u);
    } else {
      // TODO(https://fxbug.dev/591128691): Starnix does not track per-mapping MLOCK_ONFAULT state,
      // so mremap growth currently populates the new page unless `mlock_always_onfault` is set.
      EXPECT_EQ(GetRss(onfault_start), page_size);
    }
  });
}

TEST_F(MlockProcTest, MremapGrowLockedWithCapIpcLockSucceeds) {
  if (!test_helper::HasCapabilityEffective(CAP_IPC_LOCK)) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Requires CAP_IPC_LOCK on Starnix";
    GTEST_SKIP() << "Requires CAP_IPC_LOCK";
  }
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this, page_size] {
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_IPC_LOCK));
    struct rlimit zero = {.rlim_cur = 0, .rlim_max = 0};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &zero), SyscallSucceeds());

    uint8_t* start;
    auto mapping = MapIsolated(page_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, page_size), SyscallSucceeds());
    auto vmlck_before = GetVmLckInKb();
    ASSERT_NE(vmlck_before, std::nullopt);

    auto grown = Mremap(start, page_size, 2 * page_size, MREMAP_MAYMOVE);
    ASSERT_THAT(grown, SyscallResultIsOk());
    EXPECT_TRUE(ExpectMappingLocked(*grown));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_before + page_size / 1024);
    if (*grown != start) {
      EXPECT_THAT(munmap(*grown, 2 * page_size), SyscallSucceeds());
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(MlockProcTest, MremapSharedZeroOldSizeCopyLocked) {
  RunWithoutCapIpcLock(2, 1, [this](size_t page_size, struct rlimit rlim) {
    auto src = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                             MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    ASSERT_THAT(src, SyscallResultIsOk());
    ASSERT_THAT(mlock(src->mapping(), page_size), SyscallSucceeds());
    auto vmlck_before = GetVmLckInKb();
    ASSERT_NE(vmlck_before, std::nullopt);

    // Duplicating a locked MAP_SHARED mapping with old_size == 0 checks RLIMIT_MEMLOCK.
    EXPECT_THAT(Mremap(src->mapping(), 0, page_size, MREMAP_MAYMOVE), SyscallResultIsErrno(EAGAIN));
    EXPECT_EQ(GetVmLckInKb(), vmlck_before);

    rlim.rlim_cur = 2 * page_size;
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());
    auto copy = Mremap(src->mapping(), 0, page_size, MREMAP_MAYMOVE);
    ASSERT_THAT(copy, SyscallResultIsOk());
    ASSERT_NE(*copy, src->mapping());

    EXPECT_TRUE(ExpectMappingLocked(src->mapping()));
    EXPECT_TRUE(ExpectMappingLocked(*copy));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_before + page_size / 1024);
    EXPECT_THAT(munmap(*copy, page_size), SyscallSucceeds());
  });
}

TEST_F(MlockProcTest, MremapLockedSameSizeMoveAndShrinkSucceedUnderZeroRlimit) {
  RunWithoutCapIpcLock(2, 2, [this](size_t page_size, struct rlimit two_pages) {
    uint8_t* start;
    auto mapping = MapIsolated(2 * page_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, 2 * page_size), SyscallSucceeds());

    struct rlimit zero = {.rlim_cur = 0, .rlim_max = two_pages.rlim_max};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &zero), SyscallSucceeds());
    auto vmlck_two = GetVmLckInKb();
    ASSERT_NE(vmlck_two, std::nullopt);

    // Same-size MREMAP_FIXED move succeeds without extra RLIMIT_MEMLOCK.
    auto dst = test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_NONE);
    ASSERT_THAT(dst, SyscallResultIsOk());
    ASSERT_THAT(
        Mremap(start, 2 * page_size, 2 * page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst->mapping()),
        SyscallResultIsOkWithValue(dst->mapping()));
    EXPECT_TRUE(ExpectMappingLocked(dst->mapping()));
    EXPECT_EQ(GetVmLckInKb(), vmlck_two);

    // In-place shrink under RLIMIT_MEMLOCK == 0 succeeds and releases the trailing locked page.
    ASSERT_THAT(Mremap(dst->mapping(), 2 * page_size, page_size, 0),
                SyscallResultIsOkWithValue(dst->mapping()));
    EXPECT_TRUE(ExpectMappingLocked(dst->mapping()));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_two - page_size / 1024);

    // Shrink + move under RLIMIT_MEMLOCK == 0 also succeeds.
    ASSERT_THAT(munlock(dst->mapping(), page_size), SyscallSucceeds());
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &two_pages), SyscallSucceeds());
    uint8_t* src2;
    auto mapping2 = MapIsolated(2 * page_size, &src2);
    ASSERT_THAT(mapping2, SyscallResultIsOk());
    ASSERT_THAT(mlock(src2, 2 * page_size), SyscallSucceeds());
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &zero), SyscallSucceeds());

    auto dst2 = test_helper::ScopedMMap::MMapAnon(page_size, PROT_NONE);
    ASSERT_THAT(dst2, SyscallResultIsOk());
    ASSERT_THAT(
        Mremap(src2, 2 * page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst2->mapping()),
        SyscallResultIsOkWithValue(dst2->mapping()));
    EXPECT_TRUE(ExpectMappingLocked(dst2->mapping()));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_two - page_size / 1024);
  });
}

TEST_F(MlockProcTest, MremapLockedErrorPrecedenceOverEagain) {
  RunWithoutCapIpcLock(2, 2, [](size_t page_size, struct rlimit rlim) {
    uint8_t* start;
    auto mapping = MapIsolated(2 * page_size, &start);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, 2 * page_size), SyscallSucceeds());

    // Lower RLIMIT_MEMLOCK to 0 so growing `start` would hit EAGAIN if validation reached it.
    struct rlimit zero = {.rlim_cur = 0, .rlim_max = rlim.rlim_max};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &zero), SyscallSucceeds());

    // Zero old_size on a private mapping returns EINVAL ahead of EAGAIN.
    EXPECT_THAT(Mremap(start, 0, page_size, MREMAP_MAYMOVE), SyscallResultIsErrno(EINVAL));

    // Unlocking the second page splits [start, start + 2 * page_size) across a locked and an
    // unlocked VMA, so remapping 2 * page_size returns EFAULT ahead of EAGAIN.
    ASSERT_THAT(munlock(start + page_size, page_size), SyscallSucceeds());
    EXPECT_THAT(Mremap(start, 2 * page_size, 3 * page_size, MREMAP_MAYMOVE),
                SyscallResultIsErrno(EFAULT));
  });
}

TEST_F(MlockProcTest, MremapFixedOverLockedDestinationReleasesLockedQuota) {
  RunWithoutCapIpcLock(2, 2, [this](size_t page_size, struct rlimit) {
    auto vmlck_base = GetVmLckInKb();
    ASSERT_NE(vmlck_base, std::nullopt);

    // Replacing a locked destination with an unlocked mapping via MREMAP_FIXED drops VmLck and
    // leaves the relocated mapping unlocked.
    uint8_t* unlocked_src;
    auto unlocked_mapping = MapIsolated(page_size, &unlocked_src);
    ASSERT_THAT(unlocked_mapping, SyscallResultIsOk());
    uint8_t* locked_dst;
    auto dst_mapping = MapIsolated(page_size, &locked_dst);
    ASSERT_THAT(dst_mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(locked_dst, page_size), SyscallSucceeds());
    EXPECT_EQ(GetVmLckInKb(), *vmlck_base + page_size / 1024);

    ASSERT_THAT(
        Mremap(unlocked_src, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, locked_dst),
        SyscallResultIsOkWithValue(locked_dst));
    EXPECT_TRUE(ExpectMappingLocked(locked_dst, false));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_base);

    // Growing a 1-page locked source to 2 pages over an existing 1-page locked destination while
    // RLIMIT_MEMLOCK == 2 pages: Linux <= 6.16 (and Starnix) unmaps the destination first, freeing
    // its quota so the remap succeeds; Linux >= 6.17 checks RLIMIT_MEMLOCK before unmapping and
    // returns EAGAIN.
    uint8_t* locked_src;
    auto src_mapping = MapIsolated(page_size, &locked_src);
    ASSERT_THAT(src_mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(locked_src, page_size), SyscallSucceeds());

    auto dst2 = test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_READ | PROT_WRITE);
    ASSERT_THAT(dst2, SyscallResultIsOk());
    ASSERT_THAT(mlock(dst2->mapping(), page_size), SyscallSucceeds());
    EXPECT_EQ(GetVmLckInKb(), *vmlck_base + 2 * page_size / 1024);

    auto res = Mremap(locked_src, page_size, 2 * page_size, MREMAP_MAYMOVE | MREMAP_FIXED,
                      dst2->mapping());
    if (test_helper::IsStarnix() || !test_helper::IsKernelVersionAtLeast(6, 17)) {
      ASSERT_THAT(res, SyscallResultIsOkWithValue(dst2->mapping()));
      EXPECT_TRUE(ExpectMappingLocked(dst2->mapping()));
      EXPECT_EQ(GetVmLckInKb(), *vmlck_base + 2 * page_size / 1024);
    } else {
      EXPECT_THAT(res, SyscallResultIsErrno(EAGAIN));
    }
  });
}

enum class DontUnmapBacking {
  kPrivateAnon,
  kSharedAnon,
  kPrivateFile,
};

class MremapDontUnmapLockedTest : public MlockProcTest,
                                  public ::testing::WithParamInterface<DontUnmapBacking> {};

TEST_P(MremapDontUnmapLockedTest, ClearsSourceLockAndPreservesDestinationLock) {
  const DontUnmapBacking backing = GetParam();
  if (backing != DontUnmapBacking::kPrivateAnon && !test_helper::IsStarnix() &&
      !test_helper::IsKernelVersionAtLeast(5, 13)) {
    GTEST_SKIP() << "MREMAP_DONTUNMAP on non-private-anonymous mappings requires Linux >= 5.13";
  }

  std::optional<test_helper::ScopedTempFD> file;
  int fd = -1;
  if (backing == DontUnmapBacking::kPrivateFile) {
    file.emplace();
    ASSERT_TRUE(*file);
    ASSERT_THAT(ftruncate(file->fd(), static_cast<off_t>(SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE)))),
                SyscallSucceeds());
    fd = file->fd();
  }

  RunWithoutCapIpcLock(1, 1, [this, backing, fd](size_t page_size, struct rlimit one_page) {
    const int prot =
        backing == DontUnmapBacking::kPrivateFile ? PROT_READ : (PROT_READ | PROT_WRITE);
    const int flags = backing == DontUnmapBacking::kSharedAnon    ? (MAP_SHARED | MAP_ANONYMOUS)
                      : backing == DontUnmapBacking::kPrivateFile ? MAP_PRIVATE
                                                                  : (MAP_PRIVATE | MAP_ANONYMOUS);
    uint8_t* start = nullptr;
    auto mapping = MapIsolated(page_size, &start, prot, flags, fd);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, page_size), SyscallSucceeds());

    // MREMAP_DONTUNMAP transfers the lock from source to destination without increasing locked
    // memory, so it succeeds even when RLIMIT_MEMLOCK is lowered to 0.
    struct rlimit zero = {.rlim_cur = 0, .rlim_max = one_page.rlim_max};
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &zero), SyscallSucceeds());
    auto dst = Mremap(start, page_size, page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP);
    ASSERT_THAT(dst, SyscallResultIsOk());
    ASSERT_NE(*dst, start);

    EXPECT_TRUE(ExpectMappingLocked(start, false));
    EXPECT_TRUE(ExpectMappingLocked(*dst, true));

    // The destination still consumes the 1-page RLIMIT_MEMLOCK quota, so re-locking the source
    // fails with ENOMEM.
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &one_page), SyscallSucceeds());
    EXPECT_THAT(mlock(start, page_size), SyscallFailsWithErrno(ENOMEM));
    EXPECT_THAT(munmap(*dst, page_size), SyscallSucceeds());
  });
}

TEST_F(MlockProcTest, MremapLockedFilePastEofSucceeds) {
  test_helper::ScopedTempFD file;
  ASSERT_TRUE(file);
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  ASSERT_THAT(ftruncate(file.fd(), static_cast<off_t>(page_size)), SyscallSucceeds());

  RunWithoutCapIpcLock(3, 3, [this, fd = file.fd()](size_t page_size_arg, struct rlimit) {
    uint8_t* start;
    auto reservation =
        MapWithFreeSpace(page_size_arg, page_size_arg, PROT_READ, MAP_PRIVATE, fd, &start);
    ASSERT_THAT(reservation, SyscallResultIsOk());
    ASSERT_THAT(mlock(start, page_size_arg), SyscallSucceeds());
    auto vmlck_base = GetVmLckInKb();
    ASSERT_NE(vmlck_base, std::nullopt);

    // Growing in place past EOF succeeds even though populating the tail page fails.
    auto grown = Mremap(start, page_size_arg, 2 * page_size_arg, MREMAP_MAYMOVE);
    ASSERT_THAT(grown, SyscallResultIsOk());
    EXPECT_TRUE(ExpectMappingLocked(*grown, true, 2 * page_size_arg));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_base + page_size_arg / 1024);

    // Relocating and growing further past EOF also succeeds and returns the destination address
    // rather than failing after unmapping the source.
    auto fixed_dst = test_helper::ScopedMMap::MMapAnon(3 * page_size_arg, PROT_NONE);
    ASSERT_THAT(fixed_dst, SyscallResultIsOk());
    auto moved = Mremap(*grown, 2 * page_size_arg, 3 * page_size_arg, MREMAP_MAYMOVE | MREMAP_FIXED,
                        fixed_dst->mapping());
    ASSERT_THAT(moved, SyscallResultIsOkWithValue(fixed_dst->mapping()));
    EXPECT_EQ(FindMemoryMappingExt(*grown), std::nullopt);
    EXPECT_TRUE(ExpectMappingLocked(*moved, true, 3 * page_size_arg));
    EXPECT_EQ(GetVmLckInKb(), *vmlck_base + (2 * page_size_arg) / 1024);

    if (test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(5, 13)) {
      auto dst =
          Mremap(*moved, 3 * page_size_arg, 3 * page_size_arg, MREMAP_MAYMOVE | MREMAP_DONTUNMAP);
      ASSERT_THAT(dst, SyscallResultIsOk());
      EXPECT_TRUE(ExpectMappingLocked(*moved, false));
      EXPECT_TRUE(ExpectMappingLocked(*dst, true, 3 * page_size_arg));
      EXPECT_THAT(munmap(*dst, 3 * page_size_arg), SyscallSucceeds());
    }
  });
}

INSTANTIATE_TEST_SUITE_P(All, MremapDontUnmapLockedTest,
                         ::testing::Values(DontUnmapBacking::kPrivateAnon,
                                           DontUnmapBacking::kSharedAnon,
                                           DontUnmapBacking::kPrivateFile),
                         [](const ::testing::TestParamInfo<DontUnmapBacking>& info) {
                           switch (info.param) {
                             case DontUnmapBacking::kPrivateAnon:
                               return "PrivateAnon";
                             case DontUnmapBacking::kSharedAnon:
                               return "SharedAnon";
                             case DontUnmapBacking::kPrivateFile:
                               return "PrivateFile";
                           }
                         });
