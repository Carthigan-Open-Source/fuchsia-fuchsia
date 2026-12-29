// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <elf.h>
#include <fcntl.h>
#include <sys/fsuid.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <ios>
#include <limits>
#include <optional>
#include <span>
#include <string>
#include <vector>

#include <fbl/unique_fd.h>

#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr int kOutputFd = 100;
constexpr uid_t kTestUid = 65533;
constexpr gid_t kTestGid = 65534;

std::string GetCredsBinaryPath() {
  return test_helper::GetTestResourcePath("print_uid_gid_exec_child");
}

std::string GetExecChildBinaryPath() {
  return test_helper::GetTestResourcePath("exec_test_exec_child");
}

template <typename ExecFn>
void RunExecChildAndVerifyReport(ExecFn&& do_exec, const std::string& expected_argv0) {
  std::string binary = GetExecChildBinaryPath();
  test_helper::ScopedPipe report_pipe;
  ASSERT_TRUE(report_pipe.ReadSide().is_valid());
  ASSERT_TRUE(report_pipe.WriteSide().is_valid());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    report_pipe.ReadSide().reset();
    if (report_pipe.WriteSide().get() != kOutputFd) {
      SAFE_SYSCALL(dup2(report_pipe.WriteSide().get(), kOutputFd));
      report_pipe.WriteSide().reset();
    }
    char marker_env[] = "EXEC_TEST_MARKER=preserved";
    char* const envp[] = {marker_env, nullptr};
    do_exec(binary.c_str(), envp);
    perror("exec");
    _exit(EXIT_FAILURE);
  });

  report_pipe.WriteSide().reset();
  std::string output;
  ASSERT_TRUE(files::ReadFileDescriptorToString(report_pipe.ReadSide().get(), &output));
  ASSERT_TRUE(helper.WaitForChildren());

  const std::string expected =
      "argc=1\nhas_argv0=1\nargv0=[" + expected_argv0 + "]\nargv_terminated=1\nmarker=preserved\n";
  EXPECT_EQ(output, expected);
}

#if defined(__LP64__)
using ElfEhdr = Elf64_Ehdr;
using ElfPhdr = Elf64_Phdr;
constexpr uint8_t kElfClass = ELFCLASS64;
#else
using ElfEhdr = Elf32_Ehdr;
using ElfPhdr = Elf32_Phdr;
constexpr uint8_t kElfClass = ELFCLASS32;
#endif

#if defined(__x86_64__)
constexpr uint16_t kElfMachine = EM_X86_64;
#elif defined(__i386__)
constexpr uint16_t kElfMachine = EM_386;
#elif defined(__aarch64__)
constexpr uint16_t kElfMachine = EM_AARCH64;
#elif defined(__riscv)
constexpr uint16_t kElfMachine = EM_RISCV;
#endif

struct TestElfOptions {
  uint16_t elf_type = ET_EXEC;
  uint64_t entry = 0;
  uint64_t code_offset = 0;
  std::span<const uint8_t> code;
  size_t file_size = 0;
};

test_helper::ScopedTempFD CreateTestElf(const std::vector<ElfPhdr>& phdrs,
                                        const TestElfOptions& options = {}) {
  ElfEhdr ehdr = {};
  ehdr.e_ident[EI_MAG0] = ELFMAG0;
  ehdr.e_ident[EI_MAG1] = ELFMAG1;
  ehdr.e_ident[EI_MAG2] = ELFMAG2;
  ehdr.e_ident[EI_MAG3] = ELFMAG3;
  ehdr.e_ident[EI_CLASS] = kElfClass;
  ehdr.e_ident[EI_DATA] = ELFDATA2LSB;
  ehdr.e_ident[EI_VERSION] = EV_CURRENT;
  ehdr.e_type = options.elf_type;
  ehdr.e_machine = kElfMachine;
  ehdr.e_version = EV_CURRENT;
  ehdr.e_entry = static_cast<decltype(ehdr.e_entry)>(options.entry);
  ehdr.e_phoff = sizeof(ehdr);
  ehdr.e_ehsize = sizeof(ehdr);
  ehdr.e_phentsize = sizeof(ElfPhdr);
  ehdr.e_phnum = static_cast<uint16_t>(phdrs.size());

  const size_t headers_size = sizeof(ehdr) + (phdrs.size() * sizeof(ElfPhdr));
  const size_t image_size = std::max(options.file_size, headers_size);
  std::vector<uint8_t> image(image_size, 0);
  std::memcpy(image.data(), &ehdr, sizeof(ehdr));
  if (!phdrs.empty()) {
    std::memcpy(image.data() + sizeof(ehdr), phdrs.data(), phdrs.size() * sizeof(ElfPhdr));
  }
  if (!options.code.empty()) {
    if (options.code_offset < headers_size || options.code_offset > image.size() ||
        options.code.size() > image.size() - options.code_offset) {
      ADD_FAILURE() << "Invalid code placement in test ELF: code_offset=" << options.code_offset
                    << ", code_size=" << options.code.size() << ", headers_size=" << headers_size
                    << ", image_size=" << image.size();
      test_helper::ScopedTempFD temp_file;
      temp_file.fd_.reset();
      return temp_file;
    }
    std::memcpy(image.data() + options.code_offset, options.code.data(), options.code.size());
  }

  test_helper::ScopedTempFD temp_file;
  EXPECT_TRUE(temp_file.is_valid());
  SAFE_SYSCALL(fchmod(temp_file.fd(), 0755));
  EXPECT_EQ(write(temp_file.fd(), image.data(), image.size()), static_cast<ssize_t>(image.size()));
  temp_file.fd_.reset();
  return temp_file;
}

#if defined(__x86_64__) || defined(__aarch64__) || (defined(__riscv) && __riscv_xlen == 64)
constexpr uint64_t kMinimalElfCodeVaddr = 0x400000;
constexpr uint64_t kMinimalElfCodeOffset = 0x200;
constexpr uint64_t kBrkGrowthBytes = 0x100;
// Lowered finite RLIMIT_DATA with headroom for the initial stack plus one heap page across
// 4 KiB, 16 KiB, and 64 KiB page sizes so `brk(cur + 0x100)` succeeds on both Linux and Starnix.
constexpr rlim_t kGrowthDataRlimit = rlim_t{1024} * 1024;
// Tight RLIMIT_DATA so top-page `brk.base + rlimit_data` arithmetic stays within 64 bits.
constexpr rlim_t kTopPageDataRlimit = 0x400;

// Minimal position-independent syscall stub that queries `cur = brk(0)`, invokes
// `grown = brk(cur + 0x100)`, writes both 8-byte values (`cur`, `grown`) to stdout,
// and calls `exit_group(0)`.
#if defined(__x86_64__)
constexpr uint8_t kBrkStub[] = {
    0xb8, 0x0c, 0x00, 0x00, 0x00,              // movl $12, %eax (SYS_brk)
    0x31, 0xff,                                // xorl %edi, %edi
    0x0f, 0x05,                                // syscall
    0x48, 0x83, 0xec, 0x10,                    // subq $16, %rsp
    0x48, 0x89, 0x04, 0x24,                    // movq %rax, (%rsp)
    0x48, 0x8d, 0xb8, 0x00, 0x01, 0x00, 0x00,  // leaq 0x100(%rax), %rdi
    0xb8, 0x0c, 0x00, 0x00, 0x00,              // movl $12, %eax (SYS_brk)
    0x0f, 0x05,                                // syscall
    0x48, 0x89, 0x44, 0x24, 0x08,              // movq %rax, 8(%rsp)
    0xb8, 0x01, 0x00, 0x00, 0x00,              // movl $1, %eax (SYS_write)
    0xbf, 0x01, 0x00, 0x00, 0x00,              // movl $1, %edi (stdout)
    0x48, 0x89, 0xe6,                          // movq %rsp, %rsi
    0xba, 0x10, 0x00, 0x00, 0x00,              // movl $16, %edx
    0x0f, 0x05,                                // syscall
    0xb8, 0xe7, 0x00, 0x00, 0x00,              // movl $231, %eax (SYS_exit_group)
    0x31, 0xff,                                // xorl %edi, %edi
    0x0f, 0x05,                                // syscall
};
#elif defined(__aarch64__)
constexpr uint8_t kBrkStub[] = {
    0xc8, 0x1a, 0x80, 0xd2,  // mov x8, #214 (SYS_brk)
    0x00, 0x00, 0x80, 0xd2,  // mov x0, #0
    0x01, 0x00, 0x00, 0xd4,  // svc #0
    0xff, 0x43, 0x00, 0xd1,  // sub sp, sp, #16
    0xe0, 0x03, 0x00, 0xf9,  // str x0, [sp]
    0x00, 0x00, 0x04, 0x91,  // add x0, x0, #0x100
    0xc8, 0x1a, 0x80, 0xd2,  // mov x8, #214 (SYS_brk)
    0x01, 0x00, 0x00, 0xd4,  // svc #0
    0xe0, 0x07, 0x00, 0xf9,  // str x0, [sp, #8]
    0x08, 0x08, 0x80, 0xd2,  // mov x8, #64 (SYS_write)
    0x20, 0x00, 0x80, 0xd2,  // mov x0, #1 (stdout)
    0xe1, 0x03, 0x00, 0x91,  // mov x1, sp
    0x02, 0x02, 0x80, 0xd2,  // mov x2, #16
    0x01, 0x00, 0x00, 0xd4,  // svc #0
    0xc8, 0x0b, 0x80, 0xd2,  // mov x8, #94 (SYS_exit_group)
    0x00, 0x00, 0x80, 0xd2,  // mov x0, #0
    0x01, 0x00, 0x00, 0xd4,  // svc #0
};
#elif defined(__riscv) && __riscv_xlen == 64
constexpr uint8_t kBrkStub[] = {
    0x93, 0x08, 0x60, 0x0d,  // li a7, 214 (SYS_brk)
    0x13, 0x05, 0x00, 0x00,  // li a0, 0
    0x73, 0x00, 0x00, 0x00,  // ecall
    0x13, 0x01, 0x01, 0xff,  // addi sp, sp, -16
    0x23, 0x30, 0xa1, 0x00,  // sd a0, 0(sp)
    0x13, 0x05, 0x05, 0x10,  // addi a0, a0, 0x100
    0x93, 0x08, 0x60, 0x0d,  // li a7, 214 (SYS_brk)
    0x73, 0x00, 0x00, 0x00,  // ecall
    0x23, 0x34, 0xa1, 0x00,  // sd a0, 8(sp)
    0x93, 0x08, 0x00, 0x04,  // li a7, 64 (SYS_write)
    0x13, 0x05, 0x10, 0x00,  // li a0, 1 (stdout)
    0x93, 0x05, 0x01, 0x00,  // mv a1, sp
    0x13, 0x06, 0x00, 0x01,  // li a2, 16
    0x73, 0x00, 0x00, 0x00,  // ecall
    0x93, 0x08, 0xe0, 0x05,  // li a7, 94 (SYS_exit_group)
    0x13, 0x05, 0x00, 0x00,  // li a0, 0
    0x73, 0x00, 0x00, 0x00,  // ecall
};
#endif

ElfPhdr MakeCodePhdr(uint64_t vaddr, size_t page_size) {
  ElfPhdr phdr = {};
  phdr.p_type = PT_LOAD;
  phdr.p_flags = PF_R | PF_X;
  phdr.p_offset = 0;
  phdr.p_vaddr = vaddr;
  phdr.p_paddr = vaddr;
  phdr.p_filesz = page_size;
  phdr.p_memsz = page_size;
  phdr.p_align = page_size;
  return phdr;
}

void RunMinimalElfAndCaptureOutput(const std::string& path, std::optional<rlim_t> data_rlimit,
                                   int expected_signal, std::string* output) {
  test_helper::ScopedPipe report_pipe;
  ASSERT_TRUE(report_pipe.ReadSide().is_valid());
  ASSERT_TRUE(report_pipe.WriteSide().is_valid());

  test_helper::ForkHelper helper;
  if (expected_signal != 0) {
    helper.ExpectSignal(expected_signal);
  }
  helper.RunInForkedProcess([&] {
    report_pipe.ReadSide().reset();
    if (report_pipe.WriteSide().get() != STDOUT_FILENO) {
      SAFE_SYSCALL(dup2(report_pipe.WriteSide().get(), STDOUT_FILENO));
      report_pipe.WriteSide().reset();
    }
    if (data_rlimit.has_value()) {
      struct rlimit rlim = {};
      SAFE_SYSCALL(getrlimit(RLIMIT_DATA, &rlim));
      rlim.rlim_cur = std::min(rlim.rlim_max, *data_rlimit);
      SAFE_SYSCALL(setrlimit(RLIMIT_DATA, &rlim));
    }
    char* const argv[] = {const_cast<char*>(path.c_str()), nullptr};
    char* const envp[] = {nullptr};
    execve(path.c_str(), argv, envp);
    perror("execve");
    _exit(EXIT_FAILURE);
  });

  report_pipe.WriteSide().reset();
  ASSERT_TRUE(files::ReadFileDescriptorToString(report_pipe.ReadSide().get(), output));
  EXPECT_TRUE(helper.WaitForChildren());
}
#endif

}  // namespace

TEST(ExecTest, FsuidFsgidResetOnExec) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }

  std::string creds_binary = GetCredsBinaryPath();

  fbl::unique_fd fd(test_helper::MemFdCreate("creds", O_RDWR));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(dup2(fd.get(), kOutputFd));

    // We start as root (ruid=0, euid=0, fsuid=0).
    // We want to set euid to kTestUid, but keep fsuid as 0.
    // This allows us to execute the root-owned (700) helper binary,
    // while still testing that fsuid is reset to euid (kTestUid) on exec.

    SAFE_SYSCALL(setegid(kTestGid));
    SAFE_SYSCALL(seteuid(kTestUid));

    // seteuid/setegid also set fsuid/fsgid to the new euid/egid.
    // We explicitly set them back to 0 (root).
    // This is allowed because our real UID/GID are still 0.
    ASSERT_EQ(setfsuid(0), static_cast<int>(kTestUid));
    ASSERT_EQ(setfsgid(0), static_cast<int>(kTestGid));

    // Verify the state before exec.
    uid_t ruid, euid, suid;
    SAFE_SYSCALL(getresuid(&ruid, &euid, &suid));
    ASSERT_EQ(ruid, 0U);
    ASSERT_EQ(euid, kTestUid);

    gid_t rgid, egid, sgid;
    SAFE_SYSCALL(getresgid(&rgid, &egid, &sgid));
    ASSERT_EQ(rgid, 0U);
    ASSERT_EQ(egid, kTestGid);

    ASSERT_EQ(setfsuid(-1), 0);
    ASSERT_EQ(setfsgid(-1), 0);

    char* const argv[] = {const_cast<char*>(creds_binary.c_str()), nullptr};
    execve(creds_binary.c_str(), argv, nullptr);
    perror("execve");
    _exit(EXIT_FAILURE);
  });

  ASSERT_TRUE(helper.WaitForChildren());

  SAFE_SYSCALL(lseek(fd.get(), 0, SEEK_SET));
  FILE* fp = fdopen(fd.get(), "r");
  ASSERT_NE(fp, nullptr);
  (void)fd.release();

  uid_t ruid, euid, suid;
  EXPECT_EQ(fscanf(fp, "ruid: %u euid: %u suid: %u\n", &ruid, &euid, &suid), 3);
  EXPECT_EQ(ruid, 0U);
  EXPECT_EQ(euid, kTestUid);

  gid_t rgid, egid, sgid;
  EXPECT_EQ(fscanf(fp, "rgid: %u egid: %u sgid: %u\n", &rgid, &egid, &sgid), 3);
  EXPECT_EQ(rgid, 0U);
  EXPECT_EQ(egid, kTestGid);

  int fsuid, fsgid;
  EXPECT_EQ(fscanf(fp, "fsuid: %d fsgid: %d\n", &fsuid, &fsgid), 2);
  // fsuid/fsgid should have been reset to euid/egid (kTestUid/kTestGid) on exec,
  // even though they were 0 before exec.
  EXPECT_EQ(fsuid, static_cast<int>(kTestUid));
  EXPECT_EQ(fsgid, static_cast<int>(kTestGid));

  fclose(fp);
}

// An ELF with zero program headers (e_phnum == 0) is rejected with ENOEXEC.
TEST(ExecTest, ElfWithNoProgramHeaders) {
  test_helper::ScopedTempFD temp_file = CreateTestElf({});

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    char* const argv[] = {const_cast<char*>(temp_file.name().c_str()), nullptr};
    char* const envp[] = {nullptr};
    EXPECT_THAT(execve(temp_file.name().c_str(), argv, envp), SyscallFailsWithErrno(ENOEXEC));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// An ELF with a non-empty program header table (e_phnum == 1, PT_NULL) but zero
// PT_LOAD segments succeeds in replacing the process image with no mapped executable
// segments and faults with SIGSEGV upon jumping to e_entry (0x0).
TEST(ExecTest, ElfWithNoLoadSegments) {
  ElfPhdr null_phdr = {};
  null_phdr.p_type = PT_NULL;
  test_helper::ScopedTempFD temp_file = CreateTestElf({null_phdr});

  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGSEGV);
  helper.RunInForkedProcess([&] {
    char* const argv[] = {const_cast<char*>(temp_file.name().c_str()), nullptr};
    char* const envp[] = {nullptr};
    execve(temp_file.name().c_str(), argv, envp);
    ADD_FAILURE() << "execve unexpectedly returned: " << strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// An ELF whose PT_LOAD segment has p_offset not congruent with p_vaddr modulo
// the page size fails while mapping segments after tearing down the old address
// space, terminating the process with SIGSEGV.
TEST(ExecTest, ElfWithUnalignedLoadOffset) {
  ElfPhdr load_phdr = {};
  load_phdr.p_type = PT_LOAD;
  load_phdr.p_flags = PF_R | PF_X;
  load_phdr.p_offset = 1;
  load_phdr.p_vaddr = 0x20000000;
  load_phdr.p_filesz = sizeof(ElfEhdr);
  load_phdr.p_memsz = sizeof(ElfEhdr);
  test_helper::ScopedTempFD temp_file = CreateTestElf({load_phdr});

  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGSEGV);
  helper.RunInForkedProcess([&] {
    char* const argv[] = {const_cast<char*>(temp_file.name().c_str()), nullptr};
    char* const envp[] = {nullptr};
    execve(temp_file.name().c_str(), argv, envp);
    ADD_FAILURE() << "execve unexpectedly returned: " << strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(ExecTest, NonEmptyArgv0Preserved) {
  RunExecChildAndVerifyReport(
      [](const char* path, char* const* envp) {
        char arg0[] = "hello_arg0";
        char* const argv[] = {arg0, nullptr};
        syscall(SYS_execve, path, argv, envp);
      },
      "hello_arg0");
}

TEST(ExecTest, ExecveNullArgvInjectsEmptyArgv0) {
  RunExecChildAndVerifyReport(
      [](const char* path, char* const* envp) {
        char* const* null_argv = nullptr;
        syscall(SYS_execve, path, null_argv, envp);
      },
      "");
}

TEST(ExecTest, ExecveEmptyArgvInjectsEmptyArgv0) {
  RunExecChildAndVerifyReport(
      [](const char* path, char* const* envp) {
        char* const empty_argv[] = {nullptr};
        syscall(SYS_execve, path, empty_argv, envp);
      },
      "");
}

TEST(ExecTest, ExecveatNullArgvInjectsEmptyArgv0) {
  RunExecChildAndVerifyReport(
      [](const char* path, char* const* envp) {
        char* const* null_argv = nullptr;
        syscall(SYS_execveat, AT_FDCWD, path, null_argv, envp, 0);
      },
      "");
}

TEST(ExecTest, ExecveatEmptyArgvInjectsEmptyArgv0) {
  RunExecChildAndVerifyReport(
      [](const char* path, char* const* envp) {
        char* const empty_argv[] = {nullptr};
        syscall(SYS_execveat, AT_FDCWD, path, empty_argv, envp, 0);
      },
      "");
}

#if defined(__x86_64__) || defined(__aarch64__) || (defined(__riscv) && __riscv_xlen == 64)
// A valid ET_EXEC binary with lowered RLIMIT_DATA starts with a program break
// within user space and grows brk() cleanly.
TEST(ExecTest, EtExecBrkWithinUserSpace) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const ElfPhdr code_phdr = MakeCodePhdr(kMinimalElfCodeVaddr, page_size);

  test_helper::ScopedTempFD temp_file =
      CreateTestElf({code_phdr}, {
                                     .elf_type = ET_EXEC,
                                     .entry = kMinimalElfCodeVaddr + kMinimalElfCodeOffset,
                                     .code_offset = kMinimalElfCodeOffset,
                                     .code = kBrkStub,
                                     .file_size = page_size,
                                 });

  std::string output;
  RunMinimalElfAndCaptureOutput(temp_file.name(), kGrowthDataRlimit,
                                /*expected_signal=*/0, &output);

  uint64_t brk_results[2] = {};
  ASSERT_EQ(output.size(), sizeof(brk_results));
  std::memcpy(brk_results, output.data(), sizeof(brk_results));
  const uint64_t initial_brk = brk_results[0];
  const uint64_t grown_brk = brk_results[1];
  EXPECT_GE(initial_brk, kMinimalElfCodeVaddr + page_size);
  EXPECT_EQ(initial_brk >> 63u, 0U)
      << "brk(0) returned non-user address: 0x" << std::hex << initial_brk;
  EXPECT_EQ(grown_brk, initial_brk + kBrkGrowthBytes);
}

// An ET_EXEC binary with a zero-sized PT_LOAD segment at a high non-user address
// must not execute with an out-of-bounds brk; loading fails with SIGSEGV.
TEST(ExecTest, EtExecHighZeroSizedPtLoadRejected) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const ElfPhdr code_phdr = MakeCodePhdr(kMinimalElfCodeVaddr, page_size);

  ElfPhdr high_phdr = {};
  high_phdr.p_type = PT_LOAD;
  high_phdr.p_flags = PF_R;
  high_phdr.p_offset = 0;
  high_phdr.p_vaddr = 0xffffff0000000000ULL;
  high_phdr.p_filesz = 0;
  high_phdr.p_memsz = 0;
  high_phdr.p_align = page_size;

  test_helper::ScopedTempFD temp_file = CreateTestElf(
      {code_phdr, high_phdr}, {
                                  .elf_type = ET_EXEC,
                                  .entry = kMinimalElfCodeVaddr + kMinimalElfCodeOffset,
                                  .code_offset = kMinimalElfCodeOffset,
                                  .code = kBrkStub,
                                  .file_size = page_size,
                              });

  std::string output;
  RunMinimalElfAndCaptureOutput(temp_file.name(), kTopPageDataRlimit, SIGSEGV, &output);
  EXPECT_TRUE(output.empty());
}

// An ET_EXEC binary with a zero-sized PT_LOAD segment in the top page near
// UINT64_MAX (both unaligned and page-aligned) must be rejected with SIGSEGV
// without triggering arithmetic overflow or panicking the kernel.
TEST(ExecTest, EtExecTopPageZeroSizedPtLoadRejected) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const ElfPhdr code_phdr = MakeCodePhdr(kMinimalElfCodeVaddr, page_size);

  const uint64_t top_page_start = std::numeric_limits<uint64_t>::max() - (page_size - 1);
  struct TopPageCase {
    uint64_t vaddr;
    uint64_t align;
  };
  const TopPageCase cases[] = {
      {.vaddr = 0xfffffffffffff800ULL, .align = 0},
      {.vaddr = top_page_start, .align = page_size},
  };

  for (const auto& test_case : cases) {
    ElfPhdr top_phdr = {};
    top_phdr.p_type = PT_LOAD;
    top_phdr.p_flags = PF_R;
    top_phdr.p_offset = 0;
    top_phdr.p_vaddr = test_case.vaddr;
    top_phdr.p_filesz = 0;
    top_phdr.p_memsz = 0;
    top_phdr.p_align = test_case.align;

    test_helper::ScopedTempFD temp_file = CreateTestElf(
        {code_phdr, top_phdr}, {
                                   .elf_type = ET_EXEC,
                                   .entry = kMinimalElfCodeVaddr + kMinimalElfCodeOffset,
                                   .code_offset = kMinimalElfCodeOffset,
                                   .code = kBrkStub,
                                   .file_size = page_size,
                               });

    std::string output;
    RunMinimalElfAndCaptureOutput(temp_file.name(), kTopPageDataRlimit, SIGSEGV, &output);
    EXPECT_TRUE(output.empty()) << "vaddr=0x" << std::hex << test_case.vaddr;
  }
}

// An ET_DYN binary with a zero-sized PT_LOAD segment in the top page near
// UINT64_MAX must be rejected with SIGSEGV without triggering page-rounding
// overflow in the ELF loader.
TEST(ExecTest, EtDynTopPageZeroSizedPtLoadRejected) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const ElfPhdr code_phdr = MakeCodePhdr(0, page_size);

  ElfPhdr top_phdr = {};
  top_phdr.p_type = PT_LOAD;
  top_phdr.p_flags = PF_R;
  top_phdr.p_offset = 0;
  top_phdr.p_vaddr = 0xfffffffffffff800ULL;
  top_phdr.p_filesz = 0;
  top_phdr.p_memsz = 0;
  top_phdr.p_align = 0;

  test_helper::ScopedTempFD temp_file =
      CreateTestElf({code_phdr, top_phdr}, {
                                               .elf_type = ET_DYN,
                                               .entry = kMinimalElfCodeOffset,
                                               .code_offset = kMinimalElfCodeOffset,
                                               .code = kBrkStub,
                                               .file_size = page_size,
                                           });

  std::string output;
  RunMinimalElfAndCaptureOutput(temp_file.name(), std::nullopt, SIGSEGV, &output);
  EXPECT_TRUE(output.empty());
}
#endif
