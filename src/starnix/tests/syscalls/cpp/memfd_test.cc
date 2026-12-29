// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

#include <string>
#include <string_view>

#include <linux/memfd.h>

// Must be included after <linux/*.h> to avoid conflicts between Bionic UAPI and glibc headers.
// TODO(b/307959737): Build these tests without glibc.
#include <sys/mman.h>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "fault_test.h"
#include "fault_test_suite.h"
#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#if !defined(__NR_memfd_create)
#if defined(__x86_64__)
#define __NR_memfd_create 319
#elif defined(__aarch64__) || defined(__riscv)
#define __NR_memfd_create 279
#else
#error Add support for this architecture
#endif
#endif  // !defined(__NR_memfd_create)

#if !defined(MFD_ALLOW_SEALING)
#define MFD_ALLOW_SEALING 0x0002U
#endif

#if !defined(MFD_NOEXEC_SEAL)
#define MFD_NOEXEC_SEAL 0x0008U
#endif

#if !defined(MFD_EXEC)
#define MFD_EXEC 0x0010U
#endif

#ifndef F_SEAL_SHRINK
#define F_SEAL_SHRINK 0x0002
#endif

#ifndef F_SEAL_GROW
#define F_SEAL_GROW 0x0004
#endif

#if !defined(F_SEAL_WRITE)
#define F_SEAL_WRITE 0x0008
#endif

#if !defined(F_SEAL_FUTURE_WRITE)
#define F_SEAL_FUTURE_WRITE 0x0010
#endif

#if !defined(F_ADD_SEALS)
#define F_ADD_SEALS 1033
#endif

#ifndef F_GET_SEALS
#define F_GET_SEALS 1034
#endif

#if !defined(F_SEAL_EXEC)
#define F_SEAL_EXEC 0x0020
#endif

namespace {

int CreateMemFd() {
  return static_cast<int>(syscall(__NR_memfd_create, "test_memfd", MFD_ALLOW_SEALING));
}

void ExpectExecveatFails(int fd, int expected_errno) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    char* const argv[] = {const_cast<char*>("memfd"), nullptr};
    char* const envp[] = {nullptr};
    EXPECT_THAT(syscall(SYS_execveat, fd, "", argv, envp, AT_EMPTY_PATH),
                SyscallFailsWithErrno(expected_errno));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

const int kPageSize = 4096;

class MemfdTest : public ::testing::Test {
  void SetUp() override { ASSERT_TRUE(fd_ = fbl::unique_fd(CreateMemFd())) << strerror(errno); }

  void TearDown() override {
    if (addr_ != MAP_FAILED) {
      ASSERT_EQ(munmap(addr_, kPageSize), 0);
    }
    fd_.reset();
  }

 protected:
  fbl::unique_fd fd_;
  void* addr_ = MAP_FAILED;
};

// These tests currently test only `F_SEAL_FUTURE_WRITE`. `F_SEAL_WRITE` is covered
// by GVisor tests.
TEST_F(MemfdTest, SealFutureWriteThenMmap) {
  ASSERT_EQ(fcntl(fd_.get(), F_ADD_SEALS, F_SEAL_FUTURE_WRITE), 0);

  // Readable shared mapping succeeds even when created from writable FD, omits `mw` in smaps, and
  // rejects `mprotect(PROT_WRITE)` with `EACCES`.
  addr_ = mmap(0, kPageSize, PROT_READ, MAP_SHARED, fd_.get(), 0);
  ASSERT_NE(addr_, MAP_FAILED);

  auto priv_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, kPageSize, PROT_READ, MAP_PRIVATE, fd_.get(), 0));

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
  auto shared_smaps =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(addr_), smaps);
  ASSERT_NE(shared_smaps, std::nullopt);
  EXPECT_FALSE(shared_smaps->ContainsFlag("mw"));
  EXPECT_TRUE(shared_smaps->ContainsFlag("sh"));
  EXPECT_TRUE(shared_smaps->ContainsFlag("ms"));

  auto priv_smaps =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(priv_map.mapping()), smaps);
  ASSERT_NE(priv_smaps, std::nullopt);
  EXPECT_TRUE(priv_smaps->ContainsFlag("mw"));

  EXPECT_THAT(mprotect(addr_, kPageSize, PROT_READ | PROT_WRITE), SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(mprotect(priv_map.mapping(), kPageSize, PROT_READ | PROT_WRITE), SyscallSucceeds());
}

TEST_F(MemfdTest, MmapThenSealFutureWrite) {
  addr_ = mmap(0, kPageSize, PROT_READ, MAP_SHARED, fd_.get(), 0);
  ASSERT_NE(addr_, MAP_FAILED);

  ASSERT_EQ(fcntl(fd_.get(), F_ADD_SEALS, F_SEAL_FUTURE_WRITE), 0);

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
  auto shared_smaps =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(addr_), smaps);
  ASSERT_NE(shared_smaps, std::nullopt);
  EXPECT_TRUE(shared_smaps->ContainsFlag("mw"));
  EXPECT_TRUE(shared_smaps->ContainsFlag("sh"));

  // `mprotect()` still succeed since the mapping was created before the seal.
  ASSERT_EQ(mprotect(addr_, kPageSize, PROT_READ | PROT_WRITE), 0);
}

TEST_F(MemfdTest, MapExecPrivateThenSealExec) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  int raw_fd = test_helper::MemFdCreate("seal_exec_preserve", MFD_EXEC | MFD_ALLOW_SEALING);
  if (raw_fd < 0 && errno == EINVAL && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Kernel does not support MFD_EXEC";
  }
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);
  ASSERT_THAT(ftruncate(fd.get(), static_cast<off_t>(page_size)), SyscallSucceeds());

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & 0777u, 0777u);

  auto active_exec = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd.get(), 0));

  // Clear execute mode bits before adding `F_SEAL_EXEC`: on Linux, `F_SEAL_EXEC` prevents `chmod`
  // from modifying execute bits (and only adds write/size seals if execute bits are still set),
  // without restricting `mmap(PROT_EXEC)`, `/proc/self/smaps` `me`, or `mprotect(PROT_EXEC)`.
  ASSERT_THAT(fchmod(fd.get(), 0666), SyscallSucceeds());
  if (fcntl(fd.get(), F_ADD_SEALS, F_SEAL_EXEC) != 0) {
    if (errno == EINVAL && !test_helper::IsStarnix()) {
      GTEST_SKIP() << "Kernel does not support F_SEAL_EXEC";
    }
    FAIL() << "F_ADD_SEALS(F_SEAL_EXEC) failed: " << strerror(errno);
  }
  EXPECT_EQ(fcntl(fd.get(), F_GET_SEALS), F_SEAL_EXEC);
  EXPECT_THAT(fchmod(fd.get(), 0777), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(fchmod(fd.get(), 0600), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectExecveatFails(fd.get(), EACCES));

  auto expect_smaps_me = [](void* addr) {
    std::string smaps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
    auto entry = test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(addr), smaps);
    ASSERT_NE(entry, std::nullopt);
    EXPECT_TRUE(entry->ContainsFlag("me"));
  };

  ASSERT_NO_FATAL_FAILURE(expect_smaps_me(active_exec.mapping()));
  ASSERT_THAT(mprotect(active_exec.mapping(), page_size, PROT_READ), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_smaps_me(active_exec.mapping()));
  ASSERT_THAT(mprotect(active_exec.mapping(), page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());

  for (int flags : {MAP_PRIVATE, MAP_SHARED}) {
    SCOPED_TRACE(flags);
    auto fresh_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, flags, fd.get(), 0));
    ASSERT_NO_FATAL_FAILURE(expect_smaps_me(fresh_ro.mapping()));
    EXPECT_THAT(mprotect(fresh_ro.mapping(), page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_EXEC, flags,
                                              fd.get(), 0),
                SyscallResultIsOk());
  }
}

// These tests currently test `F_SEAL_FUTURE_WRITE`. `F_SEAL_WRITE` is covered
// by GVisor tests.
TEST_F(MemfdTest, MapWritableThenSealFutureWrite) {
  addr_ = mmap(0, kPageSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd_.get(), 0);
  ASSERT_NE(addr_, MAP_FAILED);

  // `F_SEAL_FUTURE_WRITE` should still succeed when there are writable mappings.
  ASSERT_EQ(fcntl(fd_.get(), F_ADD_SEALS, F_SEAL_FUTURE_WRITE), 0);
}

TEST_F(MemfdTest, SealWriteBlocksSharedReadMmap) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  ASSERT_EQ(ftruncate(fd_.get(), static_cast<off_t>(page_size)), 0) << strerror(errno);
  ASSERT_EQ(fcntl(fd_.get(), F_ADD_SEALS, F_SEAL_WRITE), 0) << strerror(errno);

  // `F_SEAL_WRITE` always blocks writable shared mappings on a writable fd.
  void* shared_rw = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd_.get(), 0);
  EXPECT_EQ(shared_rw, MAP_FAILED);
  EXPECT_EQ(errno, EPERM);
  if (shared_rw != MAP_FAILED) {
    ASSERT_EQ(munmap(shared_rw, page_size), 0) << strerror(errno);
  }

  // Depending on Linux kernel version, `F_SEAL_WRITE` either rejects read-only `MAP_SHARED`
  // mappings on a writable fd with `EPERM`, or permits the mapping while clearing write upgrade
  // permission so `mprotect(PROT_WRITE)` fails with `EACCES`.
  void* shared_ro = mmap(nullptr, page_size, PROT_READ, MAP_SHARED, fd_.get(), 0);
  if (shared_ro == MAP_FAILED) {
    EXPECT_EQ(errno, EPERM);
  } else {
    EXPECT_EQ(mprotect(shared_ro, page_size, PROT_READ | PROT_WRITE), -1);
    EXPECT_EQ(errno, EACCES);
    ASSERT_EQ(munmap(shared_ro, page_size), 0) << strerror(errno);
  }

  // Copy-on-write private mappings still succeed and can be upgraded to writable.
  void* priv = mmap(nullptr, page_size, PROT_READ, MAP_PRIVATE, fd_.get(), 0);
  ASSERT_NE(priv, MAP_FAILED) << strerror(errno);
  auto unmap_priv = fit::defer([&] { EXPECT_EQ(munmap(priv, page_size), 0) << strerror(errno); });
  ASSERT_EQ(mprotect(priv, page_size, PROT_READ | PROT_WRITE), 0) << strerror(errno);
  *static_cast<volatile char*>(priv) = 'x';
  EXPECT_EQ(*static_cast<volatile char*>(priv), 'x');

  char file_byte = 0;
  ASSERT_EQ(pread(fd_.get(), &file_byte, sizeof(file_byte), 0), 1) << strerror(errno);
  EXPECT_EQ(file_byte, 0);
}

TEST_F(MemfdTest, ChmodWithNOEXEC) {
  int raw_fd = test_helper::MemFdCreate("memfd_no_exec", MFD_NOEXEC_SEAL);
  if (raw_fd < 0 && errno == EINVAL && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Kernel does not support MFD_NOEXEC_SEAL";
  }
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & 0777u, 0666u);
  EXPECT_EQ(fcntl(fd.get(), F_GET_SEALS), F_SEAL_EXEC);

  // Executing an `MFD_NOEXEC_SEAL` memfd fails with `EACCES` because its mode lacks execute bits.
  ASSERT_NO_FATAL_FAILURE(ExpectExecveatFails(fd.get(), EACCES));

  // Reopening an `MFD_EXEC` memfd `O_RDONLY` and closing the writable fd lets `execveat` pass
  // permission and write-guard checks and reach format validation (`ENOEXEC` for an empty memfd).
  int raw_exec_fd = test_helper::MemFdCreate("memfd_exec_check", MFD_EXEC);
  ASSERT_THAT(raw_exec_fd, SyscallSucceeds());
  fbl::unique_fd exec_rw_fd(raw_exec_fd);
  fbl::unique_fd exec_ro_fd(
      open(("/proc/self/fd/" + std::to_string(exec_rw_fd.get())).c_str(), O_RDONLY));
  ASSERT_TRUE(exec_ro_fd.is_valid()) << strerror(errno);
  exec_rw_fd.reset();
  ASSERT_NO_FATAL_FAILURE(ExpectExecveatFails(exec_ro_fd.get(), ENOEXEC));

  // Setting the memfd that has the exec seal to executable should fail, while non-exec mode
  // changes still succeed.
  EXPECT_THAT(fchmod(fd.get(), S_IRWXU | S_IRWXG | S_IRWXO), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(fchmod(fd.get(), 0600), SyscallSucceeds());

  // Setting the memfd that does not have the exec seal to executable should succeed.
  EXPECT_THAT(fchmod(fd_.get(), S_IRWXU | S_IRWXG | S_IRWXO), SyscallSucceeds());
}

TEST_F(MemfdTest, MapExecutableWithNOEXEC) {
  EXPECT_THAT(test_helper::MemFdCreate("memfd_both", MFD_NOEXEC_SEAL | MFD_EXEC),
              SyscallFailsWithErrno(EINVAL));

  int raw_fd = test_helper::MemFdCreate("memfd_no_exec", MFD_NOEXEC_SEAL);
  if (raw_fd < 0 && errno == EINVAL && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Kernel does not support MFD_NOEXEC_SEAL";
  }
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  // On Linux, `MFD_NOEXEC_SEAL` clears execute mode bits and seals `chmod` via `F_SEAL_EXEC`,
  // without blocking `mmap(PROT_EXEC)`.
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, kPageSize, PROT_READ | PROT_WRITE | PROT_EXEC,
                                            MAP_SHARED, fd.get(), 0),
              SyscallResultIsOk());

  // Map the default memfd that does not have the exec seal.
  addr_ = mmap(0, kPageSize, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_SHARED, fd_.get(), 0);
  ASSERT_NE(addr_, MAP_FAILED);
}

TEST_F(MemfdTest, MapNonExecutableWithNOEXEC) {
  int raw_fd = test_helper::MemFdCreate("memfd_no_exec", MFD_NOEXEC_SEAL);
  if (raw_fd < 0 && errno == EINVAL && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Kernel does not support MFD_NOEXEC_SEAL";
  }
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);
  addr_ = mmap(0, kPageSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
  ASSERT_NE(addr_, MAP_FAILED);
}

TEST_F(MemfdTest, CreateExecutableAddSealExecWithWritableMappingReturnsBusy) {
  int raw_fd = test_helper::MemFdCreate("memfd_exec_busy", MFD_EXEC | MFD_ALLOW_SEALING);
  if (raw_fd < 0 && errno == EINVAL && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Kernel does not support MFD_EXEC";
  }
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  // Adding `F_SEAL_EXEC` while execute bits are set expands to include `F_SEAL_WRITE`, so an
  // active writable `MAP_SHARED` mapping causes `F_ADD_SEALS(F_SEAL_EXEC)` to fail with `EBUSY`.
  auto rw_shared = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, kPageSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0));
  int seal_res = fcntl(fd.get(), F_ADD_SEALS, F_SEAL_EXEC);
  if (seal_res == -1 && errno == EINVAL && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Kernel does not support F_SEAL_EXEC";
  }
  EXPECT_EQ(seal_res, -1);
  EXPECT_EQ(errno, EBUSY);
}

TEST_F(MemfdTest, CreateExecutableThenSealThenMap) {
  int raw_fd = test_helper::MemFdCreate("memfd_exec", MFD_EXEC | MFD_ALLOW_SEALING);
  if (raw_fd < 0 && errno == EINVAL && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Kernel does not support MFD_EXEC";
  }
  ASSERT_THAT(raw_fd, SyscallSucceeds());
  fbl::unique_fd fd(raw_fd);

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & 0777u, 0777u);

  if (fcntl(fd.get(), F_ADD_SEALS, F_SEAL_EXEC) != 0) {
    if (errno == EINVAL && !test_helper::IsStarnix()) {
      GTEST_SKIP() << "Kernel does not support F_SEAL_EXEC";
    }
    FAIL() << "F_ADD_SEALS(F_SEAL_EXEC) failed: " << strerror(errno);
  }
  EXPECT_EQ(fcntl(fd.get(), F_GET_SEALS),
            F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE | F_SEAL_EXEC);

  // Writable shared mappings fail with `EPERM` due to `F_SEAL_WRITE`, while executable private
  // mappings and read-only shared mappings still succeed.
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, kPageSize, PROT_READ | PROT_WRITE | PROT_EXEC,
                                            MAP_SHARED, fd.get(), 0),
              SyscallResultIsErrno(EPERM));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, kPageSize, PROT_READ | PROT_EXEC, MAP_PRIVATE,
                                            fd.get(), 0),
              SyscallResultIsOk());
  fbl::unique_fd ro_fd(open(("/proc/self/fd/" + std::to_string(fd.get())).c_str(), O_RDONLY));
  ASSERT_TRUE(ro_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, kPageSize, PROT_READ | PROT_EXEC, MAP_SHARED,
                                            ro_fd.get(), 0),
              SyscallResultIsOk());

  // Changing execute bits fails with `EPERM`, while non-exec mode changes succeed.
  EXPECT_THAT(fchmod(fd.get(), 0666), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(fchmod(fd.get(), 0555), SyscallSucceeds());
}

TEST_F(MemfdTest, OpenTruncRespectsShrinkSeal) {
  // Opening a 0-byte shrink-sealed memfd with O_TRUNC succeeds because the size does not decrease.
  ASSERT_THAT(fcntl(fd_.get(), F_ADD_SEALS, F_SEAL_SHRINK), SyscallSucceeds());
  std::string empty_path = "/proc/self/fd/" + std::to_string(fd_.get());
  {
    fbl::unique_fd reopened(open(empty_path.c_str(), O_RDWR | O_TRUNC));
    EXPECT_THAT(reopened.get(), SyscallSucceeds());
  }
  {
    fbl::unique_fd reopened(open(empty_path.c_str(), O_RDONLY | O_TRUNC));
    EXPECT_THAT(reopened.get(), SyscallSucceeds());
  }

  // Opening a non-empty shrink-sealed memfd with O_TRUNC fails with EPERM and preserves its data.
  fbl::unique_fd nonempty(CreateMemFd());
  ASSERT_THAT(nonempty.get(), SyscallSucceeds());
  constexpr std::string_view kPayload = "payload";
  ASSERT_THAT(write(nonempty.get(), kPayload.data(), kPayload.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
  ASSERT_THAT(fcntl(nonempty.get(), F_ADD_SEALS, F_SEAL_SHRINK), SyscallSucceeds());

  std::string nonempty_path = "/proc/self/fd/" + std::to_string(nonempty.get());
  EXPECT_THAT(open(nonempty_path.c_str(), O_RDWR | O_TRUNC), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(open(nonempty_path.c_str(), O_RDONLY | O_TRUNC), SyscallFailsWithErrno(EPERM));

  struct stat st{};
  ASSERT_THAT(fstat(nonempty.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kPayload.size()));
  char buf[16] = {};
  ssize_t n = pread(nonempty.get(), buf, sizeof(buf), 0);
  ASSERT_THAT(n, SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
  EXPECT_EQ(std::string_view(buf, static_cast<size_t>(n)), kPayload);
}

TEST_F(MemfdTest, InitialLinkCountIsZero) {
  auto expect_zero_nlink = [](int fd) {
    struct stat st = {};
    ASSERT_THAT(fstat(fd, &st), SyscallSucceeds());
    EXPECT_EQ(st.st_nlink, 0u);
  };

  // Fixture-created memfd uses MFD_ALLOW_SEALING.
  ASSERT_NO_FATAL_FAILURE(expect_zero_nlink(fd_.get()));

  for (unsigned int flags : {0u, MFD_CLOEXEC | MFD_ALLOW_SEALING}) {
    SCOPED_TRACE(flags);
    fbl::unique_fd fd(test_helper::MemFdCreate("memfd_nlink", flags));
    ASSERT_THAT(fd.get(), SyscallSucceeds()) << "flags=" << flags;
    ASSERT_NO_FATAL_FAILURE(expect_zero_nlink(fd.get()));
  }

  for (unsigned int flags : {MFD_NOEXEC_SEAL, MFD_EXEC}) {
    SCOPED_TRACE(flags);
    int raw_fd = test_helper::MemFdCreate("memfd_nlink_exec", flags);
    if (raw_fd < 0 && errno == EINVAL && !test_helper::IsStarnix()) {
      continue;
    }
    ASSERT_THAT(raw_fd, SyscallSucceeds()) << "flags=" << flags;
    fbl::unique_fd fd(raw_fd);
    ASSERT_NO_FATAL_FAILURE(expect_zero_nlink(fd.get()));
  }
}

INSTANTIATE_TEST_SUITE_P(MemfdFaultTest, FaultFileTest, ::testing::Values(CreateMemFd));

}  // namespace
