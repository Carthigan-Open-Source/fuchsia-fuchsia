// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/personality.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <optional>
#include <string>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/io_uring.h>

#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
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

namespace {

constexpr uid_t kUnprivilegedUid = 65534;
constexpr gid_t kUnprivilegedGid = 65534;

pid_t GetTid() { return static_cast<pid_t>(syscall(SYS_gettid)); }

std::string ReadOpenFdFromStart(int fd) {
  EXPECT_THAT(lseek(fd, 0, SEEK_SET), SyscallSucceedsWithValue(0));
  char buf[64] = {};
  ssize_t n = HANDLE_EINTR(read(fd, buf, sizeof(buf)));
  EXPECT_GT(n, 0) << (n == 0 ? "unexpected EOF" : strerror(errno));
  if (n <= 0) {
    return "";
  }
  return std::string(buf, static_cast<size_t>(n));
}

}  // namespace

TEST(PersonalityTest, ProcPidAndTidFormatAndMode) {
  const pid_t pid = getpid();
  const pid_t tid = GetTid();
  const std::string pid_dir = fxl::StringPrintf("/proc/%d", pid);
  const std::string tid_dir = fxl::StringPrintf("/proc/%d/task/%d", pid, tid);
  const std::string pid_pers_path = pid_dir + "/personality";
  const std::string tid_pers_path = tid_dir + "/personality";

  // Directory enumeration lists "personality" in both /proc/<pid> and /proc/<pid>/task/<tid>.
  std::vector<std::string> pid_entries;
  ASSERT_TRUE(files::ReadDirContents(pid_dir, &pid_entries));
  EXPECT_NE(std::find(pid_entries.begin(), pid_entries.end(), "personality"), pid_entries.end());

  std::vector<std::string> tid_entries;
  ASSERT_TRUE(files::ReadDirContents(tid_dir, &tid_entries));
  EXPECT_NE(std::find(tid_entries.begin(), tid_entries.end(), "personality"), tid_entries.end());

  // Both entries are regular files with mode 0400.
  struct stat st = {};
  ASSERT_THAT(stat(pid_pers_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0400));
  ASSERT_THAT(stat(tid_pers_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0400));

  // Save and restore the calling thread's personality.
  int orig_pers = personality(0xffffffff);
  ASSERT_NE(orig_pers, -1);
  auto restore = fit::defer([orig_pers]() { personality(orig_pers); });

  // Formatting matches "%08x\n" and refreshes across lseek(0) on an already-open descriptor.
  ASSERT_NE(personality(PER_LINUX), -1);
  fbl::unique_fd pid_fd(open(pid_pers_path.c_str(), O_RDONLY));
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);
  fbl::unique_fd tid_fd(open(tid_pers_path.c_str(), O_RDONLY));
  ASSERT_TRUE(tid_fd.is_valid()) << strerror(errno);
  EXPECT_EQ(ReadOpenFdFromStart(pid_fd.get()), "00000000\n");
  EXPECT_EQ(ReadOpenFdFromStart(tid_fd.get()), "00000000\n");

  constexpr unsigned int kTestPersona =
      0x4a000000u | static_cast<unsigned int>(PER_LINUX32) | ADDR_NO_RANDOMIZE | STICKY_TIMEOUTS;
  ASSERT_NE(personality(kTestPersona), -1);
  const std::string expected_hex = "4e040008\n";
  EXPECT_EQ(ReadOpenFdFromStart(pid_fd.get()), expected_hex);
  EXPECT_EQ(ReadOpenFdFromStart(tid_fd.get()), expected_hex);

  // Writing to the read-only descriptor fails with EBADF without altering the personality.
  EXPECT_THAT(HANDLE_EINTR(write(pid_fd.get(), "00000000\n", 9)), SyscallFailsWithErrno(EBADF));
  EXPECT_EQ(ReadOpenFdFromStart(pid_fd.get()), expected_hex);

  // Without CAP_DAC_OVERRIDE, opening the 0400 entry for writing fails with EACCES.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    if (test_helper::HasCapability(CAP_DAC_OVERRIDE)) {
      test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    }
    EXPECT_THAT(open(pid_pers_path.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(pid_pers_path.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Looking up a non-existent PID at or above pid_max fails with ENOENT.
  std::string pid_max_str;
  ASSERT_TRUE(files::ReadFileToString("/proc/sys/kernel/pid_max", &pid_max_str));
  char* end = nullptr;
  errno = 0;
  long pid_max = strtol(pid_max_str.c_str(), &end, 10);
  ASSERT_EQ(errno, 0);
  ASSERT_NE(end, pid_max_str.c_str());
  ASSERT_GT(pid_max, 0);
  std::string missing_path = fxl::StringPrintf("/proc/%ld/personality", pid_max);
  EXPECT_THAT(open(missing_path.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
}

TEST(PersonalityTest, ProcPidAndTidPerThreadIsolation) {
  int orig_pers = personality(0xffffffff);
  ASSERT_NE(orig_pers, -1);
  auto restore = fit::defer([orig_pers]() { personality(orig_pers); });
  ASSERT_NE(personality(PER_LINUX), -1);

  const pid_t pid = getpid();
  const pid_t leader_tid = GetTid();
  std::atomic<pid_t> worker_tid{0};
  std::atomic<bool> aborted{false};
  std::atomic<bool> worker_completed{false};

  test_helper::Rendezvous worker_spawned = test_helper::MakeRendezvous();
  test_helper::Rendezvous leader_changed = test_helper::MakeRendezvous();
  test_helper::Rendezvous worker_changed = test_helper::MakeRendezvous();
  test_helper::Rendezvous finish_worker = test_helper::MakeRendezvous();

  std::string forked_child_pers;
  std::thread worker([&worker_tid, &aborted, &worker_completed, &forked_child_pers,
                      spawned = std::move(worker_spawned.poker),
                      wait_leader = std::move(leader_changed.holder),
                      changed = std::move(worker_changed.poker),
                      wait_finish = std::move(finish_worker.holder)]() mutable {
    // Move Rendezvous endpoints into block-scoped locals so an early return on ASSERT_* closes
    // the write pipe FDs during stack unwinding (waking Holder::hold() via POLLHUP).
    auto spawned_poker = std::move(spawned);
    auto leader_holder = std::move(wait_leader);
    auto changed_poker = std::move(changed);
    auto finish_holder = std::move(wait_finish);

    worker_tid.store(GetTid(), std::memory_order_release);
    spawned_poker.poke();

    leader_holder.hold();
    if (aborted.load(std::memory_order_acquire)) {
      return;
    }

    // Change only the worker thread's personality and verify /proc/thread-self/personality
    // reflects the worker while /proc/self/personality reflects the leader, and a child forked
    // from this worker thread exposes the worker's personality in /proc/self/personality.
    ASSERT_NE(personality(ADDR_NO_RANDOMIZE), -1);
    std::string thread_self_pers;
    ASSERT_TRUE(files::ReadFileToString("/proc/thread-self/personality", &thread_self_pers));
    EXPECT_EQ(thread_self_pers, fxl::StringPrintf("%08x\n", ADDR_NO_RANDOMIZE));
    std::string proc_self_pers;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/personality", &proc_self_pers));
    EXPECT_EQ(proc_self_pers, fxl::StringPrintf("%08x\n", PER_LINUX32));

    test_helper::ScopedPipe child_pipe;
    ASSERT_TRUE(child_pipe.ReadSide().is_valid());
    ASSERT_TRUE(child_pipe.WriteSide().is_valid());
    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
      child_pipe.ReadSide().reset();
      int fd = open("/proc/self/personality", O_RDONLY);
      if (fd < 0) {
        _exit(1);
      }
      char child_buf[64] = {};
      ssize_t child_n = HANDLE_EINTR(read(fd, child_buf, sizeof(child_buf)));
      close(fd);
      if (child_n <= 0) {
        _exit(2);
      }
      if (HANDLE_EINTR(write(child_pipe.WriteSide().get(), child_buf,
                             static_cast<size_t>(child_n))) != child_n) {
        _exit(3);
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
    char buf[64] = {};
    ssize_t n = HANDLE_EINTR(read(child_pipe.ReadSide().get(), buf, sizeof(buf)));
    const int read_errno = errno;
    child_pipe.ReadSide().reset();
    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(child, &status, 0)), SyscallSucceedsWithValue(child));
    child_reaped = true;
    EXPECT_TRUE(WIFEXITED(status)) << "status=" << status;
    if (WIFEXITED(status)) {
      EXPECT_EQ(WEXITSTATUS(status), 0);
    }
    ASSERT_GT(n, 0) << (n == 0 ? "unexpected EOF" : strerror(read_errno));
    forked_child_pers.assign(buf, static_cast<size_t>(n));

    worker_completed.store(true, std::memory_order_release);
    changed_poker.poke();
    finish_holder.hold();
  });
  auto cleanup_worker = fit::defer([&] {
    aborted.store(true, std::memory_order_release);
    if (leader_changed.poker.is_valid()) {
      leader_changed.poker.poke();
    }
    if (finish_worker.poker.is_valid()) {
      if (worker_completed.load(std::memory_order_acquire)) {
        finish_worker.poker.poke();
      } else {
        finish_worker.poker = {};
      }
    }
    if (worker.joinable()) {
      worker.join();
    }
  });

  worker_spawned.holder.hold();
  const pid_t wtid = worker_tid.load(std::memory_order_acquire);
  ASSERT_GT(wtid, 0);
  const std::string proc_pid_path = fxl::StringPrintf("/proc/%d/personality", pid);
  const std::string leader_tid_path =
      fxl::StringPrintf("/proc/%d/task/%d/personality", pid, leader_tid);
  const std::string worker_tid_path = fxl::StringPrintf("/proc/%d/task/%d/personality", pid, wtid);

  // Changing the leader's personality updates /proc/<pid>/personality and task/<leader_tid>,
  // while leaving task/<worker_tid> at 00000000.
  ASSERT_NE(personality(PER_LINUX32), -1);
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString(proc_pid_path, &contents));
  EXPECT_EQ(contents, fxl::StringPrintf("%08x\n", PER_LINUX32));
  ASSERT_TRUE(files::ReadFileToString(leader_tid_path, &contents));
  EXPECT_EQ(contents, fxl::StringPrintf("%08x\n", PER_LINUX32));
  ASSERT_TRUE(files::ReadFileToString(worker_tid_path, &contents));
  EXPECT_EQ(contents, "00000000\n");

  leader_changed.poker.poke();
  worker_changed.holder.hold();
  ASSERT_TRUE(worker_completed.load(std::memory_order_acquire));

  // Changing the worker's personality updates task/<worker_tid> and is reflected in a child
  // forked from the worker, while /proc/<pid>/personality remains the leader's personality.
  const std::string expected_worker = fxl::StringPrintf("%08x\n", ADDR_NO_RANDOMIZE);
  ASSERT_TRUE(files::ReadFileToString(worker_tid_path, &contents));
  EXPECT_EQ(contents, expected_worker);
  EXPECT_EQ(forked_child_pers, expected_worker);

  ASSERT_TRUE(files::ReadFileToString(proc_pid_path, &contents));
  EXPECT_EQ(contents, fxl::StringPrintf("%08x\n", PER_LINUX32));

  finish_worker.poker.poke();
  worker.join();
}

TEST(PersonalityTest, ProcPersonalityNonDumpableWithSysPtrace) {
  if (!test_helper::HasCapability(CAP_SYS_PTRACE) ||
      (geteuid() != 0 && !test_helper::HasCapability(CAP_DAC_READ_SEARCH) &&
       !test_helper::HasCapability(CAP_DAC_OVERRIDE))) {
    GTEST_SKIP() << "Requires CAP_SYS_PTRACE and DAC read access (root, CAP_DAC_READ_SEARCH, or "
                    "CAP_DAC_OVERRIDE)";
  }

  const std::string expected_pers = fxl::StringPrintf("%08x\n", PER_LINUX32);
  test_helper::ForkHelper priv_helper;
  priv_helper.KillChildrenOnDestroy();
  test_helper::Rendezvous child_ready = test_helper::MakeRendezvous();
  test_helper::Rendezvous child_done = test_helper::MakeRendezvous();
  pid_t child_pid = priv_helper.RunInForkedProcess(
      [ready = std::move(child_ready.poker), done = std::move(child_done.holder)]() mutable {
        auto ready_poker = std::move(ready);
        auto done_holder = std::move(done);
        ASSERT_NE(personality(PER_LINUX32), -1);
        ASSERT_THAT(prctl(PR_SET_DUMPABLE, 0, 0, 0, 0), SyscallSucceeds());
        ready_poker.poke();
        done_holder.hold();
      });
  ASSERT_GT(child_pid, 0);
  child_ready.holder.hold();
  ASSERT_FALSE(testing::Test::HasFailure());

  std::string contents;
  EXPECT_TRUE(
      files::ReadFileToString(fxl::StringPrintf("/proc/%d/personality", child_pid), &contents));
  EXPECT_EQ(contents, expected_pers);

  child_done.poker.poke();
  ASSERT_TRUE(priv_helper.WaitForChildren());
}

TEST(PersonalityTest, ProcPersonalityPtraceAccessAndLifecycle) {
  const std::string expected_pers = fxl::StringPrintf("%08x\n", PER_LINUX32);

  // Without CAP_SYS_PTRACE, ptrace attach access is checked at read() time (returning EPERM when
  // denied), recovers when dumpability is restored, remains readable on an already-open descriptor
  // while the target is a zombie, and fails with ESRCH once reaped.
  test_helper::ForkHelper unpriv_helper;
  unpriv_helper.KillChildrenOnDestroy();
  unpriv_helper.RunInForkedProcess([&expected_pers] {
    signal(SIGPIPE, SIG_IGN);
    test_helper::DropAllCapabilities();
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE));

    test_helper::ScopedPipe p2c;
    test_helper::ScopedPipe c2p;
    ASSERT_TRUE(p2c.ReadSide().is_valid());
    ASSERT_TRUE(p2c.WriteSide().is_valid());
    ASSERT_TRUE(c2p.ReadSide().is_valid());
    ASSERT_TRUE(c2p.WriteSide().is_valid());

    pid_t target_pid = fork();
    ASSERT_GE(target_pid, 0) << strerror(errno);
    if (target_pid == 0) {
      p2c.WriteSide().reset();
      c2p.ReadSide().reset();
      if (personality(PER_LINUX32) == -1) {
        _exit(1);
      }
      char sync = '1';
      if (HANDLE_EINTR(write(c2p.WriteSide().get(), &sync, 1)) != 1) {
        _exit(1);
      }

      if (HANDLE_EINTR(read(p2c.ReadSide().get(), &sync, 1)) != 1 ||
          prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) != 0) {
        _exit(2);
      }
      if (HANDLE_EINTR(write(c2p.WriteSide().get(), &sync, 1)) != 1) {
        _exit(2);
      }

      if (HANDLE_EINTR(read(p2c.ReadSide().get(), &sync, 1)) != 1 ||
          prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) != 0) {
        _exit(3);
      }
      if (HANDLE_EINTR(write(c2p.WriteSide().get(), &sync, 1)) != 1) {
        _exit(3);
      }

      HANDLE_EINTR(read(p2c.ReadSide().get(), &sync, 1));
      p2c.ReadSide().reset();
      c2p.WriteSide().reset();
      _exit(0);
    }

    bool target_reaped = false;
    auto cleanup_target = fit::defer([&] {
      p2c.WriteSide().reset();
      if (!target_reaped) {
        kill(target_pid, SIGKILL);
        int status = 0;
        HANDLE_EINTR(waitpid(target_pid, &status, 0));
      }
    });

    p2c.ReadSide().reset();
    c2p.WriteSide().reset();
    char sync = 0;
    ASSERT_EQ(HANDLE_EINTR(read(c2p.ReadSide().get(), &sync, 1)), 1);

    // Dumpable target: open() and read() both succeed.
    const std::string target_path = fxl::StringPrintf("/proc/%d/personality", target_pid);
    fbl::unique_fd fd(open(target_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_EQ(ReadOpenFdFromStart(fd.get()), expected_pers);

    // Non-dumpable target without CAP_SYS_PTRACE: zero-length read returns 0, while reading from
    // offset 0 on the already-open descriptor fails with EPERM (lock_trace).
    ASSERT_EQ(HANDLE_EINTR(write(p2c.WriteSide().get(), "x", 1)), 1);
    ASSERT_EQ(HANDLE_EINTR(read(c2p.ReadSide().get(), &sync, 1)), 1);
    ASSERT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
    char buf[64] = {};
    EXPECT_THAT(HANDLE_EINTR(read(fd.get(), buf, 0)), SyscallSucceedsWithValue(0));
    EXPECT_THAT(HANDLE_EINTR(read(fd.get(), buf, sizeof(buf))), SyscallFailsWithErrno(EPERM));

    // Restoring dumpable=1 allows reading from the same descriptor again.
    ASSERT_EQ(HANDLE_EINTR(write(p2c.WriteSide().get(), "x", 1)), 1);
    ASSERT_EQ(HANDLE_EINTR(read(c2p.ReadSide().get(), &sync, 1)), 1);
    EXPECT_EQ(ReadOpenFdFromStart(fd.get()), expected_pers);

    // Letting the target exit into a zombie keeps the already-open descriptor readable.
    ASSERT_EQ(HANDLE_EINTR(write(p2c.WriteSide().get(), "x", 1)), 1);
    p2c.WriteSide().reset();
    c2p.ReadSide().reset();
    ASSERT_TRUE(test_helper::WaitUntilZombie(target_pid));
    EXPECT_EQ(ReadOpenFdFromStart(fd.get()), expected_pers);

    // Reaping the zombie causes subsequent reads from offset 0 to fail with ESRCH.
    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(target_pid, &status, 0)),
                SyscallSucceedsWithValue(target_pid));
    target_reaped = true;
    EXPECT_TRUE(WIFEXITED(status)) << "status=" << status;
    if (WIFEXITED(status)) {
      EXPECT_EQ(WEXITSTATUS(status), 0);
    }
    ASSERT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
    EXPECT_THAT(HANDLE_EINTR(read(fd.get(), buf, sizeof(buf))), SyscallFailsWithErrno(ESRCH));
  });
  ASSERT_TRUE(unpriv_helper.WaitForChildren());
}

TEST(PersonalityTest, ProcPersonalityCrossUidAccess) {
  if (geteuid() != 0 || !test_helper::HasCapability(CAP_SETUID) ||
      !test_helper::HasCapability(CAP_SETGID) || !test_helper::HasCapability(CAP_DAC_READ_SEARCH)) {
    GTEST_SKIP() << "Requires root with CAP_SETUID, CAP_SETGID, and CAP_DAC_READ_SEARCH";
  }

  const std::string expected_pers = fxl::StringPrintf("%08x\n", PER_LINUX32);
  int orig_pers = personality(0xffffffff);
  ASSERT_NE(orig_pers, -1);
  auto restore = fit::defer([orig_pers]() { personality(orig_pers); });
  ASSERT_NE(personality(PER_LINUX32), -1);

  const pid_t parent_pid = getpid();
  const std::string parent_path = fxl::StringPrintf("/proc/%d/personality", parent_pid);
  fbl::unique_fd inherited_fd(open(parent_path.c_str(), O_RDONLY));
  ASSERT_TRUE(inherited_fd.is_valid()) << strerror(errno);
  ASSERT_EQ(ReadOpenFdFromStart(inherited_fd.get()), expected_pers);

  // Cross-UID DAC vs read-time ptrace checks:
  // - Without DAC capabilities, open() on a root-owned 0400 personality file fails with EACCES,
  //   while reading an inherited descriptor fails with EPERM.
  // - With CAP_DAC_READ_SEARCH (bypassing 0400 DAC) and without CAP_SYS_PTRACE, open() succeeds
  //   and read() fails with EPERM.
  test_helper::ForkHelper cross_uid_helper;
  cross_uid_helper.KillChildrenOnDestroy();
  cross_uid_helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedGid,
                                                      /*keep_caps=*/false));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE));

    EXPECT_THAT(open(parent_path.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
    ASSERT_THAT(lseek(inherited_fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
    char buf[64] = {};
    EXPECT_THAT(HANDLE_EINTR(read(inherited_fd.get(), buf, sizeof(buf))),
                SyscallFailsWithErrno(EPERM));
  });
  cross_uid_helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedGid,
                                                      /*keep_caps=*/true));
    test_helper::SetCapabilityEffective(CAP_DAC_READ_SEARCH);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE));

    fbl::unique_fd fd(open(parent_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    char buf[64] = {};
    EXPECT_THAT(HANDLE_EINTR(read(fd.get(), buf, sizeof(buf))), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(cross_uid_helper.WaitForChildren());
}
