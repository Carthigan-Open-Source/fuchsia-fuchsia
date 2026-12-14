// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <signal.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/utsname.h>
#include <time.h>
#include <unistd.h>

#include <vector>

#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#ifndef MREMAP_DONTUNMAP
#define MREMAP_DONTUNMAP 4
#endif

// VdsoModificationsDontAffectOtherPrograms invokes the test suite
// to run VdsoHasElfHeader, using gtest_filter. We need
// to keep them in sync.
#define ELF_HEADER_TEST_NAME "VdsoTest.VdsoHasElfHeader"

namespace {

// The ELF header has some bytes of padding that should be ignored by programs.
// We can modify those bytes and that shouldn't affect any vdso elf parsing logic.
constexpr size_t kEhdrEIPadOffset = 0x9;

bool IsEIPadFirstByteZero(void* addr) {
  return static_cast<uint8_t*>(addr)[kEhdrEIPadOffset] == 0x0;
}

void SetEIPadFirstByte(void* addr, uint8_t val) {
  static_cast<uint8_t*>(addr)[kEhdrEIPadOffset] = val;
}

bool IsElfMagic(void* addr) {
  uint8_t elf_magic[] = {'\x7f', 'E', 'L', 'F'};
  return memcmp(addr, elf_magic, sizeof(elf_magic)) == 0;
}

class VdsoProcTest : public ::testing::Test {
 protected:
  void SetUp() override {
    vdso_base_ = reinterpret_cast<void*>(getauxval(AT_SYSINFO_EHDR));

    // To get the vdso size, we need to either parse the vdso elf or look up the
    // mapping size in /proc/self/maps. The latter is easier.
    std::string maps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/maps", &maps));
    auto vdso_mapping = test_helper::find_memory_mapping(
        [](const test_helper::MemoryMapping& mapping) { return mapping.pathname == "[vdso]"; },
        maps);
    ASSERT_NE(vdso_mapping, std::nullopt);
    ASSERT_EQ(vdso_mapping->start, reinterpret_cast<uintptr_t>(vdso_base_));
    vdso_size_ = static_cast<size_t>(vdso_mapping->end - vdso_mapping->start);

    test_helper::find_memory_mapping(
        [&](const test_helper::MemoryMapping& mapping) {
          if (mapping.pathname == "[vvar]") {
            vvar_mappings_.push_back(mapping);
          }
          return false;
        },
        maps);
    ASSERT_FALSE(vvar_mappings_.empty());
    vvar_base_ = reinterpret_cast<void*>(vvar_mappings_.front().start);
    vvar_size_ = static_cast<size_t>(vvar_mappings_.front().end - vvar_mappings_.front().start);
  }

  static void ExpectSmapsFlag(uintptr_t addr, const char* flag, bool expected,
                              size_t expected_size = 0) {
    std::string smaps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
    auto entry = test_helper::find_memory_mapping_ext(addr, smaps);
    ASSERT_NE(entry, std::nullopt);
    if (expected_size != 0) {
      EXPECT_EQ(entry->end - entry->start, expected_size);
    }
    EXPECT_EQ(entry->ContainsFlag(flag), expected)
        << "flag=" << flag << " addr=0x" << std::hex << addr;
  }

  static bool ExpectsInitialVvarDontDump() {
#if defined(__x86_64__)
    return true;
#else
    // Linux arm64 and riscv64 began reporting `dd` on `[vvar]` in 6.15; Starnix sets it on all
    // architectures.
    return test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 15);
#endif
  }

  void* vdso_base_;
  size_t vdso_size_;

  void* vvar_base_;
  size_t vvar_size_;
  std::vector<test_helper::MemoryMapping> vvar_mappings_;
};
}  // namespace

TEST(VdsoTest, AtSysinfoEhdrPresent) {
  uintptr_t addr = (uintptr_t)getauxval(AT_SYSINFO_EHDR);

  EXPECT_NE(addr, 0ul);
}

TEST_F(VdsoProcTest, VdsoMappingCannotBeSplit) {
  // TODO(https://fxbug.dev/317285180) these fail on hosts at Debian 13+
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "TODO(https://fxbug.dev/317285180) these fail on hosts at Debian 13+";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  // This test will be disabled in Starnix until their vDSO grows to more than one page.
  if (vdso_size_ == page_size) {
    GTEST_SKIP() << "Need more than one vdso page to split it";
  }

  test_helper::ForkHelper helper;

  // We cannot unmap one page of the vdso.
  helper.RunInForkedProcess([&] {
    ASSERT_NE(munmap(vdso_base_, page_size), 0)
        << "vdso: base " << vdso_base_ << " size " << vdso_size_ << " page size: " << page_size;
    EXPECT_EQ(errno, EINVAL);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // We cannot mprotect one page of the vdso.
  helper.RunInForkedProcess([&] {
    ASSERT_NE(mprotect(vdso_base_, page_size, PROT_NONE), 0);
    EXPECT_EQ(errno, EINVAL);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // We cannot map on top of one page of the vdso.
  helper.RunInForkedProcess([&] {
    ASSERT_EQ(
        mmap(vdso_base_, page_size, PROT_NONE, MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0),
        MAP_FAILED);
    EXPECT_EQ(errno, ENOMEM);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  auto mapping =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(page_size, PROT_NONE));
  void* new_addr = mapping.mapping();

  // We cannot mremap one page of the vdso somewhere else.
  helper.RunInForkedProcess([&, new_addr] {
    ASSERT_EQ(mremap(vdso_base_, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, new_addr),
              MAP_FAILED);
    EXPECT_EQ(errno, EINVAL);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // We cannot mremap something else on top of one page of the vdso.
  helper.RunInForkedProcess([&, new_addr] {
    ASSERT_EQ(mremap(new_addr, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, vdso_base_),
              MAP_FAILED);
    EXPECT_EQ(errno, EINVAL);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoCanBeUnmapped) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] { EXPECT_EQ(munmap(vdso_base_, vdso_size_), 0); });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoCanBeMprotected) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    EXPECT_EQ(mprotect(vdso_base_, vdso_size_, PROT_READ | PROT_WRITE | PROT_EXEC), 0);
    EXPECT_EQ(mprotect(vdso_base_, vdso_size_, PROT_NONE), 0);
  });
  helper.RunInForkedProcess([&] {
    EXPECT_EQ(mprotect(vdso_base_, vdso_size_ - 1, PROT_READ | PROT_WRITE | PROT_EXEC), 0);
    EXPECT_EQ(mprotect(vdso_base_, vdso_size_ - 1, PROT_NONE), 0);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoCanBeMappedInto) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    EXPECT_NE(
        mmap(vdso_base_, vdso_size_, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
        MAP_FAILED);
  });
  helper.RunInForkedProcess([&] {
    EXPECT_NE(
        mmap(vdso_base_, vdso_size_ - 1, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
        MAP_FAILED);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoCanBeRemapped) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    void* new_addr = mmap(nullptr, vdso_size_, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(new_addr, MAP_FAILED);
    auto cleanup =
        fit::defer([&] { EXPECT_THAT(munmap(new_addr, vdso_size_), SyscallSucceeds()); });
    void* remapped =
        mremap(vdso_base_, vdso_size_, vdso_size_, MREMAP_FIXED | MREMAP_MAYMOVE, new_addr);
    ASSERT_EQ(remapped, new_addr);

    // Verify signal delivery and sigreturn continue to work using the remapped vDSO trampoline.
    static volatile sig_atomic_t signal_received = 0;
    signal_received = 0;
    struct sigaction sa = {};
    sa.sa_handler = [](int) { signal_received = 1; };
    sigemptyset(&sa.sa_mask);
    ASSERT_THAT(sigaction(SIGUSR1, &sa, nullptr), SyscallSucceeds());
    ASSERT_THAT(raise(SIGUSR1), SyscallSucceeds());
    EXPECT_EQ(signal_received, 1);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoCanBeRemappedInto) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    void* new_addr = mmap(nullptr, vdso_size_, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(new_addr, MAP_FAILED);
    EXPECT_NE(mremap(new_addr, vdso_size_, vdso_size_, MREMAP_FIXED | MREMAP_MAYMOVE, vdso_base_),
              MAP_FAILED);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoModificationsDontAffectParent) {
  ASSERT_TRUE(IsEIPadFirstByteZero(vdso_base_));
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    ASSERT_EQ(mprotect(vdso_base_, vdso_size_, PROT_READ | PROT_WRITE | PROT_EXEC), 0);
    SetEIPadFirstByte(vdso_base_, 0x3F);
  });

  EXPECT_TRUE(helper.WaitForChildren());
  EXPECT_TRUE(IsEIPadFirstByteZero(vdso_base_));
}

TEST_F(VdsoProcTest, VdsoModificationsShowUpInFork) {
  ASSERT_TRUE(IsEIPadFirstByteZero(vdso_base_));
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    ASSERT_EQ(mprotect(vdso_base_, vdso_size_, PROT_READ | PROT_WRITE | PROT_EXEC), 0);
    // We are going to modify the vdso. Try not to use complex code.
    SetEIPadFirstByte(vdso_base_, 0x3F);

    pid_t child_pid = fork();
    if (child_pid == 0) {
      // We should not see the ELF magic header on the vDSO.
      _exit(IsEIPadFirstByteZero(vdso_base_) ? 1 : 0);
    }

    int status;
    pid_t waited = waitpid(child_pid, &status, 0);
    SetEIPadFirstByte(vdso_base_, 0x0);

    EXPECT_EQ(waited, child_pid);
    EXPECT_TRUE(WIFEXITED(status));
    EXPECT_EQ(WEXITSTATUS(status), 0);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoModificationsAferForkDontShowUpInChild) {
  ASSERT_TRUE(IsEIPadFirstByteZero(vdso_base_));
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    ASSERT_EQ(mprotect(vdso_base_, vdso_size_, PROT_READ | PROT_WRITE | PROT_EXEC), 0);

    test_helper::SignalMaskHelper signal_helper = test_helper::SignalMaskHelper();
    signal_helper.blockSignal(SIGUSR1);

    test_helper::ForkHelper child_helper;
    pid_t child_pid = fork();
    if (child_pid == 0) {
      signal_helper.waitForSignal(SIGUSR1);
      // We should not see the vdso modified by our parent.
      _exit(IsEIPadFirstByteZero(vdso_base_) ? 0 : 1);
    }

    SetEIPadFirstByte(vdso_base_, 0x3F);
    ASSERT_EQ(kill(child_pid, SIGUSR1), 0);

    int status;
    pid_t waited = waitpid(child_pid, &status, 0);
    SetEIPadFirstByte(vdso_base_, 0x0);

    EXPECT_EQ(waited, child_pid) << errno;
    EXPECT_TRUE(WIFEXITED(status));
    EXPECT_EQ(WEXITSTATUS(status), 0);

    signal_helper.restoreSigmask();
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(VdsoTest, VdsoCanBeMadvised) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  void* vdso_addr = reinterpret_cast<void*>(getauxval(AT_SYSINFO_EHDR));

  std::vector<uint8_t> vdso_bkp(page_size, 0);
  memcpy((void*)vdso_bkp.data(), vdso_addr, page_size);

  EXPECT_EQ(0, madvise(vdso_addr, page_size, MADV_DONTNEED));
  EXPECT_EQ(0, memcmp(vdso_bkp.data(), vdso_addr, page_size));
}

TEST(VdsoTest, VdsoHasElfHeader) {
  // This test is invoked by other tests, so we need to make sure the naming is
  // consistent with ELF_HEADER_TEST_NAME.
  std::string test_name = ::testing::UnitTest::GetInstance()->current_test_info()->name();
  std::string suite_name =
      ::testing::UnitTest::GetInstance()->current_test_info()->test_suite_name();

  ASSERT_EQ(suite_name + "." + test_name, ELF_HEADER_TEST_NAME);
  void* vdso_addr = reinterpret_cast<void*>(getauxval(AT_SYSINFO_EHDR));
  EXPECT_TRUE(IsElfMagic(vdso_addr));

  EXPECT_TRUE(IsEIPadFirstByteZero(vdso_addr));
}

TEST_F(VdsoProcTest, VdsoModificationsDontAffectOtherPrograms) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    const char* argv[] = {"/proc/self/exe", "--gtest_filter=" ELF_HEADER_TEST_NAME, nullptr};
    ASSERT_EQ(mprotect(vdso_base_, vdso_size_, PROT_READ | PROT_WRITE | PROT_EXEC), 0);

    // Don't print anything on the child.
    ASSERT_EQ(fcntl(fileno(stdout), F_SETFD, FD_CLOEXEC), 0);
    ASSERT_EQ(fcntl(fileno(stderr), F_SETFD, FD_CLOEXEC), 0);
    ASSERT_EQ(fcntl(fileno(stdin), F_SETFD, FD_CLOEXEC), 0);

    // We are going to modify the vdso. Try not to use complex code.
    SetEIPadFirstByte(vdso_base_, 0x3F);
    // From this point on, we can't use any vdso call.
    execve(argv[0], const_cast<char**>(&argv[0]), nullptr);
    _exit(1);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VdsoModificationsBeforeForkingDontAffectOtherPrograms) {
  // Due to eager vmo copies in starnix fork, modifying the vdso before and
  // after fork has different effects. This test checks that if we modify the
  // vdso before forking, and execve into another binary, that binary will *not*
  // see our vdso modifications.
  const char* argv[] = {"/proc/self/exe", "--gtest_filter=" ELF_HEADER_TEST_NAME, nullptr};
  ASSERT_EQ(mprotect(vdso_base_, vdso_size_, PROT_READ | PROT_WRITE | PROT_EXEC), 0);
  ASSERT_TRUE(IsEIPadFirstByteZero(vdso_base_));

  // We are going to modify the vdso. Try not to use complex code.
  SetEIPadFirstByte(vdso_base_, 0x3F);
  auto restore_vdso = fit::defer([this] {
    SetEIPadFirstByte(vdso_base_, 0x00);
    EXPECT_EQ(mprotect(vdso_base_, vdso_size_, PROT_READ | PROT_EXEC), 0);
  });

  // From this point on, we can't use any vdso call.
  pid_t child_pid = fork();

  if (child_pid == 0) {
    // Don't print anything on the child.
    fcntl(fileno(stdout), F_SETFD, FD_CLOEXEC);
    fcntl(fileno(stderr), F_SETFD, FD_CLOEXEC);
    fcntl(fileno(stdin), F_SETFD, FD_CLOEXEC);
    execve(argv[0], const_cast<char**>(&argv[0]), nullptr);
    _exit(1);
  } else {
    int status;
    pid_t waited = waitpid(child_pid, &status, 0);

    // Restore the vdso explicitly before checking assertions.
    restore_vdso.call();

    EXPECT_EQ(waited, child_pid);
    EXPECT_TRUE(WIFEXITED(status));
    EXPECT_EQ(WEXITSTATUS(status), 0);
  }
}

TEST_F(VdsoProcTest, VvarCantWriteDeathTest) {
  volatile uint8_t* vvar_addr = reinterpret_cast<volatile uint8_t*>(vvar_base_);
  ASSERT_DEATH({ vvar_addr[0] = 3; }, "");

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Try writing from a system call.
    EXPECT_FALSE(test_helper::TryWrite(reinterpret_cast<uintptr_t>(vvar_base_)));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VvarCannotBeMadeWritable) {
  EXPECT_EQ(mprotect(vvar_base_, vvar_size_, PROT_READ | PROT_WRITE), -1);
  EXPECT_EQ(errno, EACCES);
  EXPECT_EQ(mprotect(vvar_base_, vvar_size_, PROT_READ | PROT_EXEC), -1);
  EXPECT_EQ(errno, EACCES);
  EXPECT_EQ(mprotect(vvar_base_, vvar_size_, PROT_READ | PROT_EXEC | PROT_WRITE), -1);
  EXPECT_EQ(errno, EACCES);
}

TEST_F(VdsoProcTest, VvarCannotBeMadeWritableAfterFork) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_EQ(mprotect(vvar_base_, vvar_size_, PROT_READ | PROT_WRITE), -1);
    EXPECT_EQ(errno, EACCES);
    EXPECT_EQ(mprotect(vvar_base_, vvar_size_, PROT_READ | PROT_EXEC), -1);
    EXPECT_EQ(errno, EACCES);
    EXPECT_EQ(mprotect(vvar_base_, vvar_size_, PROT_READ | PROT_EXEC | PROT_WRITE), -1);
    EXPECT_EQ(errno, EACCES);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VvarCanBeUnmapped) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] { EXPECT_EQ(munmap(vvar_base_, vvar_size_), 0); });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VvarCanBeMadeNonReadable) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] { EXPECT_EQ(mprotect(vvar_base_, vvar_size_, PROT_NONE), 0); });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VvarAndVdsoHaveCorrectPermissions) {
  std::string maps;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/maps", &maps));

  auto vdso_mapping = test_helper::find_memory_mapping(
      [](const test_helper::MemoryMapping& mapping) { return mapping.pathname == "[vdso]"; }, maps);
  ASSERT_NE(vdso_mapping, std::nullopt);
  EXPECT_EQ(vdso_mapping->perms, "r-xp");

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));

  auto vdso_smaps =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(vdso_base_), smaps);
  ASSERT_NE(vdso_smaps, std::nullopt);
  EXPECT_TRUE(vdso_smaps->ContainsFlag("rd"));
  EXPECT_TRUE(vdso_smaps->ContainsFlag("ex"));
  EXPECT_TRUE(vdso_smaps->ContainsFlag("mr"));
  EXPECT_TRUE(vdso_smaps->ContainsFlag("mw"));
  EXPECT_TRUE(vdso_smaps->ContainsFlag("me"));
  EXPECT_TRUE(vdso_smaps->ContainsFlag("de"));
  EXPECT_FALSE(vdso_smaps->ContainsFlag("dd"));

  for (const auto& vvar : vvar_mappings_) {
    EXPECT_EQ(vvar.perms, "r--p");
    auto vvar_smaps = test_helper::find_memory_mapping_ext(vvar.start, smaps);
    ASSERT_NE(vvar_smaps, std::nullopt);
    EXPECT_TRUE(vvar_smaps->ContainsFlag("rd"));
    EXPECT_TRUE(vvar_smaps->ContainsFlag("mr"));
    EXPECT_TRUE(vvar_smaps->ContainsFlag("de"));
    if (ExpectsInitialVvarDontDump()) {
      EXPECT_TRUE(vvar_smaps->ContainsFlag("dd"));
    }
    EXPECT_FALSE(vvar_smaps->ContainsFlag("mw"));
    EXPECT_FALSE(vvar_smaps->ContainsFlag("me"));
  }
}

TEST_F(VdsoProcTest, VvarAndVdsoCannotBeExpandedOrDontUnmapped) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  auto check_cannot_expand_or_dontunmap = [&] {
    for (const auto& vvar : vvar_mappings_) {
      void* start = reinterpret_cast<void*>(vvar.start);
      void* last_page = reinterpret_cast<void*>(vvar.end - page_size);
      const size_t size = static_cast<size_t>(vvar.end - vvar.start);

      // Expanding the first page, last page, or full [vvar] mapping must fail with EFAULT.
      EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(start, page_size, 2 * page_size, 0)),
                  SyscallFailsWithErrno(EFAULT));
      EXPECT_THAT(
          reinterpret_cast<intptr_t>(mremap(start, page_size, 2 * page_size, MREMAP_MAYMOVE)),
          SyscallFailsWithErrno(EFAULT));
      EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(last_page, page_size, 2 * page_size, 0)),
                  SyscallFailsWithErrno(EFAULT));
      EXPECT_THAT(
          reinterpret_cast<intptr_t>(mremap(last_page, page_size, 2 * page_size, MREMAP_MAYMOVE)),
          SyscallFailsWithErrno(EFAULT));
      EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(start, size, size + page_size, 0)),
                  SyscallFailsWithErrno(EFAULT));
      EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(start, size, size + page_size, MREMAP_MAYMOVE)),
                  SyscallFailsWithErrno(EFAULT));

      auto dst = ASSERT_RESULT_SUCCESS_AND_RETURN(
          test_helper::ScopedMMap::MMapAnon(size + page_size, PROT_NONE));
      EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(start, size, size + page_size,
                                                    MREMAP_MAYMOVE | MREMAP_FIXED, dst.mapping())),
                  SyscallFailsWithErrno(EFAULT));
      dst.Unmap();

      // MREMAP_DONTUNMAP on [vvar] must fail with EINVAL.
      EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(last_page, page_size, page_size,
                                                    MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr)),
                  SyscallFailsWithErrno(EINVAL));
      EXPECT_THAT(reinterpret_cast<intptr_t>(
                      mremap(start, size, size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr)),
                  SyscallFailsWithErrno(EINVAL));

      auto dontunmap_dst =
          ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(size, PROT_READ));
      EXPECT_THAT(reinterpret_cast<intptr_t>(
                      mremap(start, size, size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP | MREMAP_FIXED,
                             dontunmap_dst.mapping())),
                  SyscallFailsWithErrno(EINVAL));
      if (test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 17)) {
        // Starnix and Linux >= 6.17 reject MREMAP_DONTUNMAP on VM_DONTEXPAND mappings before
        // unmapping the fixed destination; older Linux kernels (such as Machina's 6.6 guest)
        // unmap the destination range in mremap_to() before vma_to_resize() checks VM_DONTEXPAND
        // and returns EINVAL.
        EXPECT_TRUE(test_helper::TryRead(dontunmap_dst.address()));
      } else {
        EXPECT_FALSE(test_helper::TryRead(dontunmap_dst.address()));
      }
    }

    // Expanding or MREMAP_DONTUNMAP on [vdso] must likewise fail cleanly.
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mremap(vdso_base_, vdso_size_, vdso_size_ + page_size, 0)),
        SyscallFailsWithErrno(EFAULT));
    EXPECT_THAT(reinterpret_cast<intptr_t>(
                    mremap(vdso_base_, vdso_size_, vdso_size_ + page_size, MREMAP_MAYMOVE)),
                SyscallFailsWithErrno(EFAULT));
    EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(vdso_base_, vdso_size_, vdso_size_,
                                                  MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr)),
                SyscallFailsWithErrno(EINVAL));
  };

  test_helper::ForkHelper helper;
  // Test immediately after fork (while mappings are lazily materialized in Starnix), then
  // materialize via clock_gettime() and /proc/self/smaps and repeat.
  helper.RunInForkedProcess([&] {
    check_cannot_expand_or_dontunmap();

    struct timespec ts = {};
    ASSERT_THAT(clock_gettime(CLOCK_REALTIME, &ts), SyscallSucceeds());
    std::string smaps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));

    check_cannot_expand_or_dontunmap();

    test_helper::ForkHelper grandchild_helper;
    grandchild_helper.RunInForkedProcess([&] {
      std::string grandchild_smaps;
      ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &grandchild_smaps));
      struct timespec grandchild_ts = {};
      ASSERT_THAT(clock_gettime(CLOCK_REALTIME, &grandchild_ts), SyscallSucceeds());
    });
    EXPECT_TRUE(grandchild_helper.WaitForChildren());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, VvarCanBeRemappedMovedAndForked) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // Use the last [vvar] mapping (on Starnix this is the memory-mapped UTC clock page).
  const auto& last_vvar = vvar_mappings_.back();
  void* vvar_start = reinterpret_cast<void*>(last_vvar.start);
  const size_t vvar_size = static_cast<size_t>(last_vvar.end - last_vvar.start);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    auto dst =
        ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(vvar_size, PROT_NONE));
    void* moved =
        mremap(vvar_start, vvar_size, vvar_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst.mapping());
    ASSERT_EQ(moved, dst.mapping()) << strerror(errno);

    // Moving [vvar] preserves DONT_EXPAND.
    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mremap(moved, vvar_size, vvar_size + page_size, MREMAP_MAYMOVE)),
        SyscallFailsWithErrno(EFAULT));
    EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(moved, vvar_size, vvar_size,
                                                  MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr)),
                SyscallFailsWithErrno(EINVAL));

    // Forking and reading /proc/self/smaps after moving [vvar] must succeed cleanly.
    test_helper::ForkHelper moved_child_helper;
    moved_child_helper.RunInForkedProcess([&] {
      std::string smaps;
      ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
      auto moved_smaps =
          test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(moved), smaps);
      ASSERT_NE(moved_smaps, std::nullopt);
      EXPECT_TRUE(moved_smaps->ContainsFlag("de"));
      if (ExpectsInitialVvarDontDump()) {
        EXPECT_TRUE(moved_smaps->ContainsFlag("dd"));
      }
    });
    EXPECT_TRUE(moved_child_helper.WaitForChildren());

    // Unmapping the moved [vvar] and forking must also succeed cleanly.
    dst.Unmap();
    test_helper::ForkHelper unmapped_child_helper;
    unmapped_child_helper.RunInForkedProcess([&] {
      std::string smaps;
      ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
      EXPECT_EQ(test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(moved), smaps),
                std::nullopt);
    });
    EXPECT_TRUE(unmapped_child_helper.WaitForChildren());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, MadvisePartialSplitRejected) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  // Run in a forked child so setting `dc` on `[vvar]` and `[vdso]` does not leak to other tests.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    auto check_split_rejected = [&](uintptr_t start_addr, size_t size, bool check_dofork) {
      void* start = reinterpret_cast<void*>(start_addr);
      if (size > page_size) {
        EXPECT_THAT(madvise(start, page_size, MADV_DONTFORK), SyscallFailsWithErrno(EINVAL));
        ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(start_addr, "dc", false, size));
      }
      ASSERT_THAT(madvise(start, size, MADV_DONTFORK), SyscallSucceeds());
      if (size > page_size) {
        EXPECT_THAT(madvise(start, page_size, MADV_DONTFORK), SyscallSucceeds());
      }
      ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(start_addr, "dc", true, size));
      if (check_dofork) {
        // MADV_DOFORK is rejected on non-expandable special mappings (`[vvar]` and, on Starnix
        // and newer Linux kernels, `[vdso]`).
        EXPECT_THAT(madvise(start, size, MADV_DOFORK), SyscallFailsWithErrno(EINVAL));
        ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(start_addr, "dc", true, size));
      }
    };

    for (const auto& vvar : vvar_mappings_) {
      ASSERT_NO_FATAL_FAILURE(check_split_rejected(
          vvar.start, static_cast<size_t>(vvar.end - vvar.start), /*check_dofork=*/true));
    }

    // Older Linux kernels (e.g. 6.6) allow MADV_DOFORK on `[vdso]`; Starnix rejects it on all
    // `DONT_EXPAND` mappings.
    ASSERT_NO_FATAL_FAILURE(check_split_rejected(reinterpret_cast<uintptr_t>(vdso_base_),
                                                 vdso_size_,
                                                 /*check_dofork=*/test_helper::IsStarnix()));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(VdsoProcTest, MadviseDontDumpAndDoDump) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  // Run in a forked child so setting `dd` on `[vdso]` does not leak to other tests.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    for (const auto& vvar : vvar_mappings_) {
      void* start = reinterpret_cast<void*>(vvar.start);
      const size_t size = static_cast<size_t>(vvar.end - vvar.start);

      EXPECT_THAT(madvise(start, 0, MADV_DODUMP), SyscallSucceeds());
      EXPECT_THAT(madvise(start, size, MADV_DODUMP), SyscallFailsWithErrno(EINVAL));
      EXPECT_THAT(madvise(start, size, MADV_DONTDUMP), SyscallSucceeds());
      if (size > page_size) {
        EXPECT_THAT(madvise(start, page_size, MADV_DONTDUMP), SyscallSucceeds());
        EXPECT_THAT(madvise(start, page_size, MADV_DODUMP), SyscallFailsWithErrno(EINVAL));
      }
      ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(vvar.start, "dd", true, size));
    }

    // Fresh `[vdso]` rejects MADV_DODUMP and rejects partial MADV_DONTDUMP (cannot be split).
    EXPECT_THAT(madvise(vdso_base_, 0, MADV_DODUMP), SyscallSucceeds());
    EXPECT_THAT(madvise(vdso_base_, vdso_size_, MADV_DODUMP), SyscallFailsWithErrno(EINVAL));
    if (vdso_size_ > page_size) {
      EXPECT_THAT(madvise(vdso_base_, page_size, MADV_DONTDUMP), SyscallFailsWithErrno(EINVAL));
      ASSERT_NO_FATAL_FAILURE(
          ExpectSmapsFlag(reinterpret_cast<uintptr_t>(vdso_base_), "dd", false, vdso_size_));
    }

    // Full MADV_DONTDUMP succeeds, subsequent partial MADV_DONTDUMP is a no-op, and MADV_DODUMP
    // remains rejected.
    ASSERT_THAT(madvise(vdso_base_, vdso_size_, MADV_DONTDUMP), SyscallSucceeds());
    if (vdso_size_ > page_size) {
      EXPECT_THAT(madvise(vdso_base_, page_size, MADV_DONTDUMP), SyscallSucceeds());
    }
    EXPECT_THAT(madvise(vdso_base_, vdso_size_, MADV_DODUMP), SyscallFailsWithErrno(EINVAL));

    ASSERT_NO_FATAL_FAILURE(
        ExpectSmapsFlag(reinterpret_cast<uintptr_t>(vdso_base_), "dd", true, vdso_size_));

    // MADV_DODUMP spanning a normal mapping + `[vvar]` clears `dd` on the normal mapping before
    // failing with EINVAL on `[vvar]`.
    const auto& last_vvar = vvar_mappings_.back();
    const size_t last_vvar_size = static_cast<size_t>(last_vvar.end - last_vvar.start);
    auto span = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size + last_vvar_size, PROT_READ | PROT_WRITE));
    void* moved = mremap(reinterpret_cast<void*>(last_vvar.start), last_vvar_size, last_vvar_size,
                         MREMAP_MAYMOVE | MREMAP_FIXED, span.at(page_size));
    ASSERT_EQ(moved, span.at(page_size)) << strerror(errno);

    ASSERT_THAT(madvise(span.at(0), page_size, MADV_DONTDUMP), SyscallSucceeds());
    EXPECT_THAT(madvise(span.at(0), page_size + last_vvar_size, MADV_DODUMP),
                SyscallFailsWithErrno(EINVAL));
    ASSERT_NO_FATAL_FAILURE(ExpectSmapsFlag(span.address(), "dd", false));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}
