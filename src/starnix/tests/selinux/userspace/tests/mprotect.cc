// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <atomic>
#include <barrier>
#include <ostream>
#include <string>
#include <thread>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#ifndef PR_SET_VMA
#define PR_SET_VMA 0x53564d41
#endif
#ifndef PR_SET_VMA_ANON_NAME
#define PR_SET_VMA_ANON_NAME 0
#endif

extern std::string GetTestPolicyName() { return "mprotect_policy"; }

namespace {

constexpr char kExecmodNoTestLabel[] = "test_u:test_r:test_mprotect_execmod_no_t:s0";

void *GetCurrentStackPage() {
  const long pagesize = sysconf(_SC_PAGESIZE);
  int stack_variable;
  return reinterpret_cast<void *>(((unsigned long)&stack_variable) & ~(pagesize - 1));
}

fbl::unique_fd CreateExecmodTestFile(const test_helper::ScopedTempDir &temp_dir, size_t min_size) {
  std::string file_path = temp_dir.path() + "/test_file";
  if (!files::WriteFile(file_path, "hello")) {
    return fbl::unique_fd();
  }
  fbl::unique_fd fd(open(file_path.c_str(), O_RDWR));
  if (fd.is_valid() && min_size > 5) {
    SAFE_SYSCALL(ftruncate(fd.get(), static_cast<off_t>(min_size)));
  }
  return fd;
}

}  // namespace

/// Check that `execmem` allows making a MAP_STACK mapping executable.
TEST(MProtectTest, ExecMemWorksForMapStack) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  long pagesize = sysconf(_SC_PAGESIZE);
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    auto mapping = test_helper::ScopedMMap::MMap(nullptr, pagesize, PROT_NONE,
                                                 MAP_STACK | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_TRUE(mapping.is_ok()) << mapping.error_value();
    auto addr = mapping->mapping();
    auto result = mprotect(addr, pagesize, PROT_EXEC);
#if defined(__riscv)
    // TODO(https://fxbug.dev/418975186): Fix mprotect returning -1 on RISC-V
    EXPECT_EQ(result, -1);
#else
    EXPECT_EQ(result, 0);
#endif
  }));
}

/// Check that `execmem` allows the initial thread to make a child thread's stack
/// executable.
TEST(MProtectTest, ExecStackOfChildThread) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    std::barrier stack_ready(2);
    std::barrier mprotect_done(2);
    void *child_stack = nullptr;

    std::thread child([&] {
      child_stack = GetCurrentStackPage();
      stack_ready.arrive_and_wait();
      mprotect_done.arrive_and_wait();
    });
    auto join_child = fit::defer([&] {
      mprotect_done.arrive_and_wait();
      child.join();
    });

    stack_ready.arrive_and_wait();

    long pagesize = sysconf(_SC_PAGESIZE);
    EXPECT_THAT(mprotect(child_stack, pagesize, PROT_READ | PROT_WRITE | PROT_EXEC),
                SyscallSucceeds());
  }));
}

#if defined(__x86_64__)  // This test relies on x86 assembly

/// Check that changing the stackpointer before calling `mprotect` allows
/// bypassing the `execstack` permission.
TEST(MProtectTest, ExecStackAfterModifyingStackpointer) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    std::thread thread([] {
      // Reserve an area of memory that the stack pointer will be made to point to
      const long pagesize = sysconf(_SC_PAGESIZE);
      auto mapping =
          ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(pagesize, PROT_NONE));
      void *temporary_stackpointer_value = mapping.mapping();

      // Get the pointer to the stack
      void *stack = GetCurrentStackPage();

      const unsigned long prot = PROT_READ | PROT_WRITE | PROT_EXEC;
      long result = __NR_mprotect;
      uintptr_t saved_rsp = 0;

      // Temporarily change the stack pointer before calling `mprotect`.
      asm volatile(
          "movq %%rsp, %[saved_rsp]\n"
          "movq %[temporary_stackpointer_value], %%rsp\n"
          "syscall\n"
          "movq %[saved_rsp], %%rsp\n"
          : "+a"(result), [saved_rsp] "=&r"(saved_rsp)
          : [temporary_stackpointer_value] "r"(temporary_stackpointer_value), "D"(stack),
            "S"(pagesize), "d"(prot)
          : "rcx", "r11", "memory", "cc");
      EXPECT_EQ(result, 0);
    });
    thread.join();
  }));
}

#endif  // defined(__x86_64__)

/// Check that with `execmem` a signal handler can make executable the stack of its thread, but that
/// it can't make executable its own stack.
TEST(MProtectTest, ExecStackInSignal) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  // Static variables used by the signal handler to communicate
  // with the outside world.
  static int write_fd = -1;
  static void *initial_stack = nullptr;
  static int mprotect_signal_stack_result = -2;
  static int mprotect_initial_stack_result = -2;

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    // Create a child thread, because the initial thread of the process is special and doesn't
    // rely on the stack pointer to determine whether execstack is required.
    std::thread thread([] {
      initial_stack = GetCurrentStackPage();
      test_helper::ScopedPipe pipe;
      write_fd = pipe.WriteSide().get();

      // Configure the stack to be used by the signals
      auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(SIGSTKSZ));
      stack_t ss = {
          .ss_sp = mapping.mapping(),
          .ss_flags = 0,
          .ss_size = SIGSTKSZ,
      };
      ASSERT_THAT(sigaltstack(&ss, nullptr), SyscallSucceeds());

      // Configure the signal handler
      auto signal_handler = [](int signum) -> void {
        void *signal_stack = GetCurrentStackPage();
        long pagesize = sysconf(_SC_PAGESIZE);
        int prot = PROT_READ | PROT_WRITE | PROT_EXEC;
        mprotect_signal_stack_result = mprotect(signal_stack, pagesize, prot);
        mprotect_initial_stack_result = mprotect(initial_stack, pagesize, prot);
        char c = 1;
        write(write_fd, &c, 1);
      };
      test_helper::ScopedSigAction sa(SIGUSR1, +signal_handler, SA_ONSTACK);

      // Send the signal
      pthread_kill(pthread_self(), SIGUSR1);

      // Wait for the signal handler to notify us that it has finished writing the results
      char boolean_result;
      SAFE_SYSCALL(read(pipe.ReadSide().get(), &boolean_result, sizeof(boolean_result)));

      // Check the results
      EXPECT_EQ(mprotect_signal_stack_result, -1);
      EXPECT_EQ(mprotect_initial_stack_result, 0);
    });
    thread.join();
  }));
}

struct ExecmodTestParam {
  // Whether the test is executed with the execmod permission.
  bool has_execmod_perm = false;
  // Whether the mapping is private or shared.
  bool private_mapping = false;
  // Whether the test should modify the mapped memory.
  bool modify_mapping = false;
  // Whether mprotect is expected to succeed or not.
  bool expect_success = false;
  std::string TestSuffixGenerator() const {
    std::string suffix;
    if (has_execmod_perm) {
      suffix += "ExecmodYes_";
    } else {
      suffix += "ExecmodNo_";
    }
    if (private_mapping) {
      suffix += "PrivateMapping_";
    } else {
      suffix += "SharedMapping_";
    }
    if (modify_mapping) {
      suffix += "Modification_";
    } else {
      suffix += "NoModification_";
    }
    if (expect_success) {
      suffix += "MprotectSuccess";
    } else {
      suffix += "MprotectFailure";
    }
    return suffix;
  }
};

class MProtectExecmod : public testing::TestWithParam<ExecmodTestParam> {};

// Checks that making executable a mapping of a file requires the
// `execmod` permission if the mapping was private and was modified.
TEST_P(MProtectExecmod, ExecMod) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const auto param = MProtectExecmod::GetParam();
  auto label =
      param.has_execmod_perm ? "test_u:test_r:test_mprotect_execmod_yes_t:s0" : kExecmodNoTestLabel;
  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    // Create a temporary file.
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    // Creates a mapping of the file, either private or shared.
    auto flags = param.private_mapping ? MAP_PRIVATE : MAP_SHARED;
    auto mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, pagesize, PROT_READ | PROT_WRITE, flags, fd.get(), /* offset = */ 0);
    ASSERT_TRUE(mapping.is_ok()) << mapping.error_value();

    // Modify the mapping.
    if (param.modify_mapping) {
      static_cast<char *>(mapping->mapping())[0] = 'j';
    }

    // Try to make the mapping executable.
    EXPECT_THAT(mprotect(mapping->mapping(), pagesize, PROT_READ | PROT_EXEC),
                SyscallSucceedsOrFailsWithErrno(param.expect_success, EACCES));
  }));
}

const auto kExecmodSuccessFailureValues = ::testing::Values(
    // `execmod` required if a private mapping is modified.
    ExecmodTestParam{.has_execmod_perm = false,
                     .private_mapping = true,
                     .modify_mapping = true,
                     .expect_success = false},
    ExecmodTestParam{.has_execmod_perm = true,
                     .private_mapping = true,
                     .modify_mapping = true,
                     .expect_success = true},
    // `execmod` not required if the mapping is not private.
    ExecmodTestParam{.has_execmod_perm = false,
                     .private_mapping = false,
                     .modify_mapping = true,
                     .expect_success = true},
    // `execmod` not required if the mapping is not modified.
    ExecmodTestParam{.has_execmod_perm = false,
                     .private_mapping = true,
                     .modify_mapping = false,
                     .expect_success = true});
INSTANTIATE_TEST_SUITE_P(MProtectExecmod, MProtectExecmod, kExecmodSuccessFailureValues,
                         [](const testing::TestParamInfo<ExecmodTestParam> &info) {
                           return info.param.TestSuffixGenerator();
                         });

// Checks that `fork()` preserves the copy-on-write state of a private file mapping in the child
// process: making an unmodified mapping executable in the child succeeds without `execmod`, while
// making a modified mapping executable in the child requires `execmod`.
TEST(ExecModTest, ForkPreservesCowModifiedInChild) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    for (bool modify_mapping : {false, true}) {
      auto mapping = test_helper::ScopedMMap::MMap(
          /* addr = */ nullptr, pagesize, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
          /* offset = */ 0);
      ASSERT_TRUE(mapping.is_ok()) << mapping.error_value();

      if (modify_mapping) {
        static_cast<char *>(mapping->mapping())[0] = 'j';
      }

      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([&] {
        EXPECT_THAT(mprotect(mapping->mapping(), pagesize, PROT_READ | PROT_EXEC),
                    SyscallSucceedsOrFailsWithErrno(!modify_mapping, EACCES));
      });
      EXPECT_TRUE(helper.WaitForChildren());
    }
  }));
}

// Checks that `fork()` preserves the copy-on-write state of a private file mapping in the parent
// process while a child process shares the pages.
TEST(ExecModTest, ForkPreservesCowModifiedInParent) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    for (bool modify_mapping : {false, true}) {
      auto mapping = test_helper::ScopedMMap::MMap(
          /* addr = */ nullptr, pagesize, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
          /* offset = */ 0);
      ASSERT_TRUE(mapping.is_ok()) << mapping.error_value();

      if (modify_mapping) {
        static_cast<char *>(mapping->mapping())[0] = 'j';
      }

      test_helper::EventFdSem sem(0);
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([&] { EXPECT_THAT(sem.Wait(), SyscallSucceeds()); });

      EXPECT_THAT(mprotect(mapping->mapping(), pagesize, PROT_READ | PROT_EXEC),
                  SyscallSucceedsOrFailsWithErrno(!modify_mapping, EACCES));

      EXPECT_THAT(sem.Notify(1), SyscallSucceeds());
      EXPECT_TRUE(helper.WaitForChildren());
    }
  }));
}

// Checks that shrinking and regrowing a private file mapping in-place with `mremap()` preserves
// its copy-on-write state on the regrown page.
TEST(ExecModTest, ShrinkAndRegrowPreservesCowModified) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize * 2);
    ASSERT_TRUE(fd.is_valid());

    for (bool modify_mapping : {false, true}) {
      size_t map_len = pagesize * 2;
      void *map_addr = mmap(/* addr = */ nullptr, map_len, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                            fd.get(), /* offset = */ 0);
      ASSERT_NE(map_addr, MAP_FAILED) << strerror(errno);
      auto cleanup_map = fit::defer([&] { SAFE_SYSCALL(munmap(map_addr, map_len)); });

      // Unmap the second page so the mapping can later be grown in-place by `mremap`.
      SAFE_SYSCALL(munmap(static_cast<char *>(map_addr) + pagesize, pagesize));
      map_len = pagesize;

      if (modify_mapping) {
        static_cast<char *>(map_addr)[0] = 'j';
      }

      // Grow the mapping in-place back to 2 pages.
      void *grown = mremap(map_addr, pagesize, pagesize * 2, /* flags = */ 0);
      ASSERT_EQ(grown, map_addr) << strerror(errno);
      map_len = pagesize * 2;

      EXPECT_THAT(
          mprotect(static_cast<char *>(map_addr) + pagesize, pagesize, PROT_READ | PROT_EXEC),
          SyscallSucceedsOrFailsWithErrno(!modify_mapping, EACCES));
    }
  }));
}

// Checks that moving a private file mapping to a new address with `mremap()` preserves its
// copy-on-write state.
TEST(ExecModTest, MovePreservesCowModified) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    for (bool modify_mapping : {false, true}) {
      void *map_addr = mmap(/* addr = */ nullptr, pagesize, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                            fd.get(), /* offset = */ 0);
      ASSERT_NE(map_addr, MAP_FAILED) << strerror(errno);
      auto cleanup_map = fit::defer([&] { SAFE_SYSCALL(munmap(map_addr, pagesize)); });

      if (modify_mapping) {
        static_cast<char *>(map_addr)[0] = 'j';
      }

      void *dst_addr = mmap(/* addr = */ nullptr, pagesize, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS,
                            /* fd = */ -1, /* offset = */ 0);
      ASSERT_NE(dst_addr, MAP_FAILED) << strerror(errno);
      auto cleanup_dst = fit::defer([&] { SAFE_SYSCALL(munmap(dst_addr, pagesize)); });

      void *moved = mremap(map_addr, pagesize, pagesize, MREMAP_MAYMOVE | MREMAP_FIXED, dst_addr);
      ASSERT_EQ(moved, dst_addr) << strerror(errno);
      cleanup_dst.cancel();
      map_addr = dst_addr;

      EXPECT_THAT(mprotect(map_addr, pagesize, PROT_READ | PROT_EXEC),
                  SyscallSucceedsOrFailsWithErrno(!modify_mapping, EACCES));
    }
  }));
}

// Checks that a modified private file mapping that is shrunk and regrown in-place with `mremap()`
// still requires `execmod` in a child process after `fork()`.
TEST(ExecModTest, ShrinkAndRegrowPreservesCowModifiedAcrossFork) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize * 2);
    ASSERT_TRUE(fd.is_valid());

    size_t map_len = pagesize * 2;
    void *map_addr = mmap(/* addr = */ nullptr, map_len, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                          fd.get(), /* offset = */ 0);
    ASSERT_NE(map_addr, MAP_FAILED) << strerror(errno);
    auto cleanup_map = fit::defer([&] { SAFE_SYSCALL(munmap(map_addr, map_len)); });

    SAFE_SYSCALL(munmap(static_cast<char *>(map_addr) + pagesize, pagesize));
    map_len = pagesize;

    static_cast<char *>(map_addr)[0] = 'j';

    void *grown = mremap(map_addr, pagesize, pagesize * 2, /* flags = */ 0);
    ASSERT_EQ(grown, map_addr) << strerror(errno);
    map_len = pagesize * 2;

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      EXPECT_THAT(
          mprotect(static_cast<char *>(map_addr) + pagesize, pagesize, PROT_READ | PROT_EXEC),
          SyscallFailsWithErrno(EACCES));
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }));
}

// Checks that a modified private file mapping moved with `mremap()` still requires `execmod` in a
// child process after `fork()`.
TEST(ExecModTest, MovePreservesCowModifiedAcrossFork) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    void *map_addr = mmap(/* addr = */ nullptr, pagesize, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                          fd.get(), /* offset = */ 0);
    ASSERT_NE(map_addr, MAP_FAILED) << strerror(errno);
    auto cleanup_map = fit::defer([&] { SAFE_SYSCALL(munmap(map_addr, pagesize)); });

    static_cast<char *>(map_addr)[0] = 'j';

    void *dst_addr = mmap(/* addr = */ nullptr, pagesize, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS,
                          /* fd = */ -1, /* offset = */ 0);
    ASSERT_NE(dst_addr, MAP_FAILED) << strerror(errno);
    auto cleanup_dst = fit::defer([&] { SAFE_SYSCALL(munmap(dst_addr, pagesize)); });

    void *moved = mremap(map_addr, pagesize, pagesize, MREMAP_MAYMOVE | MREMAP_FIXED, dst_addr);
    ASSERT_EQ(moved, dst_addr) << strerror(errno);
    cleanup_dst.cancel();
    map_addr = dst_addr;

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      EXPECT_THAT(mprotect(map_addr, pagesize, PROT_READ | PROT_EXEC),
                  SyscallFailsWithErrno(EACCES));
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }));
}

// Checks that `execmod` is not required on a second private mapping of the same file when only
// the first private mapping was modified.
TEST(ExecModTest, SecondMappingIsNotCowModified) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    const long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    auto first_mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, pagesize, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
        /* offset = */ 0);
    ASSERT_TRUE(first_mapping.is_ok()) << first_mapping.error_value();
    static_cast<char *>(first_mapping->mapping())[0] = 'j';

    auto second_mapping = test_helper::ScopedMMap::MMap(
        /* addr = */ nullptr, pagesize, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(),
        /* offset = */ 0);
    ASSERT_TRUE(second_mapping.is_ok()) << second_mapping.error_value();

    EXPECT_THAT(mprotect(second_mapping->mapping(), pagesize, PROT_READ | PROT_EXEC),
                SyscallSucceeds());
  }));
}

// Writable private file mappings are initially mapped read-only in the VMAR until the first write
// fault enables write access and records the modification. This checks that concurrent writer
// threads racing on the initial write fault and continuing to write to the mapping do not fault
// while another thread attempts to make the mapping executable, and that the `mprotect` attempt is
// denied with `EACCES` once the mapping has been written.
TEST(MProtectTest, ExecmodWithConcurrentWrites) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] {
    long pagesize = sysconf(_SC_PAGESIZE);
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    auto mapping = test_helper::ScopedMMap::MMap(nullptr, pagesize, PROT_READ | PROT_WRITE,
                                                 MAP_PRIVATE, fd.get(), 0);
    ASSERT_TRUE(mapping.is_ok()) << mapping.error_value();
    volatile char *page = static_cast<volatile char *>(mapping->mapping());

    // Keep writing to the mapping from two concurrent threads so they also race on the initial
    // write fault.
    std::barrier start_barrier(2);
    std::atomic<bool> stop = false;
    std::atomic<uint64_t> writes1 = 0;
    std::atomic<uint64_t> writes2 = 0;
    auto write_loop = [&](size_t index, std::atomic<uint64_t> &writes) {
      start_barrier.arrive_and_wait();
      while (!stop) {
        page[index] = 'j';
        writes.fetch_add(1);
      }
    };
    std::thread writer1(write_loop, /* index = */ 1, std::ref(writes1));
    std::thread writer2(write_loop, /* index = */ 2, std::ref(writes2));
    auto stop_writers = fit::defer([&] {
      stop = true;
      writer1.join();
      writer2.join();
    });
    // Returns whether both threads reached their target write counts within 10 seconds.
    auto wait_for_writes = [&](uint64_t count1, uint64_t count2) {
      for (int i = 0; i < 10000 && (writes1 < count1 || writes2 < count2); i++) {
        usleep(/*usec=*/1000);
      }
      return writes1 >= count1 && writes2 >= count2;
    };
    ASSERT_TRUE(wait_for_writes(/*count1=*/1, /*count2=*/1));

    // The mapping was modified, so making it executable requires `execmod`.
    EXPECT_THAT(mprotect(mapping->mapping(), pagesize, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));

    // The mapping is still writable by both threads.
    EXPECT_TRUE(wait_for_writes(/*count1=*/writes1 + 1, /*count2=*/writes2 + 1));
  }));
}

class MProtectExecstack : public testing::TestWithParam<std::pair<const char *, bool>> {};

// Test making the stack of the initial thread executable from *another* thread.
// This works with `execstack`, but does not work with `execmem`.
TEST_P(MProtectExecstack, MakeInitialStackExecFromOtherThread) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const auto [label, expect_success] = MProtectExecstack::GetParam();
  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    void *stack = GetCurrentStackPage();
    long pagesize = sysconf(_SC_PAGESIZE);
    std::thread thread([stack, pagesize, expect_success = expect_success] {
      EXPECT_THAT(mprotect(stack, pagesize, PROT_READ | PROT_WRITE | PROT_EXEC),
                  SyscallSucceedsOrFailsWithErrno(expect_success, EACCES));
    });
    thread.join();
  }));
}

const auto kExecstackSuccessFailureValues =
    ::testing::Values(std::make_pair("test_u:test_r:test_mprotect_execstack_t:s0", true),
                      std::make_pair("test_u:test_r:test_mprotect_execmem_t:s0", false));
INSTANTIATE_TEST_SUITE_P(MProtectExecstack, MProtectExecstack, kExecstackSuccessFailureValues);

// Checks that making `[heap]` executable requires the `execheap` permission.
TEST(MProtectTest, ExecHeapDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    const size_t pagesize = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const uintptr_t cur_brk = static_cast<uintptr_t>(syscall(SYS_brk, 0));
    const uintptr_t heap_page = (cur_brk + pagesize - 1) & ~(pagesize - 1);
    ASSERT_GE(static_cast<uintptr_t>(syscall(SYS_brk, heap_page + pagesize)), heap_page + pagesize);

    EXPECT_THAT(
        mprotect(reinterpret_cast<void *>(heap_page), pagesize, PROT_READ | PROT_WRITE | PROT_EXEC),
        SyscallFailsWithErrno(EACCES));
  }));
}

namespace {

// Checks that `execheap` follows Linux's `selinux_file_mprotect()` containment check
// (`vma->vm_start >= mm->start_brk && vma->vm_end <= mm->brk`): when `brk` is not page-aligned,
// the VMA containing the trailing partial page extends past `mm->brk`, so `mprotect(...,
// PROT_EXEC)` on that page succeeds without `execheap` (and splits the VMA), after which making an
// earlier fully-contained heap page executable fails with `EACCES`.
TEST(MProtectTest, ExecHeapUnalignedBrk) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    const size_t pagesize = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const uintptr_t cur_brk = static_cast<uintptr_t>(syscall(SYS_brk, 0));
    const uintptr_t heap_page = (cur_brk + pagesize - 1) & ~(pagesize - 1);
    const uintptr_t unaligned_brk = heap_page + pagesize + 16;
    ASSERT_EQ(static_cast<uintptr_t>(syscall(SYS_brk, unaligned_brk)), unaligned_brk);

    // The newly mapped heap VMA ends at `heap_page + 2 * pagesize > unaligned_brk`, so `mprotect`
    // on the last page is not contained within `[start_brk, brk]` and succeeds with `execmem`
    // (splitting the last page off into its own `rwx` VMA).
    EXPECT_THAT(mprotect(reinterpret_cast<void *>(heap_page + pagesize), pagesize,
                         PROT_READ | PROT_WRITE | PROT_EXEC),
                SyscallSucceeds());

    // After splitting off the last page, the VMA containing `heap_page` ends at
    // `heap_page + pagesize <= unaligned_brk`, so `execheap` is enforced.
    EXPECT_THAT(
        mprotect(reinterpret_cast<void *>(heap_page), pagesize, PROT_READ | PROT_WRITE | PROT_EXEC),
        SyscallFailsWithErrno(EACCES));
  }));
}

// Checks that renaming a `[heap]` mapping and merging it with an adjacent anonymous mapping past
// `brk` (via matching `PR_SET_VMA_ANON_NAME`) causes the merged VMA to extend past `brk`, so
// `mprotect(..., PROT_EXEC)` does not check `execheap`, matching Linux's `selinux_file_mprotect()`.
TEST(MProtectTest, ExecHeapMergedAfterRename) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    const size_t pagesize = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const uintptr_t cur_brk = static_cast<uintptr_t>(syscall(SYS_brk, 0));
    const uintptr_t heap_page = (cur_brk + pagesize - 1) & ~(pagesize - 1);
    const uintptr_t brk_end = heap_page + pagesize;
    ASSERT_EQ(static_cast<uintptr_t>(syscall(SYS_brk, brk_end)), brk_end);

    ASSERT_THAT(prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, heap_page, pagesize, "merged"),
                SyscallSucceeds());

    void *const adj_addr = reinterpret_cast<void *>(brk_end);
    void *mapped = mmap(adj_addr, pagesize, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    ASSERT_EQ(mapped, adj_addr) << strerror(errno);

    ASSERT_THAT(prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, brk_end, pagesize, "merged"),
                SyscallSucceeds());

    std::string maps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/maps", &maps));
    auto merged_mapping = test_helper::find_memory_mapping(heap_page, maps);
    ASSERT_TRUE(merged_mapping.has_value());
    ASSERT_LE(merged_mapping->start, heap_page);
    ASSERT_GE(merged_mapping->end, brk_end + pagesize);

    // The merged VMA extends past `brk_end`, so `mprotect(..., PROT_EXEC)` succeeds with `execmem`.
    EXPECT_THAT(mprotect(reinterpret_cast<void *>(heap_page), 2 * pagesize,
                         PROT_READ | PROT_WRITE | PROT_EXEC),
                SyscallSucceeds());
  }));
}

// Checks that calling `mprotect(..., PROT_READ | PROT_EXEC)` on `[vdso]` (a non-`ANONYMOUS`
// mapping with no backing `fs_node`) still enforces `execmem`.
TEST(MProtectTest, VdsoRequiresExecMem) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  auto check_vdso = [](bool expect_success) {
    std::string maps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/maps", &maps));
    auto vdso_mapping = test_helper::find_memory_mapping(
        [](const test_helper::MemoryMapping &mapping) { return mapping.pathname == "[vdso]"; },
        maps);
    ASSERT_TRUE(vdso_mapping.has_value());
    void *vdso_addr = reinterpret_cast<void *>(vdso_mapping->start);
    const size_t vdso_size = vdso_mapping->end - vdso_mapping->start;
    EXPECT_THAT(mprotect(vdso_addr, vdso_size, PROT_READ | PROT_EXEC),
                SyscallSucceedsOrFailsWithErrno(expect_success, EACCES));
  };

  ASSERT_TRUE(RunSubprocessAs(kExecmodNoTestLabel, [&] { check_vdso(/*expect_success=*/false); }));
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0",
                              [&] { check_vdso(/*expect_success=*/true); }));
}

struct VmaNameParam {
  const char *test_name;
  // Passed to `prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, ...)`; `nullptr` clears the VMA name.
  const char *vma_name;
};

void PrintTo(const VmaNameParam &param, std::ostream *os) {
  *os << param.test_name << " (vma_name=";
  if (param.vma_name != nullptr) {
    *os << "\"" << param.vma_name << "\"";
  } else {
    *os << "nullptr";
  }
  *os << ")";
}

class VmaRename : public testing::TestWithParam<VmaNameParam> {};

// Checks that renaming or clearing the VMA name of `[heap]` via `PR_SET_VMA_ANON_NAME` does not
// bypass the `execheap` permission check on `mprotect(..., PROT_EXEC)`.
TEST_P(VmaRename, ExecHeapDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const auto param = GetParam();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    const size_t pagesize = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const uintptr_t cur_brk = static_cast<uintptr_t>(syscall(SYS_brk, 0));
    const uintptr_t heap_page = (cur_brk + pagesize - 1) & ~(pagesize - 1);
    ASSERT_GE(static_cast<uintptr_t>(syscall(SYS_brk, heap_page + pagesize)), heap_page + pagesize);

    ASSERT_THAT(prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, heap_page, pagesize, param.vma_name),
                SyscallSucceeds());

    EXPECT_THAT(
        mprotect(reinterpret_cast<void *>(heap_page), pagesize, PROT_READ | PROT_WRITE | PROT_EXEC),
        SyscallFailsWithErrno(EACCES));
  }));
}

// Checks that renaming or clearing the VMA name of `[stack]` via `PR_SET_VMA_ANON_NAME` does not
// bypass the `execstack` permission check on `mprotect(..., PROT_EXEC)`.
TEST_P(VmaRename, ExecStackDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const auto param = GetParam();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mprotect_execmem_t:s0", [&] {
    const size_t pagesize = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    void *stack_page = GetCurrentStackPage();

    std::string maps;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/maps", &maps));
    auto stack_mapping =
        test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(stack_page), maps);
    ASSERT_TRUE(stack_mapping.has_value());
    ASSERT_EQ(stack_mapping->pathname, "[stack]");
    ASSERT_THAT(prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, stack_mapping->start,
                      stack_mapping->end - stack_mapping->start, param.vma_name),
                SyscallSucceeds());

    // Run `mprotect` on a worker thread so `execstack` is checked against the initial stack VMA
    // rather than the caller's own stack pointer.
    std::thread worker([stack_page, pagesize] {
      EXPECT_THAT(mprotect(stack_page, pagesize, PROT_READ | PROT_WRITE | PROT_EXEC),
                  SyscallFailsWithErrno(EACCES));
    });
    worker.join();
  }));
}

INSTANTIATE_TEST_SUITE_P(MProtectTest, VmaRename,
                         testing::Values(VmaNameParam{"SetName", "renamed"},
                                         VmaNameParam{"ClearName", nullptr}),
                         [](const testing::TestParamInfo<VmaNameParam> &info) {
                           return info.param.test_name;
                         });

struct ExecheapVsExecmodParam {
  const char *test_name;
  const char *label;
  bool expect_success;
};

void PrintTo(const ExecheapVsExecmodParam &param, std::ostream *os) {
  *os << param.test_name << " (label=\"" << param.label
      << "\", expect_success=" << (param.expect_success ? "true" : "false") << ")";
}

class ExecheapOverridesExecmod : public testing::TestWithParam<ExecheapVsExecmodParam> {};

// Checks that making executable a CoW-modified private file mapping within `[start_brk, brk]`
// checks `execheap` rather than `execmod` (so `execheap` alone suffices even without `execmod`,
// and `execmod` alone is insufficient without `execheap`).
TEST_P(ExecheapOverridesExecmod, CowFileMappingInBrk) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const auto param = GetParam();
  ASSERT_TRUE(RunSubprocessAs(param.label, [&] {
    const size_t pagesize = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    test_helper::ScopedTempDir temp_dir;
    fbl::unique_fd fd = CreateExecmodTestFile(temp_dir, pagesize);
    ASSERT_TRUE(fd.is_valid());

    // Extend `brk` by one page and replace it with a private file mapping.
    const uintptr_t cur_brk = static_cast<uintptr_t>(syscall(SYS_brk, 0));
    const uintptr_t heap_page = (cur_brk + pagesize - 1) & ~(pagesize - 1);
    ASSERT_GE(static_cast<uintptr_t>(syscall(SYS_brk, heap_page + pagesize)), heap_page + pagesize);

    void *const heap_addr = reinterpret_cast<void *>(heap_page);
    void *mapped =
        mmap(heap_addr, pagesize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED, fd.get(), 0);
    ASSERT_EQ(mapped, heap_addr) << strerror(errno);

    // Trigger copy-on-write modification on the private file mapping.
    static_cast<char *>(mapped)[0] = 'j';

    EXPECT_THAT(mprotect(mapped, pagesize, PROT_READ | PROT_EXEC),
                SyscallSucceedsOrFailsWithErrno(param.expect_success, EACCES));
  }));
}

INSTANTIATE_TEST_SUITE_P(MProtectTest, ExecheapOverridesExecmod,
                         testing::Values(
                             ExecheapVsExecmodParam{
                                 "ExecheapAllowed",
                                 "test_u:test_r:test_mprotect_execheap_no_execmod_t:s0",
                                 true,
                             },
                             ExecheapVsExecmodParam{
                                 "ExecheapDenied",
                                 "test_u:test_r:test_mprotect_execmod_yes_t:s0",
                                 false,
                             }),
                         [](const testing::TestParamInfo<ExecheapVsExecmodParam> &info) {
                           return info.param.test_name;
                         });

}  // namespace
