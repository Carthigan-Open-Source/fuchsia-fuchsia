// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/personality.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <optional>
#include <string>
#include <thread>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/io_uring.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

TEST(PersonalityTest, UnameMachineName) {
  struct utsname name;

  int orig_pers = personality(0xffffffff);
  ASSERT_NE(orig_pers, -1);

  // Set personality to PER_LINUX
  int prev = personality(PER_LINUX);
  ASSERT_NE(prev, -1);

  ASSERT_EQ(uname(&name), 0);
#if defined(__aarch64__)
  EXPECT_STREQ(name.machine, "aarch64");
#elif defined(__x86_64__) || defined(__i386__)
  EXPECT_STREQ(name.machine, "x86_64");
#elif defined(__riscv)
  EXPECT_STREQ(name.machine, "riscv64");
#endif

  // Set personality to PER_LINUX32
  prev = personality(PER_LINUX32);
  ASSERT_NE(prev, -1);

  ASSERT_EQ(uname(&name), 0);
#if defined(__aarch64__)
  EXPECT_STREQ(name.machine, "armv8l");
#elif defined(__x86_64__) || defined(__i386__)
  EXPECT_STREQ(name.machine, "i686");
#elif defined(__riscv)
  EXPECT_STREQ(name.machine, "riscv32");
#endif

  // Restore
  personality(orig_pers);
}

namespace {

// Returns the permissions in /proc/self/maps of the mapping containing `addr`, or std::nullopt if
// there is no such mapping.
std::optional<std::string> GetMappingPerms(const void* addr) {
  std::string maps;
  if (!files::ReadFileToString("/proc/self/maps", &maps)) {
    ADD_FAILURE() << "failed to read /proc/self/maps";
    return std::nullopt;
  }
  auto mapping = test_helper::find_memory_mapping(reinterpret_cast<uintptr_t>(addr), maps);
  if (!mapping) {
    return std::nullopt;
  }
  return mapping->perms;
}

// Sets the `READ_IMPLIES_EXEC` personality flag until the returned object is destroyed.
auto ScopedReadImpliesExec() {
  int orig_pers = personality(0xffffffff);
  EXPECT_NE(orig_pers, -1);
  EXPECT_NE(personality(orig_pers | READ_IMPLIES_EXEC), -1);
  return fit::defer([orig_pers]() { personality(orig_pers); });
}

// Mounts a tmpfs with `MS_NOEXEC` on `temp_dir`, until the returned object is destroyed.
auto ScopedNoexecMount(const test_helper::ScopedTempDir& temp_dir) {
  EXPECT_EQ(mount(nullptr, temp_dir.path().c_str(), "tmpfs", MS_NOEXEC, nullptr), 0)
      << strerror(errno);
  return fit::defer([&temp_dir]() { umount2(temp_dir.path().c_str(), MNT_DETACH); });
}

// Creates a file of one page in `temp_dir`.
fbl::unique_fd CreateFile(const test_helper::ScopedTempDir& temp_dir) {
  std::string path = temp_dir.path() + "/file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT, 0755));
  EXPECT_TRUE(fd.is_valid()) << strerror(errno);
  EXPECT_EQ(ftruncate(fd.get(), sysconf(_SC_PAGE_SIZE)), 0) << strerror(errno);
  return fd;
}

}  // namespace

TEST(PersonalityTest, ReadImpliesExecMmap) {
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  {
    auto restore = ScopedReadImpliesExec();

    auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ,
                                                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    EXPECT_EQ(GetMappingPerms(mapping->mapping()), "r-xp");

    // `PROT_EXEC` is only implied by `PROT_READ`.
    auto none_mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_NONE,
                                                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_THAT(none_mapping, SyscallResultIsOk());
    EXPECT_EQ(GetMappingPerms(none_mapping->mapping()), "---p");
  }

  // Without the flag, `PROT_READ` doesn't imply `PROT_EXEC`.
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ,
                                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  EXPECT_EQ(GetMappingPerms(mapping->mapping()), "r--p");
}

TEST(PersonalityTest, ReadImpliesExecMprotect) {
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_NONE,
                                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  {
    auto restore = ScopedReadImpliesExec();
    ASSERT_THAT(mprotect(mapping->mapping(), page_size, PROT_READ | PROT_WRITE), SyscallSucceeds());
    EXPECT_EQ(GetMappingPerms(mapping->mapping()), "rwxp");
  }

  ASSERT_THAT(mprotect(mapping->mapping(), page_size, PROT_READ | PROT_WRITE), SyscallSucceeds());
  EXPECT_EQ(GetMappingPerms(mapping->mapping()), "rw-p");
}

TEST(PersonalityTest, ReadImpliesExecMprotectFile) {
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  test_helper::ScopedTempDir temp_dir;
  struct statvfs buf = {};
  if (statvfs(temp_dir.path().c_str(), &buf) == 0 && (buf.f_flag & ST_NOEXEC) != 0) {
    GTEST_SKIP() << "The temporary directory is on a noexec mount.";
  }
  fbl::unique_fd fd = CreateFile(temp_dir);
  ASSERT_TRUE(fd.is_valid());

  // The file is initially mapped without `PROT_EXEC`, so its backing memory is obtained without
  // execute rights.
  auto mapping =
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_NONE, MAP_PRIVATE, fd.get(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  auto restore = ScopedReadImpliesExec();
  ASSERT_THAT(mprotect(mapping->mapping(), page_size, PROT_READ), SyscallSucceeds());
  EXPECT_EQ(GetMappingPerms(mapping->mapping()), "r-xp");
}

TEST(PersonalityTest, ReadImpliesExecMmapNoexecFile) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
  }
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  test_helper::ScopedTempDir temp_dir;
  auto unmount = ScopedNoexecMount(temp_dir);
  fbl::unique_fd fd = CreateFile(temp_dir);
  ASSERT_TRUE(fd.is_valid());

  auto restore = ScopedReadImpliesExec();
  // Files that can't be executed are still mapped, without `PROT_EXEC`.
  auto mapping =
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_PRIVATE, fd.get(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  EXPECT_EQ(GetMappingPerms(mapping->mapping()), "r--p");
}

TEST(PersonalityTest, ReadImpliesExecMmapIoUring) {
  io_uring_params params = {};
  fbl::unique_fd ring_fd(static_cast<int>(syscall(__NR_io_uring_setup, 1, &params)));
  if (!ring_fd.is_valid()) {
    GTEST_SKIP() << "io_uring is not supported: " << strerror(errno);
  }
  size_t length = params.sq_off.array + params.sq_entries * sizeof(uint32_t);

  auto restore = ScopedReadImpliesExec();
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, length, PROT_READ, MAP_SHARED,
                                               ring_fd.get(), IORING_OFF_SQ_RING);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  std::optional<std::string> perms = GetMappingPerms(mapping->mapping());
  if (test_helper::IsStarnix()) {
    // Starnix doesn't make the memory of the rings, which it shares with the process, executable.
    // It maps the rings without `PROT_EXEC` instead.
    EXPECT_EQ(perms, "r--s");
  } else {
    // Depending on the kernel version, Linux maps the rings with or without `PROT_EXEC`.
    EXPECT_TRUE(perms == "r-xs" || perms == "r--s") << perms.value_or("no mapping");
  }
}

TEST(PersonalityTest, ReadImpliesExecMprotectNoexecFile) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
  }
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  test_helper::ScopedTempDir temp_dir;
  auto unmount = ScopedNoexecMount(temp_dir);
  fbl::unique_fd fd = CreateFile(temp_dir);
  ASSERT_TRUE(fd.is_valid());

  auto mapping =
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_NONE, MAP_PRIVATE, fd.get(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  auto restore = ScopedReadImpliesExec();
  // Mappings that can't be executable are made readable, without `PROT_EXEC`.
  ASSERT_THAT(mprotect(mapping->mapping(), page_size, PROT_READ), SyscallSucceeds());
  EXPECT_EQ(GetMappingPerms(mapping->mapping()), "r--p");
}

TEST(PersonalityTest, ReadImpliesExecMprotectAfterFork) {
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ,
                                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  // The mappings of a forked child may not be mapped yet when it changes their protection.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    auto restore = ScopedReadImpliesExec();
    ASSERT_THAT(mprotect(mapping->mapping(), page_size, PROT_READ), SyscallSucceeds());
    EXPECT_EQ(GetMappingPerms(mapping->mapping()), "r-xp");
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PersonalityTest, ReadImpliesExecMprotectMixedMappings) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Test uses mount() but running without sysadmin. Skipping.";
  }
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  test_helper::ScopedTempDir temp_dir;
  auto unmount = ScopedNoexecMount(temp_dir);
  fbl::unique_fd fd = CreateFile(temp_dir);
  ASSERT_TRUE(fd.is_valid());

  // An anonymous mapping followed by a mapping of a file that can't be executed.
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size * 2, PROT_NONE,
                                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  char* anonymous_page = static_cast<char*>(mapping->mapping());
  char* file_page = anonymous_page + page_size;
  ASSERT_NE(mmap(file_page, page_size, PROT_NONE, MAP_PRIVATE | MAP_FIXED, fd.get(), 0), MAP_FAILED)
      << strerror(errno);

  // `PROT_EXEC` is only implied for the mapping that can be executable.
  auto restore = ScopedReadImpliesExec();
  ASSERT_THAT(mprotect(anonymous_page, page_size * 2, PROT_READ), SyscallSucceeds());
  EXPECT_EQ(GetMappingPerms(anonymous_page), "r-xp");
  EXPECT_EQ(GetMappingPerms(file_page), "r--p");
}

TEST(PersonalityTest, PerThreadIsolationAndForkInheritance) {
  int orig_pers = personality(0xffffffff);
  ASSERT_NE(orig_pers, -1);
  auto restore = fit::defer([orig_pers]() { personality(orig_pers); });
  ASSERT_NE(personality(PER_LINUX), -1);

  struct utsname base_uts = {};
  ASSERT_THAT(uname(&base_uts), SyscallSucceeds());

  std::atomic<bool> aborted{false};
  int forked_child_pers = -1;

  test_helper::Rendezvous worker_spawned = test_helper::MakeRendezvous();
  test_helper::Rendezvous leader_changed = test_helper::MakeRendezvous();

  std::thread worker([&aborted, &base_uts, &forked_child_pers,
                      spawned = std::move(worker_spawned.poker),
                      wait_leader = std::move(leader_changed.holder)]() mutable {
    // Move Rendezvous endpoints into block-scoped locals so an early return on ASSERT_* closes
    // the write pipe FDs during stack unwinding (waking Holder::hold() via POLLHUP).
    auto spawned_poker = std::move(spawned);
    auto leader_holder = std::move(wait_leader);

    EXPECT_EQ(personality(0xffffffff), PER_LINUX);
    spawned_poker.poke();

    // Wait for the leader thread to change its own personality, and verify this worker thread's
    // personality and uname() machine name are unaffected.
    leader_holder.hold();
    if (aborted.load(std::memory_order_acquire)) {
      return;
    }
    EXPECT_EQ(personality(0xffffffff), PER_LINUX);
    struct utsname worker_uts = {};
    ASSERT_THAT(uname(&worker_uts), SyscallSucceeds());
    EXPECT_STREQ(worker_uts.machine, base_uts.machine);

    // Change only the worker thread's personality, then verify both a thread cloned from this
    // non-leader thread (CLONE_THREAD) and a child forked from it inherit the worker's
    // personality rather than the leader's.
    ASSERT_NE(personality(ADDR_NO_RANDOMIZE), -1);
    EXPECT_EQ(personality(0xffffffff), ADDR_NO_RANDOMIZE);

    int nested_thread_pers = -1;
    std::thread nested_worker(
        [&nested_thread_pers] { nested_thread_pers = personality(0xffffffff); });
    nested_worker.join();
    EXPECT_EQ(nested_thread_pers, ADDR_NO_RANDOMIZE);

    test_helper::ScopedPipe child_pipe;
    ASSERT_TRUE(child_pipe.ReadSide().is_valid());
    ASSERT_TRUE(child_pipe.WriteSide().is_valid());
    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
      child_pipe.ReadSide().reset();
      int child_pers = personality(0xffffffff);
      if (child_pers == -1 ||
          HANDLE_EINTR(write(child_pipe.WriteSide().get(), &child_pers, sizeof(child_pers))) !=
              static_cast<ssize_t>(sizeof(child_pers))) {
        _exit(1);
      }
      child_pipe.WriteSide().reset();
      _exit(0);
    }
    bool child_reaped = false;
    auto reap_child = fit::defer([&] {
      if (!child_reaped) {
        kill(child, SIGKILL);
        int status = 0;
        HANDLE_EINTR(waitpid(child, &status, 0));
      }
    });
    child_pipe.WriteSide().reset();
    int child_pers = -1;
    ssize_t n = HANDLE_EINTR(read(child_pipe.ReadSide().get(), &child_pers, sizeof(child_pers)));
    child_pipe.ReadSide().reset();
    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(child, &status, 0)), SyscallSucceedsWithValue(child));
    child_reaped = true;
    EXPECT_TRUE(WIFEXITED(status)) << "status=" << status;
    if (WIFEXITED(status)) {
      EXPECT_EQ(WEXITSTATUS(status), 0);
    }
    ASSERT_EQ(n, static_cast<ssize_t>(sizeof(child_pers)));
    forked_child_pers = child_pers;
  });
  auto cleanup_worker = fit::defer([&] {
    aborted.store(true, std::memory_order_release);
    if (leader_changed.poker.is_valid()) {
      leader_changed.poker.poke();
    }
    if (worker.joinable()) {
      worker.join();
    }
  });

  worker_spawned.holder.hold();

  // Changing the leader's personality updates the leader's uname() machine name and any new
  // thread cloned from it, while leaving the already-running worker thread at PER_LINUX.
  ASSERT_NE(personality(PER_LINUX32), -1);
  EXPECT_EQ(personality(0xffffffff), PER_LINUX32);
  struct utsname leader_uts = {};
  ASSERT_THAT(uname(&leader_uts), SyscallSucceeds());
  EXPECT_STRNE(leader_uts.machine, base_uts.machine);

  int cloned_thread_pers = -1;
  std::thread cloned_worker(
      [&cloned_thread_pers] { cloned_thread_pers = personality(0xffffffff); });
  cloned_worker.join();
  EXPECT_EQ(cloned_thread_pers, PER_LINUX32);

  leader_changed.poker.poke();
  worker.join();

  // Changing the worker's personality is inherited by a child forked from the worker, while the
  // leader's personality remains PER_LINUX32.
  EXPECT_EQ(forked_child_pers, ADDR_NO_RANDOMIZE);
  EXPECT_EQ(personality(0xffffffff), PER_LINUX32);
}
