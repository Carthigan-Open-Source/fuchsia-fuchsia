// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <elf.h>
#include <fcntl.h>
#include <grp.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <sched.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/fsuid.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cinttypes>
#include <cstdlib>
#include <cstring>
#include <format>
#include <initializer_list>
#include <map>
#include <optional>
#include <sstream>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>
// Extra headers for ProcMeminfoTest.
#include <sys/ioctl.h>
#include <sys/vfs.h>

#include <linux/magic.h>

#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/ashmem.h"
// End Extra headers.

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/perf_event.h>

#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/proc_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

using testing::AnyOf;
using testing::ContainsRegex;
using testing::Eq;

/// Check if the procfs status file shows the correct fsuid number.
void AssertFsuidInProcfsStatus(uid_t fsuid) {
  std::string status_string;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/status", &status_string));
  ASSERT_THAT(status_string,
              testing::ContainsRegex(std::format("Uid:\t[0-9]+\t[0-9]+\t[0-9]+\t{}\n", fsuid)));
}

std::string GetExecChildBinaryPath(std::string_view proc_path = ProcTestBase::kProc) {
  std::string binary_path = test_helper::GetTestResourcePath("procfs_test_exec_child");
  if (access(binary_path.c_str(), X_OK) == 0) {
    return binary_path;
  }
  std::array<char, 4096> exe_buf = {};
  std::string self_exe = std::string(proc_path) + "/self/exe";
  ssize_t exe_len = readlink(self_exe.c_str(), exe_buf.data(), exe_buf.size() - 1);
  if (exe_len > 0) {
    std::string_view exe_view(exe_buf.data(), static_cast<size_t>(exe_len));
    size_t slash = exe_view.rfind('/');
    if (slash != std::string_view::npos) {
      std::string sibling = std::string(exe_view.substr(0, slash + 1)) + "procfs_test_exec_child";
      if (access(sibling.c_str(), X_OK) == 0) {
        return sibling;
      }
    }
  }
  return binary_path;
}

testing::AssertionResult ReadExactFromFd(int fd, void* dst, size_t len) {
  char* out = static_cast<char*>(dst);
  size_t offset = 0;
  while (offset < len) {
    ssize_t n = HANDLE_EINTR(read(fd, out + offset, len - offset));
    if (n < 0) {
      return testing::AssertionFailure() << "read from fd failed: " << strerror(errno);
    }
    if (n == 0) {
      return testing::AssertionFailure()
             << "unexpected EOF reading from fd (got " << offset << " bytes)";
    }
    offset += static_cast<size_t>(n);
  }
  return testing::AssertionSuccess();
}

testing::AssertionResult WaitForChildPoke(int fd) {
  char buf[5] = {};
  testing::AssertionResult res = ReadExactFromFd(fd, buf, sizeof(buf));
  if (!res) {
    return res;
  }
  if (std::string_view(buf, sizeof(buf)) != std::string_view("poke", sizeof(buf))) {
    return testing::AssertionFailure() << "unexpected child handshake bytes";
  }
  return testing::AssertionSuccess();
}

struct ProcfsExecChild {
  pid_t pid = -1;
  test_helper::ScopedPipe stdout_pipe;
  test_helper::ScopedPipe stdin_pipe;
};

testing::AssertionResult SpawnProcfsExecChild(test_helper::ForkHelper& fork_helper,
                                              std::string_view proc_path,
                                              std::initializer_list<const char*> extra_args,
                                              std::initializer_list<const char*> env,
                                              ProcfsExecChild* child) {
  std::string binary_path = GetExecChildBinaryPath(proc_path);
  std::vector<char*> argv;
  argv.reserve(extra_args.size() + 2);
  argv.push_back(const_cast<char*>(binary_path.c_str()));
  for (const char* arg : extra_args) {
    argv.push_back(const_cast<char*>(arg));
  }
  argv.push_back(nullptr);

  std::vector<char*> envp;
  envp.reserve(env.size() + 1);
  for (const char* entry : env) {
    envp.push_back(const_cast<char*>(entry));
  }
  envp.push_back(nullptr);

  child->pid = fork_helper.RunInForkedProcess([child, &binary_path, &argv, &envp] {
    SAFE_SYSCALL(dup2(child->stdin_pipe.ReadSide().get(), STDIN_FILENO));
    child->stdin_pipe.ReadSide().reset();
    child->stdin_pipe.WriteSide().reset();
    SAFE_SYSCALL(dup2(child->stdout_pipe.WriteSide().get(), STDOUT_FILENO));
    child->stdout_pipe.ReadSide().reset();
    child->stdout_pipe.WriteSide().reset();

    SAFE_SYSCALL(execve(binary_path.c_str(), argv.data(), envp.data()));
    _exit(EXIT_FAILURE);
  });

  child->stdin_pipe.ReadSide().reset();
  child->stdout_pipe.WriteSide().reset();

  if (child->pid < 0) {
    return testing::AssertionFailure() << "RunInForkedProcess failed";
  }
  return WaitForChildPoke(child->stdout_pipe.ReadSide().get());
}

class ProcUptimeTest : public ProcTestBase {
 protected:
  void SetUp() override {
    ProcTestBase::SetUp();
    Open();
  }

  void Close() { fd_.reset(); }

  void Open() {
    std::string path = proc_path() + "/uptime";
    fd_.reset(open(path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd_.is_valid());
  }

  double Parse(const char* buf) {
    double uptime, idle;
    int s = sscanf(buf, "%lf %lf\n", &uptime, &idle);
    EXPECT_EQ(s, 2);

    // On Linux `idle` value may decrease, i.e. we cannot expect it to
    // increase with `uptime` (see https://fxbug.dev/42080772). Ignore it.

    return uptime;
  }

  double Read() {
    char buf[100];
    long r = read(fd_.get(), buf, sizeof(buf));
    EXPECT_GT(r, 0);

    return Parse(buf);
  }

  ~ProcUptimeTest() override { Close(); }

  fbl::unique_fd fd_;
};

TEST_F(ProcUptimeTest, UptimeRead) { Read(); }

TEST_F(ProcUptimeTest, UptimeProgressReopen) {
  auto v1 = Read();
  Close();
  sleep(1);
  Open();
  auto v2 = Read();
  EXPECT_GT(v2, v1);
}

// Verify that the reported value is updated after seeking /proc/uptime to the beginning.
TEST_F(ProcUptimeTest, UptimeProgressSeek) {
  auto v1 = Read();

  off_t pos = lseek(fd_.get(), 0, SEEK_SET);
  ASSERT_EQ(pos, 0);

  sleep(1);
  auto v2 = Read();

  EXPECT_GT(v2, v1);
}

// Verify that a valid value is produced even when reading by single char.
TEST_F(ProcUptimeTest, UptimeByChar) {
  auto v1 = Read();
  Open();

  std::string buf;
  char c;
  ssize_t r = read(fd_.get(), &c, 1);
  ASSERT_EQ(r, 1);
  buf.push_back(c);

  // Keep the FD, and then read from a new FD.
  fbl::unique_fd old_fd = std::move(fd_);
  Open();
  auto v2 = Read();

  // Wait for a bit and then read the old FD to the end.
  sleep(1);
  while ((r = read(old_fd.get(), &c, 1)) == 1) {
    buf.push_back(c);
  }

  auto v3 = Parse(buf.c_str());

  // `v3` should be between `v1` and `v2`.
  EXPECT_LE(v1, v3);
  EXPECT_LE(v3, v2);
}

class ProcMeminfoTest : public ProcTestBase {
 protected:
  using MeminfoMap = std::map<std::string, uint64_t>;

  MeminfoMap ParseMeminfo() const {
    std::string contents;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/meminfo", &contents));
    MeminfoMap fields;
    std::istringstream stream(contents);
    std::string line;
    while (std::getline(stream, line)) {
      if (line.empty()) {
        continue;
      }
      size_t colon = line.find(':');
      if (colon == std::string::npos) {
        continue;
      }
      std::string key = line.substr(0, colon);
      std::istringstream rest(line.substr(colon + 1));
      uint64_t value = 0;
      std::string unit;
      if (rest >> value) {
        fields[key] = value;
        if (rest >> unit) {
          EXPECT_EQ(unit, "kB") << line;
        }
      }
    }
    return fields;
  }

  static void CheckMeminfoInvariants(const MeminfoMap& fields) {
    auto get = [&](const char* key) -> uint64_t {
      auto it = fields.find(key);
      EXPECT_NE(it, fields.end()) << "Missing /proc/meminfo key: " << key;
      return it == fields.end() ? 0 : it->second;
    };
    const uint64_t mem_total = get("MemTotal");
    const uint64_t mem_free = get("MemFree");
    const uint64_t mem_available = get("MemAvailable");
    const uint64_t buffers = get("Buffers");
    const uint64_t cached = get("Cached");
    const uint64_t swap_cached = get("SwapCached");
    const uint64_t active_anon = get("Active(anon)");
    const uint64_t inactive_anon = get("Inactive(anon)");
    const uint64_t active_file = get("Active(file)");
    const uint64_t inactive_file = get("Inactive(file)");
    const uint64_t swap_total = get("SwapTotal");
    const uint64_t swap_free = get("SwapFree");
    const uint64_t shmem = get("Shmem");

    EXPECT_GT(mem_total, 0u);
    EXPECT_LE(mem_free, mem_total);
    EXPECT_LE(mem_available, mem_total);
    EXPECT_LE(swap_free, swap_total);
    EXPECT_GE(cached, shmem);
    // On real Linux, concurrent allocations/reclaim between line formats can differ by a few
    // pages, whereas on Starnix all fields come from one clamped snapshot.
    const uint64_t lru_lists = active_anon + inactive_anon + active_file + inactive_file;
    if (test_helper::IsStarnix()) {
      EXPECT_EQ(buffers, 0u);
      EXPECT_EQ(swap_cached, 0u);
      EXPECT_LE(cached, active_file + inactive_file + shmem);
      EXPECT_LE(mem_free + lru_lists, mem_total);
    } else {
      EXPECT_LE(mem_free + lru_lists, mem_total + 1024);
    }
  }

  template <typename Predicate>
  MeminfoMap PollMeminfoUntil(Predicate&& pred, std::chrono::milliseconds timeout) const {
    const auto deadline = std::chrono::steady_clock::now() + timeout;
    MeminfoMap fields = ParseMeminfo();
    while (!pred(fields) && std::chrono::steady_clock::now() < deadline) {
      std::this_thread::sleep_for(std::chrono::milliseconds(10));
      fields = ParseMeminfo();
    }
    return fields;
  }

  static void TouchPages(void* addr, size_t size, size_t page_size) {
    auto* p = static_cast<volatile uint8_t*>(addr);
    for (size_t offset = 0; offset < size; offset += page_size) {
      p[offset] = 0xAB;
    }
  }

  void VerifyShmemAllocationAndFree(const char* label, fit::function<void*(size_t)> allocate,
                                    fit::function<void(void*, size_t)> release) {
    constexpr size_t kAllocBytes = 8 * 1024 * 1024;
    constexpr uint64_t kMinDeltaKb = 7 * 1024;
    constexpr uint64_t kMaxResidualKb = 512;
    constexpr auto kTimeout = std::chrono::seconds(5);
    const size_t page_size = static_cast<size_t>(SAFE_SYSCALL(sysconf(_SC_PAGESIZE)));

    MeminfoMap before = ParseMeminfo();
    ASSERT_TRUE(before.contains("Shmem")) << label;
    CheckMeminfoInvariants(before);
    const uint64_t before_shmem = before["Shmem"];

    void* mapping = allocate(kAllocBytes);
    ASSERT_NE(mapping, nullptr) << label;
    ASSERT_NE(mapping, MAP_FAILED) << label;
    auto cleanup = fit::defer([&] {
      if (mapping != nullptr && mapping != MAP_FAILED) {
        release(mapping, kAllocBytes);
      }
    });
    TouchPages(mapping, kAllocBytes, page_size);

    if (test_helper::IsStarnix()) {
      MeminfoMap after_alloc = PollMeminfoUntil(
          [&](const MeminfoMap& m) {
            auto it = m.find("Shmem");
            return it != m.end() && it->second >= before_shmem + kMinDeltaKb;
          },
          kTimeout);
      CheckMeminfoInvariants(after_alloc);
      ASSERT_GE(after_alloc["Shmem"], before_shmem + kMinDeltaKb) << label;
    } else {
      // On a shared Linux CQ host, /proc/meminfo Shmem is global across concurrent processes, so
      // only verify invariants after touching pages instead of asserting exact global deltas.
      CheckMeminfoInvariants(ParseMeminfo());
    }

    release(mapping, kAllocBytes);
    mapping = nullptr;
    cleanup.cancel();

    if (test_helper::IsStarnix()) {
      MeminfoMap after_free = PollMeminfoUntil(
          [&](const MeminfoMap& m) {
            auto it = m.find("Shmem");
            return it != m.end() && it->second <= before_shmem + kMaxResidualKb;
          },
          kTimeout);
      CheckMeminfoInvariants(after_free);
      EXPECT_LE(after_free["Shmem"], before_shmem + kMaxResidualKb) << label;
    } else {
      CheckMeminfoInvariants(ParseMeminfo());
    }
  }

  std::vector<std::string> ReadMeminfoKeys() const {
    std::string contents;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/meminfo", &contents)) << strerror(errno);
    std::vector<std::string> keys;
    std::istringstream stream(contents);
    std::string line;
    while (std::getline(stream, line)) {
      if (line.empty()) {
        continue;
      }
      size_t colon = line.find(':');
      if (colon == std::string::npos) {
        continue;
      }
      keys.push_back(line.substr(0, colon));
    }
    return keys;
  }
};

TEST_F(ProcMeminfoTest, MeminfoFieldOrder) {
  const std::vector<std::string> keys = ReadMeminfoKeys();
  std::unordered_map<std::string, size_t> index_by_key;
  for (size_t i = 0; i < keys.size(); ++i) {
    EXPECT_TRUE(index_by_key.emplace(keys[i], i).second) << "Duplicate key: " << keys[i];
  }

  // Verify relative (subsequence) order against Linux's /proc/meminfo output, allowing additional
  // Linux-only keys between these fields.
  const std::vector<const char*> expected_order = {
      "MemTotal",   "MemFree",      "MemAvailable",   "Buffers",      "Cached",
      "SwapCached", "Active(anon)", "Inactive(anon)", "Active(file)", "Inactive(file)",
      "SwapTotal",  "SwapFree",     "Shmem",
  };
  std::optional<size_t> prev_index;
  const char* prev_key = nullptr;
  for (const char* key : expected_order) {
    auto it = index_by_key.find(key);
    ASSERT_NE(it, index_by_key.end()) << "Missing /proc/meminfo key: " << key;
    if (prev_index.has_value()) {
      EXPECT_LT(*prev_index, it->second)
          << prev_key << " (line " << *prev_index << ") must precede " << key << " (line "
          << it->second << ")";
    }
    prev_index = it->second;
    prev_key = key;
  }
}

TEST_F(ProcMeminfoTest, MeminfoHasLinuxFieldsAndInvariants) {
  const size_t page_size = static_cast<size_t>(SAFE_SYSCALL(sysconf(_SC_PAGESIZE)));
  fbl::unique_fd memfd(test_helper::MemFdCreate("procfs_meminfo_fields", 0));
  ASSERT_TRUE(memfd.is_valid()) << strerror(errno);
  ASSERT_THAT(ftruncate(memfd.get(), static_cast<off_t>(page_size)), SyscallSucceeds());
  void* addr = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, memfd.get(), 0);
  ASSERT_NE(addr, MAP_FAILED) << strerror(errno);
  auto unmap_guard = fit::defer([&] { EXPECT_THAT(munmap(addr, page_size), SyscallSucceeds()); });
  TouchPages(addr, page_size, page_size);

  MeminfoMap fields = ParseMeminfo();
  for (const char* key :
       {"MemTotal", "MemFree", "MemAvailable", "Buffers", "Cached", "SwapCached", "Active(anon)",
        "Inactive(anon)", "Active(file)", "Inactive(file)", "SwapTotal", "SwapFree", "Shmem"}) {
    EXPECT_TRUE(fields.contains(key)) << "Missing key: " << key;
  }
  EXPECT_GT(fields["Shmem"], 0u);
  CheckMeminfoInvariants(fields);
}

TEST_F(ProcMeminfoTest, MeminfoShmemTracksAllocationsAndFrees) {
  // 1. memfd_create + MAP_SHARED.
  {
    fbl::unique_fd memfd;
    ASSERT_NO_FATAL_FAILURE(VerifyShmemAllocationAndFree(
        "memfd",
        [&](size_t size) -> void* {
          memfd.reset(test_helper::MemFdCreate("procfs_meminfo_shmem", 0));
          if (!memfd.is_valid()) {
            ADD_FAILURE() << strerror(errno);
            return MAP_FAILED;
          }
          if (ftruncate(memfd.get(), static_cast<off_t>(size)) != 0) {
            ADD_FAILURE() << strerror(errno);
            return MAP_FAILED;
          }
          void* addr = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_SHARED, memfd.get(), 0);
          EXPECT_NE(addr, MAP_FAILED) << strerror(errno);
          return addr;
        },
        [&](void* addr, size_t size) {
          EXPECT_THAT(munmap(addr, size), SyscallSucceeds());
          memfd.reset();
        }));
  }

  // 1b. memfd_create + MAP_PRIVATE CoW promotion after close(fd) preserves parent Shmem until
  // munmap.
  {
    constexpr size_t kAllocBytes = 8 * 1024 * 1024;
    constexpr uint64_t kMinDeltaKb = 7 * 1024;
    constexpr uint64_t kMaxResidualKb = 512;
    const size_t page_size = static_cast<size_t>(SAFE_SYSCALL(sysconf(_SC_PAGESIZE)));

    MeminfoMap before = ParseMeminfo();
    CheckMeminfoInvariants(before);
    const uint64_t before_shmem = before["Shmem"];

    fbl::unique_fd memfd(test_helper::MemFdCreate("procfs_meminfo_cow", 0));
    ASSERT_TRUE(memfd.is_valid()) << strerror(errno);
    ASSERT_THAT(ftruncate(memfd.get(), static_cast<off_t>(kAllocBytes)), SyscallSucceeds());
    void* shared = mmap(nullptr, kAllocBytes, PROT_READ | PROT_WRITE, MAP_SHARED, memfd.get(), 0);
    ASSERT_NE(shared, MAP_FAILED) << strerror(errno);
    TouchPages(shared, kAllocBytes, page_size);
    ASSERT_THAT(munmap(shared, kAllocBytes), SyscallSucceeds());

    void* priv = mmap(nullptr, kAllocBytes, PROT_READ, MAP_PRIVATE, memfd.get(), 0);
    ASSERT_NE(priv, MAP_FAILED) << strerror(errno);
    auto unmap_priv =
        fit::defer([&] { EXPECT_THAT(munmap(priv, kAllocBytes), SyscallSucceeds()); });
    memfd.reset();
    ASSERT_THAT(mprotect(priv, page_size, PROT_READ | PROT_WRITE), SyscallSucceeds());
    static_cast<volatile uint8_t*>(priv)[0] = 0xCC;

    if (test_helper::IsStarnix()) {
      MeminfoMap after_cow = PollMeminfoUntil(
          [&](const MeminfoMap& m) {
            auto it = m.find("Shmem");
            return it != m.end() && it->second >= before_shmem + kMinDeltaKb;
          },
          std::chrono::seconds(5));
      CheckMeminfoInvariants(after_cow);
      EXPECT_GE(after_cow["Shmem"], before_shmem + kMinDeltaKb) << "memfd_private_cow";
    }
    unmap_priv.call();
    if (test_helper::IsStarnix()) {
      MeminfoMap after_free = PollMeminfoUntil(
          [&](const MeminfoMap& m) {
            auto it = m.find("Shmem");
            return it != m.end() && it->second <= before_shmem + kMaxResidualKb;
          },
          std::chrono::seconds(5));
      CheckMeminfoInvariants(after_free);
      EXPECT_LE(after_free["Shmem"], before_shmem + kMaxResidualKb) << "memfd_private_cow";
    }
  }

  // 2. tmpfs file (+ tmpfs -o noswap where supported).
  if (test_helper::HasSysAdmin()) {
    for (const char* options : {static_cast<const char*>(nullptr), "noswap"}) {
      test_helper::ScopedTempDir dir;
      if (mount("tmpfs", dir.path().c_str(), "tmpfs", 0, options) != 0) {
        if (options != nullptr) {
          // Linux does not support `-o noswap`; only Starnix does.
          EXPECT_FALSE(test_helper::IsStarnix()) << strerror(errno);
          continue;
        }
        FAIL() << "mount(tmpfs) failed: " << strerror(errno);
      }
      auto unmount_dir =
          fit::defer([&] { EXPECT_THAT(umount(dir.path().c_str()), SyscallSucceeds()); });
      std::string file_path = dir.path() + "/shmem_test_file";
      fbl::unique_fd fd(open(file_path.c_str(), O_CREAT | O_RDWR | O_TRUNC, 0600));
      ASSERT_TRUE(fd.is_valid()) << strerror(errno);
      auto unlink_file =
          fit::defer([&] { EXPECT_THAT(unlink(file_path.c_str()), SyscallSucceeds()); });
      ASSERT_NO_FATAL_FAILURE(VerifyShmemAllocationAndFree(
          options == nullptr ? "tmpfs" : "tmpfs_noswap",
          [&](size_t size) -> void* {
            if (ftruncate(fd.get(), static_cast<off_t>(size)) != 0) {
              ADD_FAILURE() << strerror(errno);
              return MAP_FAILED;
            }
            void* addr = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
            EXPECT_NE(addr, MAP_FAILED) << strerror(errno);
            return addr;
          },
          [&](void* addr, size_t size) {
            EXPECT_THAT(munmap(addr, size), SyscallSucceeds());
            fd.reset();
            unlink_file.call();
          }));
    }
  } else {
    struct statfs shm_stat = {};
    if (statfs("/dev/shm", &shm_stat) == 0 && shm_stat.f_type == TMPFS_MAGIC) {
      std::string file_path = "/dev/shm/procfs_meminfo_test_XXXXXX";
      fbl::unique_fd fd(mkstemp(file_path.data()));
      ASSERT_TRUE(fd.is_valid()) << strerror(errno);
      auto unlink_file = fit::defer([&] { unlink(file_path.c_str()); });
      ASSERT_NO_FATAL_FAILURE(VerifyShmemAllocationAndFree(
          "tmpfs_dev_shm",
          [&](size_t size) -> void* {
            if (ftruncate(fd.get(), static_cast<off_t>(size)) != 0) {
              ADD_FAILURE() << strerror(errno);
              return MAP_FAILED;
            }
            void* addr = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
            EXPECT_NE(addr, MAP_FAILED) << strerror(errno);
            return addr;
          },
          [&](void* addr, size_t size) {
            EXPECT_THAT(munmap(addr, size), SyscallSucceeds());
            fd.reset();
            unlink_file.call();
          }));
    }
  }

  // 3. MAP_SHARED | MAP_ANONYMOUS.
  ASSERT_NO_FATAL_FAILURE(VerifyShmemAllocationAndFree(
      "map_shared_anonymous",
      [](size_t size) -> void* {
        void* addr = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
        EXPECT_NE(addr, MAP_FAILED) << strerror(errno);
        return addr;
      },
      [](void* addr, size_t size) { EXPECT_THAT(munmap(addr, size), SyscallSucceeds()); }));

  // 4. /dev/zero MAP_SHARED.
  {
    fbl::unique_fd zero_fd(open("/dev/zero", O_RDWR));
    ASSERT_TRUE(zero_fd.is_valid()) << strerror(errno);
    ASSERT_NO_FATAL_FAILURE(VerifyShmemAllocationAndFree(
        "dev_zero_shared",
        [&](size_t size) -> void* {
          void* addr = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_SHARED, zero_fd.get(), 0);
          EXPECT_NE(addr, MAP_FAILED) << strerror(errno);
          return addr;
        },
        [](void* addr, size_t size) { EXPECT_THAT(munmap(addr, size), SyscallSucceeds()); }));
  }

  // 5. /dev/ashmem where available (MAP_SHARED, fresh MAP_PRIVATE non-inflation, and
  // MAP_PRIVATE alongside MAP_SHARED isolation + Shmem release).
  if (access("/dev/ashmem", F_OK) == 0) {
    ASSERT_NO_FATAL_FAILURE(VerifyShmemAllocationAndFree(
        "ashmem",
        [](size_t size) -> void* {
          fbl::unique_fd fd(open("/dev/ashmem", O_RDWR));
          if (!fd.is_valid()) {
            ADD_FAILURE() << strerror(errno);
            return MAP_FAILED;
          }
          if (ioctl(fd.get(), ASHMEM_SET_SIZE, size) != 0) {
            ADD_FAILURE() << strerror(errno);
            return MAP_FAILED;
          }
          void* addr = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
          EXPECT_NE(addr, MAP_FAILED) << strerror(errno);
          // Closing fd after mmap keeps the ashmem VMO mapped until munmap.
          return addr;
        },
        [](void* addr, size_t size) { EXPECT_THAT(munmap(addr, size), SyscallSucceeds()); }));

    constexpr size_t kAllocBytes = 8 * 1024 * 1024;
    constexpr uint64_t kMinDeltaKb = 7 * 1024;
    constexpr uint64_t kMaxResidualKb = 512;
    const size_t page_size = static_cast<size_t>(SAFE_SYSCALL(sysconf(_SC_PAGESIZE)));

    // 5a. Fresh MAP_PRIVATE ashmem maps anonymously (locking size and returning zeros on read())
    // and must not inflate Shmem when touched.
    {
      MeminfoMap before = ParseMeminfo();
      CheckMeminfoInvariants(before);
      const uint64_t before_shmem = before["Shmem"];

      fbl::unique_fd fd(open("/dev/ashmem", O_RDWR));
      ASSERT_TRUE(fd.is_valid()) << strerror(errno);
      ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, kAllocBytes), SyscallSucceeds());
      void* priv_only =
          mmap(nullptr, kAllocBytes, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd.get(), 0);
      ASSERT_NE(priv_only, MAP_FAILED) << strerror(errno);
      auto unmap_priv_only =
          fit::defer([&] { EXPECT_THAT(munmap(priv_only, kAllocBytes), SyscallSucceeds()); });
      EXPECT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, 2 * kAllocBytes), SyscallFailsWithErrno(EINVAL));
      char byte = 0x5A;
      EXPECT_THAT(read(fd.get(), &byte, 1), SyscallSucceedsWithValue(1));
      EXPECT_EQ(byte, 0);
      fd.reset();
      TouchPages(priv_only, kAllocBytes, page_size);

      if (test_helper::IsStarnix()) {
        MeminfoMap after = PollMeminfoUntil(
            [&](const MeminfoMap& m) {
              auto it = m.find("Shmem");
              return it != m.end() && it->second <= before_shmem + kMaxResidualKb;
            },
            std::chrono::seconds(5));
        CheckMeminfoInvariants(after);
        EXPECT_LE(after["Shmem"], before_shmem + kMaxResidualKb) << "ashmem_private_only";
      } else {
        CheckMeminfoInvariants(ParseMeminfo());
      }
    }

    // 5b. MAP_PRIVATE on an already-MAP_SHARED ashmem fd maps anonymously (zero-filled and
    // isolated from MAP_SHARED) and does not retain the shared backing VMO in Shmem after
    // MAP_SHARED is unmapped and the fd is closed.
    MeminfoMap before = ParseMeminfo();
    CheckMeminfoInvariants(before);
    const uint64_t before_shmem = before["Shmem"];

    fbl::unique_fd fd(open("/dev/ashmem", O_RDWR));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    ASSERT_THAT(ioctl(fd.get(), ASHMEM_SET_SIZE, kAllocBytes), SyscallSucceeds());
    void* shared = mmap(nullptr, kAllocBytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd.get(), 0);
    ASSERT_NE(shared, MAP_FAILED) << strerror(errno);
    auto unmap_shared =
        fit::defer([&] { EXPECT_THAT(munmap(shared, kAllocBytes), SyscallSucceeds()); });
    TouchPages(shared, kAllocBytes, page_size);
    static_cast<volatile uint8_t*>(shared)[0] = 0x11;

    if (test_helper::IsStarnix()) {
      MeminfoMap while_shared = PollMeminfoUntil(
          [&](const MeminfoMap& m) {
            auto it = m.find("Shmem");
            return it != m.end() && it->second >= before_shmem + kMinDeltaKb;
          },
          std::chrono::seconds(5));
      CheckMeminfoInvariants(while_shared);
      EXPECT_GE(while_shared["Shmem"], before_shmem + kMinDeltaKb) << "ashmem_shared_before_unmap";
    }

    void* priv = mmap(nullptr, kAllocBytes, PROT_READ, MAP_PRIVATE, fd.get(), 0);
    ASSERT_NE(priv, MAP_FAILED) << strerror(errno);
    auto unmap_priv =
        fit::defer([&] { EXPECT_THAT(munmap(priv, kAllocBytes), SyscallSucceeds()); });
    fd.reset();
    ASSERT_THAT(mprotect(priv, kAllocBytes, PROT_READ | PROT_WRITE), SyscallSucceeds());
    EXPECT_EQ(static_cast<volatile uint8_t*>(priv)[0], 0u);
    static_cast<volatile uint8_t*>(priv)[0] = 0xCC;
    EXPECT_EQ(static_cast<volatile uint8_t*>(shared)[0], 0x11u);
    unmap_shared.call();

    if (test_helper::IsStarnix()) {
      MeminfoMap after_shared_unmap = PollMeminfoUntil(
          [&](const MeminfoMap& m) {
            auto it = m.find("Shmem");
            return it != m.end() && it->second <= before_shmem + kMaxResidualKb;
          },
          std::chrono::seconds(5));
      CheckMeminfoInvariants(after_shared_unmap);
      EXPECT_LE(after_shared_unmap["Shmem"], before_shmem + kMaxResidualKb)
          << "ashmem_private_after_shared_unmap";
    }

    TouchPages(priv, kAllocBytes, page_size);
    if (test_helper::IsStarnix()) {
      MeminfoMap after_priv_touch = PollMeminfoUntil(
          [&](const MeminfoMap& m) {
            auto it = m.find("Shmem");
            return it != m.end() && it->second <= before_shmem + kMaxResidualKb;
          },
          std::chrono::seconds(5));
      CheckMeminfoInvariants(after_priv_touch);
      EXPECT_LE(after_priv_touch["Shmem"], before_shmem + kMaxResidualKb)
          << "ashmem_private_touched_after_shared_unmap";
    }
    unmap_priv.call();
  }
}

struct Loadavg {
  double load1 = 0;
  double load5 = 0;
  double load15 = 0;
  uint64_t runnable = 0;
  uint64_t existing = 0;
  pid_t last_pid = 0;
};

class ProcLoadavgTest : public ProcTestBase {
 protected:
  Loadavg ReadLoadavg() {
    std::string contents;
    EXPECT_TRUE(files::ReadFileToString(proc_path() + "/loadavg", &contents)) << strerror(errno);
    Loadavg result;
    int consumed = 0;
    EXPECT_EQ(sscanf(contents.c_str(), "%lf %lf %lf %" SCNu64 "/%" SCNu64 " %d\n%n", &result.load1,
                     &result.load5, &result.load15, &result.runnable, &result.existing,
                     &result.last_pid, &consumed),
              6)
        << contents;
    EXPECT_EQ(static_cast<size_t>(consumed), contents.size()) << contents;
    EXPECT_GE(result.load1, 0.0);
    EXPECT_GE(result.load5, 0.0);
    EXPECT_GE(result.load15, 0.0);
    EXPECT_GE(result.runnable, 1u);
    EXPECT_GE(result.existing, result.runnable);
    EXPECT_GT(result.last_pid, 0);
    return result;
  }
};

TEST_F(ProcLoadavgTest, ReadFormat) {
  // Other system tasks or kernel threads may be transiently runnable, so poll briefly for at
  // least one non-runnable task (`kthreadd` / `init` on Starnix, idle tasks on Linux).
  Loadavg sample = ReadLoadavg();
  for (int i = 0; i < 200 && !(sample.runnable >= 1 && sample.runnable < sample.existing); ++i) {
    usleep(10000);
    sample = ReadLoadavg();
  }
  EXPECT_GE(sample.runnable, 1u);
  EXPECT_LT(sample.runnable, sample.existing);
}

TEST_F(ProcLoadavgTest, TaskCountTracksProcessesAndThreads) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP()
        << "Deterministic /proc/loadavg task accounting requires an isolated Starnix kernel";
  }

  constexpr size_t kNumChildren = 3;
  constexpr size_t kNumThreads = 3;

  const Loadavg before = ReadLoadavg();

  int child_ready_pipe[2];
  int child_exit_pipe[2];
  ASSERT_THAT(pipe2(child_ready_pipe, O_CLOEXEC), SyscallSucceeds());
  ASSERT_THAT(pipe2(child_exit_pipe, O_CLOEXEC), SyscallSucceeds());
  fbl::unique_fd child_ready_read(child_ready_pipe[0]);
  fbl::unique_fd child_ready_write(child_ready_pipe[1]);
  fbl::unique_fd child_exit_read(child_exit_pipe[0]);
  fbl::unique_fd child_exit_write(child_exit_pipe[1]);

  std::vector<pid_t> child_pids;
  auto cleanup_children = fit::defer([&] {
    child_exit_write.reset();
    for (pid_t pid : child_pids) {
      kill(pid, SIGKILL);
      waitpid(pid, nullptr, 0);
    }
  });

  for (size_t i = 0; i < kNumChildren; ++i) {
    pid_t pid = fork();
    ASSERT_GE(pid, 0) << strerror(errno);
    if (pid == 0) {
      child_ready_read.reset();
      child_exit_write.reset();
      char byte = 'r';
      if (write(child_ready_write.get(), &byte, 1) != 1) {
        _exit(1);
      }
      child_ready_write.reset();
      if (read(child_exit_read.get(), &byte, 1) < 0) {
        _exit(2);
      }
      _exit(0);
    }
    child_pids.push_back(pid);
  }
  child_ready_write.reset();
  child_exit_read.reset();

  for (size_t i = 0; i < kNumChildren; ++i) {
    char byte = 0;
    ASSERT_EQ(read(child_ready_read.get(), &byte, 1), 1) << strerror(errno);
  }

  // Each single-threaded child process adds exactly one task (its thread-group leader).
  const Loadavg with_children = ReadLoadavg();
  EXPECT_EQ(with_children.existing, before.existing + kNumChildren);
  EXPECT_GE(with_children.last_pid, child_pids.back());

  int thread_ready_pipe[2];
  int thread_exit_pipe[2];
  ASSERT_THAT(pipe2(thread_ready_pipe, O_CLOEXEC), SyscallSucceeds());
  ASSERT_THAT(pipe2(thread_exit_pipe, O_CLOEXEC), SyscallSucceeds());
  fbl::unique_fd thread_ready_read(thread_ready_pipe[0]);
  fbl::unique_fd thread_ready_write(thread_ready_pipe[1]);
  fbl::unique_fd thread_exit_read(thread_exit_pipe[0]);
  fbl::unique_fd thread_exit_write(thread_exit_pipe[1]);

  std::vector<std::thread> threads;
  std::vector<pid_t> thread_tids(kNumThreads, 0);
  auto cleanup_threads = fit::defer([&] {
    thread_exit_write.reset();
    for (std::thread& t : threads) {
      if (t.joinable()) {
        t.join();
      }
    }
  });

  for (size_t i = 0; i < kNumThreads; ++i) {
    threads.emplace_back([&, i] {
      thread_tids[i] = static_cast<pid_t>(syscall(SYS_gettid));
      char byte = 't';
      SAFE_SYSCALL(write(thread_ready_write.get(), &byte, 1));
      SAFE_SYSCALL(read(thread_exit_read.get(), &byte, 1));
    });
  }

  for (size_t i = 0; i < kNumThreads; ++i) {
    char byte = 0;
    ASSERT_EQ(read(thread_ready_read.get(), &byte, 1), 1) << strerror(errno);
  }

  const Loadavg with_threads = ReadLoadavg();
  EXPECT_EQ(with_threads.existing, with_children.existing + kNumThreads);

  // Blocked children and threads wait on pipe reads, and `init` and the kernel threads are idle,
  // so once settled only the thread that reads the file is runnable.
  Loadavg settled = with_threads;
  for (int i = 0; i < 200 && settled.runnable != 1; ++i) {
    usleep(10000);
    settled = ReadLoadavg();
  }
  EXPECT_EQ(settled.runnable, 1u) << "existing=" << settled.existing;

  cleanup_threads.call();
  for (pid_t tid : thread_tids) {
    std::string tid_dir = fxl::StringPrintf("%s/self/task/%d", proc_path().c_str(), tid);
    while (access(tid_dir.c_str(), F_OK) == 0) {
      usleep(1000);
    }
  }

  const Loadavg after_threads = ReadLoadavg();
  EXPECT_EQ(after_threads.existing, with_children.existing);

  child_exit_write.reset();
  for (pid_t pid : child_pids) {
    int status = 0;
    ASSERT_THAT(waitpid(pid, &status, 0), SyscallSucceeds());
    EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0) << status;
  }
  child_pids.clear();
  cleanup_children.cancel();

  const Loadavg after_children = ReadLoadavg();
  EXPECT_EQ(after_children.existing, before.existing);
}

class ProcSysNetTest : public ProcTestBase,
                       public ::testing::WithParamInterface<std::tuple<const char*, const char*>> {
 protected:
  void SetUp() override {
    ProcTestBase::SetUp();
    // Required to open the path below for writing.
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
    }

    auto const& [dev, path_fmt] = GetParam();
    char buf[100] = {};
    sprintf(buf, path_fmt, dev);
    std::string path = proc_path() + "/sys/net" + buf;
    auto sysctl = test_helper::ScopedSysctl::Create(path);
    ASSERT_THAT(sysctl, SyscallResultIsOk()) << "path: " << path;
    scoped_sysctl_ = std::move(sysctl.value());
    fd_.reset(open(path.c_str(), O_RDWR));
    ASSERT_TRUE(fd_.is_valid()) << "path: " + path + "; " + strerror(errno);
  }

  void TearDown() override {
    fd_.reset();
    scoped_sysctl_.Restore();
    ProcTestBase::TearDown();
  }

  fbl::unique_fd fd_;
  test_helper::ScopedSysctl scoped_sysctl_;
};

TEST_P(ProcSysNetTest, Write) {
  // Notably does not include a null terminator, which the kernel will reject.
  const char kWriteBuf[] = {'1'};
  ssize_t n = write(fd_.get(), kWriteBuf, sizeof(kWriteBuf));
  ASSERT_EQ(n, static_cast<ssize_t>(sizeof(kWriteBuf))) << "Failed to write: " << strerror(errno);
}

INSTANTIATE_TEST_SUITE_P(
    ProcSysNetTest, ProcSysNetTest,
    ::testing::Combine(
        ::testing::Values("all", "default"),
        ::testing::Values("/ipv4/neigh/%s/ucast_solicit", "/ipv4/neigh/%s/retrans_time_ms",
                          "/ipv4/neigh/%s/mcast_resolicit", "/ipv6/conf/%s/accept_ra",
                          "/ipv6/conf/%s/dad_transmits", "/ipv6/conf/%s/use_tempaddr",
                          "/ipv6/conf/%s/addr_gen_mode", "/ipv6/conf/%s/stable_secret",
                          "/ipv6/conf/%s/disable_ipv6", "/ipv6/neigh/%s/ucast_solicit",
                          "/ipv6/neigh/%s/retrans_time_ms", "/ipv6/neigh/%s/mcast_resolicit")));

using ProcTest = ProcTestBase;

// Test that after forking without execing, /proc/self/cmdline still works.
TEST_F(ProcTest, CmdlineAfterFork) {
  char cmdline[100];
  int cmdline_fd = open("/proc/self/cmdline", O_RDONLY);
  ASSERT_GT(cmdline_fd, 0) << strerror(errno);
  ssize_t cmdline_len = read(cmdline_fd, cmdline, sizeof(cmdline));
  ASSERT_GT(cmdline_len, 0) << strerror(errno);
  close(cmdline_fd);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    char child_cmdline[100];
    int cmdline_fd = open("/proc/self/cmdline", O_RDONLY);
    ASSERT_GT(cmdline_fd, 0) << strerror(errno);
    ssize_t child_cmdline_len = read(cmdline_fd, child_cmdline, sizeof(child_cmdline));
    ASSERT_GT(child_cmdline_len, 0) << strerror(errno);
    close(cmdline_fd);

    ASSERT_EQ(cmdline_len, child_cmdline_len);
    ASSERT_TRUE(memcmp(cmdline, child_cmdline, cmdline_len) == 0);
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

class ProcTaskDirTest : public ProcTestBase {
 protected:
  void SetUp() override { ProcTestBase::SetUp(); }
};

bool ends_with(const std::string& haystack, const std::string needle) {
  return haystack.rfind(needle) == (haystack.size() - needle.size());
}

std::string ProcSelfDirName() {
  std::string proc_self = fxl::StringPrintf("/proc/%d", getpid());
  struct stat statbuf;
  SAFE_SYSCALL(stat(proc_self.c_str(), &statbuf));
  return proc_self;
}

// Ensure that entries in /proc/pid/. have the correct ownership.  proc(2) says
// that entries are owned by the effective uid of the task. This doesn't seem to
// be exactly what Linux does - Linux seems to assign most directories to the
// euid, and everything else to the real id - but it's not clear exactly what
// Linux is doing from looking at its behavior, so we hew to the man page.
//
// This test ensures that the proc directories *are* set to be owned by the euid
// of the task.
TEST_F(ProcTaskDirTest, PidDirCorrectUidIsEuid) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::HasSysAdmin() || !test_helper::IsStarnix()) {
    GTEST_SKIP() << "PidDirCorrectUid requires root access (to change euid), "
                 << "and currently only works on Starnix";
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    std::string proc_path = ProcSelfDirName();

    int dirfd;
    struct stat pre_stat;
    struct stat euid_stat;

    // Get the original (presumably real) ownership
    ASSERT_NE(-1, dirfd = open(proc_path.c_str(), O_RDONLY))
        << "Error trying to open " << proc_path << ": " << strerror(errno);
    SAFE_SYSCALL(fstat(dirfd, &pre_stat));
    SAFE_SYSCALL(close(dirfd));

    // Set the effective uid.
    uid_t newuid = geteuid() + 1;
    SAFE_SYSCALL(seteuid(newuid));

    // From proc(5): The files inside each /proc/pid directory are normally
    // owned by the effective user and effective group ID of the process.
    // However, as a security measure, the ownership is made root:root
    // if the process's "dumpable" attribute is set to a value other than 1.
    SAFE_SYSCALL(prctl(PR_SET_DUMPABLE, 1));

    // Make sure the effective uid appears to own /proc/self.
    SAFE_SYSCALL(dirfd = open(proc_path.c_str(), O_RDONLY));
    SAFE_SYSCALL(fstat(dirfd, &euid_stat));
    SAFE_SYSCALL(close(dirfd));

    EXPECT_EQ(euid_stat.st_uid, newuid)
        << "owner for " << proc_path << " did not change to correct value";

    std::vector<std::string> dirs;
    files::ReadDirContents(proc_path, &dirs);
    for (const auto& entry : dirs) {
      if ((entry == ".") || (entry == "..")) {
        continue;
      }
      struct stat info;
      auto fname =
          (entry[0] == '/') ? entry : fxl::StringPrintf("%s/%s", proc_path.c_str(), entry.c_str());

      ASSERT_NE(-1, stat(fname.c_str(), &info))
          << "Error reading " << fname << ": " << strerror(errno);

      // Links to other parts of the fs have their original ownership.  S_ISLNK does
      // not currently work on these files.  See https://fxbug.dev/331990255.
      if (ends_with(fname, "/cwd") || ends_with(fname, "/root") || ends_with(fname, "/exe")) {
        continue;
      }

      EXPECT_EQ(info.st_uid, euid_stat.st_uid) << "Wrong owner for file " << fname;
    }
  });
}

// This test ensures that the proc directories aren't set to be owned by the
// fsuid of the task. This is separate from PidDirCorrectUidIsEuid because
// setting the euid implicitly sets the fsuid. We want to check we're not
// accidentally relying on the fsuid.
TEST_F(ProcTaskDirTest, PidDirSetFsuidDoesntChangeOwnership) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::HasSysAdmin() || !test_helper::IsStarnix()) {
    GTEST_SKIP() << "PidDirCorrectUid requires root access (to change euid), "
                 << "and currently only works on Starnix";
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    std::string proc_path = ProcSelfDirName();

    int dirfd;
    struct stat pre_stat;
    struct stat fsuid_stat;
    uid_t newuid;

    // Get the original (presumably real) ownership
    ASSERT_NE(-1, dirfd = open(proc_path.c_str(), O_RDONLY))
        << "Error trying to open " << proc_path << ": " << strerror(errno);
    SAFE_SYSCALL(fstat(dirfd, &pre_stat));
    SAFE_SYSCALL(close(dirfd));

    // Set the fsuid.
    newuid = pre_stat.st_uid + 1;
    ASSERT_EQ(static_cast<const int>(pre_stat.st_uid), setfsuid(newuid)) << "Unexpected fsuid";
    // This is how you check to see if a call to setfsuid worked correctly.
    ASSERT_EQ(static_cast<const int>(newuid), setfsuid(-1)) << "setfsuid not supported";
    AssertFsuidInProcfsStatus(newuid);

    // Make sure that the current owner has *not* changed to the fsuid
    SAFE_SYSCALL(dirfd = open(proc_path.c_str(), O_RDONLY));
    SAFE_SYSCALL(fstat(dirfd, &fsuid_stat));
    SAFE_SYSCALL(close(dirfd));

    EXPECT_NE(fsuid_stat.st_uid, newuid) << "fsuid seen to change incorrectly";
    // Revert the fsuid
    ASSERT_EQ(static_cast<const int>(newuid), setfsuid(pre_stat.st_uid));
    AssertFsuidInProcfsStatus(pre_stat.st_uid);
  });
}

class ProcPidOwnerTest : public ProcTestBase {
 protected:
  static constexpr uid_t kRealUid = 1000;
  static constexpr gid_t kRealGid = 1001;
  static constexpr uid_t kEffectiveUid = 2000;
  static constexpr gid_t kEffectiveGid = 2001;
  static constexpr uid_t kFsUid = 3000;
  static constexpr gid_t kFsGid = 3001;

  void SetUp() override {
    ProcTestBase::SetUp();
    if (!CanSetDistinctCreds()) {
      GTEST_SKIP() << "Requires root with CAP_SETUID, CAP_SETGID, CAP_DAC_OVERRIDE, and "
                      "CAP_DAC_READ_SEARCH";
    }
  }

  static bool CanSetDistinctCreds() {
    return geteuid() == 0 && getegid() == 0 && test_helper::HasCapability(CAP_SETUID) &&
           test_helper::HasCapability(CAP_SETGID) && test_helper::HasCapability(CAP_DAC_OVERRIDE) &&
           test_helper::HasCapability(CAP_DAC_READ_SEARCH);
  }

  // Gives the calling process distinct real (1000:1001), effective (2000:2001), and filesystem
  // (3000:3001) IDs so tests can tell which IDs own /proc/<pid> entries. Retains
  // CAP_DAC_OVERRIDE and CAP_DAC_READ_SEARCH so filesystem ID 3000 can still traverse 0500 fd
  // and fdinfo directories owned by effective ID 2000, and marks the process dumpable so proc(5)
  // keeps its /proc/<pid> entries owned by the effective IDs rather than root:root.
  static void SetDistinctCreds() {
    ASSERT_THAT(prctl(PR_SET_KEEPCAPS, 1), SyscallSucceeds());
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    // setresgid/setresuid set real, effective, and saved IDs, and always reset fsgid/fsuid to
    // egid/euid. Pass kFsGid/kFsUid as the saved IDs so the unprivileged setfsgid/setfsuid calls
    // below are allowed; setfsgid/setfsuid are the only syscalls that can make fsgid != egid and
    // fsuid != euid.
    ASSERT_THAT(setresgid(kRealGid, kEffectiveGid, kFsGid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kRealUid, kEffectiveUid, kFsUid), SyscallSucceeds());
    ASSERT_EQ(setfsgid(kFsGid), static_cast<int>(kEffectiveGid));
    ASSERT_EQ(setfsgid(-1), static_cast<int>(kFsGid));
    ASSERT_EQ(setfsuid(kFsUid), static_cast<int>(kEffectiveUid));
    ASSERT_EQ(setfsuid(-1), static_cast<int>(kFsUid));
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    test_helper::SetCapabilityEffective(CAP_DAC_READ_SEARCH);
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 1), SyscallSucceeds());
  }

  test_helper::ForkHelper fork_helper_;
};

TEST_F(ProcPidOwnerTest, TaskListDirOwnerRefreshesOnStat) {
  fork_helper_.RunInForkedProcess([] {
    fbl::unique_fd task_dir(open("/proc/self/task", O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(task_dir.get(), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(SetDistinctCreds());

    // Keep `task_dir` open so `/proc/self/task` resolves to the existing directory entry rather
    // than creating a new one, and use path-based `stat` because `fstat(task_dir.get(), ...)` does
    // not refresh `/proc/<pid>/task`'s owner on Linux.
    struct stat st{};
    ASSERT_THAT(stat("/proc/self/task", &st), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kEffectiveUid);
    EXPECT_EQ(st.st_gid, kEffectiveGid);
  });
}

TEST_F(ProcPidOwnerTest, TidDirOwnerRefreshesOnStat) {
  fork_helper_.RunInForkedProcess([] {
    long tid = syscall(SYS_gettid);
    ASSERT_THAT(tid, SyscallSucceeds());
    std::string tid_path = fxl::StringPrintf("/proc/self/task/%ld", tid);
    fbl::unique_fd tid_dir(open(tid_path.c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(tid_dir.get(), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(SetDistinctCreds());

    struct stat st{};
    ASSERT_THAT(fstat(tid_dir.get(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kEffectiveUid);
    EXPECT_EQ(st.st_gid, kEffectiveGid);
  });
}

TEST_F(ProcPidOwnerTest, TidDirChildOwnedByCurrentEuid) {
  fork_helper_.RunInForkedProcess([] {
    long tid = syscall(SYS_gettid);
    ASSERT_THAT(tid, SyscallSucceeds());
    std::string tid_path = fxl::StringPrintf("/proc/self/task/%ld", tid);
    fbl::unique_fd tid_dir(open(tid_path.c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(tid_dir.get(), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(SetDistinctCreds());

    // Stat the child relative to `tid_dir` without statting `tid_dir` itself first.
    struct stat st{};
    ASSERT_THAT(fstatat(tid_dir.get(), "stat", &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kEffectiveUid);
    EXPECT_EQ(st.st_gid, kEffectiveGid);
  });
}

TEST_F(ProcPidOwnerTest, PidDirOpenNoAtimeFollowsSetuidWithoutStat) {
  fork_helper_.RunInForkedProcess([] {
    struct stat st{};
    ASSERT_THAT(stat("/proc/self", &st), SyscallSucceeds());

    // Drop privileges without PR_SET_KEEPCAPS so CAP_FOWNER is cleared, then open /proc/self
    // with O_NOATIME without statting it first.
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setgid(kEffectiveGid), SyscallSucceeds());
    ASSERT_THAT(setuid(kEffectiveUid), SyscallSucceeds());
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 1), SyscallSucceeds());
    ASSERT_FALSE(test_helper::HasCapability(CAP_FOWNER));

    fbl::unique_fd fd(open("/proc/self", O_RDONLY | O_DIRECTORY | O_NOATIME));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  });
}

TEST_F(ProcPidOwnerTest, FdLinkOwnedByEuid) {
  fork_helper_.RunInForkedProcess([] {
    test_helper::ScopedPipe pipe;
    ASSERT_TRUE(pipe.ReadSide().is_valid());
    ASSERT_NO_FATAL_FAILURE(SetDistinctCreds());

    std::string path = fxl::StringPrintf("/proc/self/fd/%d", pipe.ReadSide().get());
    struct stat st{};
    ASSERT_THAT(fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kEffectiveUid);
    EXPECT_EQ(st.st_gid, kEffectiveGid);
  });
}

TEST_F(ProcPidOwnerTest, FdInfoOwnedByEuid) {
  fork_helper_.RunInForkedProcess([] {
    test_helper::ScopedPipe pipe;
    ASSERT_TRUE(pipe.ReadSide().is_valid());
    ASSERT_NO_FATAL_FAILURE(SetDistinctCreds());

    std::string path = fxl::StringPrintf("/proc/self/fdinfo/%d", pipe.ReadSide().get());
    struct stat st{};
    ASSERT_THAT(fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kEffectiveUid);
    EXPECT_EQ(st.st_gid, kEffectiveGid);
  });
}

TEST_F(ProcPidOwnerTest, NsLinkOwnedByEuid) {
  fork_helper_.RunInForkedProcess([] {
    ASSERT_NO_FATAL_FAILURE(SetDistinctCreds());

    struct stat st{};
    ASSERT_THAT(fstatat(AT_FDCWD, "/proc/self/ns/mnt", &st, AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kEffectiveUid);
    EXPECT_EQ(st.st_gid, kEffectiveGid);
  });
}

TEST_F(ProcPidOwnerTest, NsTargetOwnedByRoot) {
  fork_helper_.RunInForkedProcess([] {
    ASSERT_NO_FATAL_FAILURE(SetDistinctCreds());

    struct stat st{};
    ASSERT_THAT(stat("/proc/self/ns/mnt", &st), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, 0u);
    EXPECT_EQ(st.st_gid, 0u);
  });
}

TEST_F(ProcTaskDirTest, PidDirCorrectIno) {
  const char kProcPath[] = "/proc/self/status";
  int fd;
  struct stat pre_stat;
  struct stat post_stat;

  SAFE_SYSCALL(fd = open(kProcPath, O_RDONLY));
  SAFE_SYSCALL(fstat(fd, &pre_stat));
  SAFE_SYSCALL(close(fd));

  SAFE_SYSCALL(fd = open(kProcPath, O_RDONLY));
  SAFE_SYSCALL(fstat(fd, &post_stat));
  SAFE_SYSCALL(close(fd));

  ASSERT_EQ(pre_stat.st_ino, post_stat.st_ino) << "Inode number incorrectly seen to change";
}

TEST_F(ProcTaskDirTest, PidDirNotAccessibleAfterExitWithOpenChildFd) {
  test_helper::Rendezvous child_exit = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  pid_t child_pid = helper.RunInForkedProcess(
      [holder = std::move(child_exit.holder)]() mutable { holder.hold(); });

  std::string child_dir = fxl::StringPrintf("/proc/%d", child_pid);
  std::string child_status = child_dir + "/status";
  fbl::unique_fd status_fd(SAFE_SYSCALL(open(child_status.c_str(), O_RDONLY)));

  // Allow the child to exit and reap it while keeping status_fd open.
  child_exit.poker.poke();
  ASSERT_TRUE(helper.WaitForChildren());

  struct stat st;
  EXPECT_THAT(stat(child_dir.c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(stat(child_status.c_str(), &st), SyscallFailsWithErrno(ENOENT));
}

TEST_F(ProcTaskDirTest, PidDirFdLookupsFailAfterExit) {
  test_helper::Rendezvous child_exit = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  pid_t child_pid = helper.RunInForkedProcess(
      [holder = std::move(child_exit.holder)]() mutable { holder.hold(); });

  std::string child_dir = fxl::StringPrintf("/proc/%d", child_pid);
  fbl::unique_fd dirfd(SAFE_SYSCALL(open(child_dir.c_str(), O_RDONLY | O_DIRECTORY)));
  fbl::unique_fd status_fd(SAFE_SYSCALL(openat(dirfd.get(), "status", O_RDONLY)));

  // Allow the child to exit and reap it while keeping the fds open.
  child_exit.poker.poke();
  ASSERT_TRUE(helper.WaitForChildren());

  // The open fds themselves remain valid.
  struct stat st;
  EXPECT_THAT(fstat(dirfd.get(), &st), SyscallSucceeds());
  EXPECT_THAT(fstat(status_fd.get(), &st), SyscallSucceeds());

  // Lookups relative to the dead task's directory fail with ESRCH, whether or not the entry has
  // been looked up before, and even for names that never existed.
  EXPECT_THAT(openat(dirfd.get(), "status", O_RDONLY), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(openat(dirfd.get(), "cmdline", O_RDONLY), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(fstatat(dirfd.get(), "status", &st, 0), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(fstatat(dirfd.get(), "stat", &st, 0), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(fstatat(dirfd.get(), "nonexistent", &st, 0), SyscallFailsWithErrno(ESRCH));
}

TEST_F(ProcTaskDirTest, PidDirFdListingAndReadsFailAfterExit) {
  test_helper::Rendezvous child_exit = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  pid_t child_pid = helper.RunInForkedProcess(
      [holder = std::move(child_exit.holder)]() mutable { holder.hold(); });

  std::string child_dir = fxl::StringPrintf("/proc/%d", child_pid);
  fbl::unique_fd dirfd(SAFE_SYSCALL(open(child_dir.c_str(), O_RDONLY | O_DIRECTORY)));
  fbl::unique_fd status_fd(SAFE_SYSCALL(openat(dirfd.get(), "status", O_RDONLY)));
  fbl::unique_fd task_fd(SAFE_SYSCALL(openat(dirfd.get(), "task", O_RDONLY | O_DIRECTORY)));

  // Allow the child to exit and reap it while keeping the fds open.
  child_exit.poker.poke();
  ASSERT_TRUE(helper.WaitForChildren());

  // Listing the dead task's directories fails with ENOENT.
  char buf[4096];
  EXPECT_THAT(syscall(SYS_getdents64, dirfd.get(), buf, sizeof(buf)),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(syscall(SYS_getdents64, task_fd.get(), buf, sizeof(buf)),
              SyscallFailsWithErrno(ENOENT));

  // Reading an already-open file of the dead task fails with ESRCH.
  EXPECT_THAT(read(status_fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(ESRCH));
}

// Opens /proc/<pid>/`dir` of a child process, and returns it once the child has exited and has
// been reaped.
fbl::unique_fd OpenTaskSubdirOfReapedChild(const char* dir) {
  test_helper::Rendezvous child_exit = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  pid_t child_pid = helper.RunInForkedProcess(
      [holder = std::move(child_exit.holder)]() mutable { holder.hold(); });

  std::string path = fxl::StringPrintf("/proc/%d/%s", child_pid, dir);
  fbl::unique_fd dir_fd(open(path.c_str(), O_RDONLY | O_DIRECTORY));
  EXPECT_TRUE(dir_fd.is_valid()) << path << ": " << strerror(errno);

  // Allow the child to exit and reap it while keeping dir_fd open.
  child_exit.poker.poke();
  EXPECT_TRUE(helper.WaitForChildren());
  return dir_fd;
}

TEST_F(ProcTaskDirTest, AttrDirLookupFailsWithEnoentAfterExit) {
  fbl::unique_fd attr_fd = OpenTaskSubdirOfReapedChild("attr");
  ASSERT_TRUE(attr_fd.is_valid());

  // Unlike lookups relative to the dead task's /proc/<pid> directory, which fail with ESRCH,
  // lookups relative to its attr directory fail with ENOENT.
  EXPECT_THAT(openat(attr_fd.get(), "current", O_RDONLY), SyscallFailsWithErrno(ENOENT));
}

TEST_F(ProcTaskDirTest, AttrDirListingFailsWithEnoentAfterExit) {
  fbl::unique_fd attr_fd = OpenTaskSubdirOfReapedChild("attr");
  ASSERT_TRUE(attr_fd.is_valid());

  // Like listing the dead task's /proc/<pid> directory, listing its attr directory fails with
  // ENOENT.
  char buf[4096];
  EXPECT_THAT(syscall(SYS_getdents64, attr_fd.get(), buf, sizeof(buf)),
              SyscallFailsWithErrno(ENOENT));
}

TEST_F(ProcTaskDirTest, FdDirLookupFailsWithEnoentAfterExit) {
  fbl::unique_fd fd_dir = OpenTaskSubdirOfReapedChild("fd");
  ASSERT_TRUE(fd_dir.is_valid());
  EXPECT_THAT(fbl::unique_fd(openat(fd_dir.get(), "0", O_RDONLY)).get(),
              SyscallFailsWithErrno(ENOENT));
}

TEST_F(ProcTaskDirTest, FdInfoDirLookupFailsWithEnoentAfterExit) {
  fbl::unique_fd fdinfo_dir = OpenTaskSubdirOfReapedChild("fdinfo");
  ASSERT_TRUE(fdinfo_dir.is_valid());
  EXPECT_THAT(fbl::unique_fd(openat(fdinfo_dir.get(), "0", O_RDONLY)).get(),
              SyscallFailsWithErrno(ENOENT));
}

// Returns the d_ino and d_type of each entry of the directory open at `dir_fd`, by name,
// without "." and "..".
std::map<std::string, std::pair<uint64_t, unsigned char>> ListDirEntries(int dir_fd) {
  struct linux_dirent64 {
    uint64_t d_ino;
    int64_t d_off;
    unsigned short d_reclen;
    unsigned char d_type;
    char d_name[];
  };

  std::map<std::string, std::pair<uint64_t, unsigned char>> entries;
  std::vector<uint8_t> buffer(4096);
  long nread;
  while ((nread = syscall(SYS_getdents64, dir_fd, buffer.data(), buffer.size())) > 0) {
    for (long pos = 0; pos < nread;) {
      auto entry = reinterpret_cast<linux_dirent64*>(buffer.data() + pos);
      std::string name(entry->d_name);
      if (name != "." && name != "..") {
        entries[name] = {entry->d_ino, entry->d_type};
      }
      pos += entry->d_reclen;
    }
  }
  EXPECT_EQ(nread, 0) << "getdents64 failed: " << std::strerror(errno);
  return entries;
}

TEST_F(ProcTaskDirTest, AttrDirListsAttributeEntries) {
  auto entries = test_helper::ListDirectory("/proc/self/attr");
  ASSERT_TRUE(entries.is_ok()) << std::strerror(entries.error_value());
  // Linux may also list directories for specific security modules, so only check that the
  // common entries are present.
  for (const char* name : {"current", "prev", "exec", "fscreate", "keycreate", "sockcreate"}) {
    EXPECT_TRUE(entries->contains(name)) << name;
  }
}

TEST_F(ProcTaskDirTest, AttrDirListingMatchesStat) {
  fbl::unique_fd attr_fd(SAFE_SYSCALL(open("/proc/self/attr", O_RDONLY | O_DIRECTORY)));
  auto entries = ListDirEntries(attr_fd.get());
  ASSERT_FALSE(entries.empty());
  for (const auto& [name, ino_and_type] : entries) {
    struct stat st;
    ASSERT_THAT(fstatat(attr_fd.get(), name.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds())
        << name;
    EXPECT_EQ(ino_and_type.first, st.st_ino) << name;
    EXPECT_EQ(ino_and_type.second, IFTODT(st.st_mode)) << name;
  }
}

TEST_F(ProcTaskDirTest, SelfAuxvIsNotEmpty) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/auxv", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
}
TEST_F(ProcTaskDirTest, KthreadAuxvIsEmpty) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/2/auxv", &contents));
  ASSERT_EQ(contents.size(), 0ul);
}

TEST_F(ProcTaskDirTest, SelfCmdlineIsNotEmpty) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/cmdline", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
}
TEST_F(ProcTaskDirTest, KthreadCmdlineIsEmpty) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/2/cmdline", &contents));
  ASSERT_EQ(contents.size(), 0ul);
}

TEST_F(ProcTaskDirTest, SelfEnvironIsNotEmpty) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/environ", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
}
TEST_F(ProcTaskDirTest, KthreadEnvironIsEmpty) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/2/environ", &contents));
  ASSERT_EQ(contents.size(), 0ul);
}

TEST_F(ProcTaskDirTest, SelfExeSymlinkIsValid) {
  char buf[1000];
  ASSERT_THAT(readlink("/proc/self/exe", buf, 1000), testing::Gt(0));
}
TEST_F(ProcTaskDirTest, KthreadExeSymlinkIsNotValid) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  char buf[1000];
  ASSERT_EQ(readlink("/proc/2/exe", buf, 1000), -1);
}

TEST_F(ProcTaskDirTest, SelfSmapsIsNotEmpty) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
}
TEST_F(ProcTaskDirTest, KthreadSmapsIsEmpty) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/2/smaps", &contents));
  ASSERT_EQ(contents.size(), 0ul);
}

TEST_F(ProcTaskDirTest, SelfSmapsRollupIsNotEmpty) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps_rollup", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
  EXPECT_THAT(contents, testing::HasSubstr("[rollup]"));
  EXPECT_THAT(contents, testing::HasSubstr("\nRss:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPss:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPss_Anon:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPss_File:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPss_Shmem:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nShared_Clean:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPrivate_Clean:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPrivate_Dirty:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nAnonymous:"));
}
// Linux 6.6 allows open() without an mm and fails on read() with ESRCH (Linux 6.11+ fails on
// open()).
TEST_F(ProcTaskDirTest, KthreadSmapsRollupReadFails) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  fbl::unique_fd fd(open("/proc/2/smaps_rollup", O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  char buf[1024];
  EXPECT_THAT(read(fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(ESRCH));
}

TEST_F(ProcTaskDirTest, SelfStatIsNotEmpty) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/stat", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
}

std::optional<std::string> ExtractStatComm(const std::string& stat_contents) {
  size_t open_paren = stat_contents.find('(');
  size_t close_paren = stat_contents.rfind(')');
  if (open_paren == std::string::npos || close_paren == std::string::npos ||
      close_paren <= open_paren) {
    return std::nullopt;
  }
  return stat_contents.substr(open_paren + 1, close_paren - open_paren - 1);
}

TEST_F(ProcTaskDirTest, SelfStatCommTruncatedToTaskCommLen) {
  constexpr size_t kMaxCommLen = 15;  // TASK_COMM_LEN - 1

  std::string stat_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/stat", &stat_contents));
  std::optional<std::string> stat_comm = ExtractStatComm(stat_contents);
  ASSERT_TRUE(stat_comm.has_value()) << stat_contents;
  EXPECT_LE(stat_comm->size(), kMaxCommLen) << *stat_comm;

  std::string comm_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/comm", &comm_contents));
  if (!comm_contents.empty() && comm_contents.back() == '\n') {
    comm_contents.pop_back();
  }
  EXPECT_EQ(*stat_comm, comm_contents);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Setting a 16-byte non-null string must truncate the comm field in /proc/self/stat to 15
    // bytes.
    ASSERT_THAT(prctl(PR_SET_NAME, "0123456789abcdef"), SyscallSucceeds());
    std::string child_stat;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/stat", &child_stat));
    std::optional<std::string> child_comm = ExtractStatComm(child_stat);
    ASSERT_TRUE(child_comm.has_value()) << child_stat;
    EXPECT_EQ(*child_comm, "0123456789abcde");

    // Setting a multi-byte UTF-8 string whose codepoint straddles the 15-byte boundary must raw-
    // truncate to 15 bytes rather than expanding invalid trailing UTF-8 into a 3-byte replacement
    // character (\xef\xbf\xbd).
    ASSERT_THAT(prctl(PR_SET_NAME, "0123456789abcd\xc3\xa9"), SyscallSucceeds());
    ASSERT_TRUE(files::ReadFileToString("/proc/self/stat", &child_stat));
    child_comm = ExtractStatComm(child_stat);
    ASSERT_TRUE(child_comm.has_value()) << child_stat;
    EXPECT_EQ(*child_comm, "0123456789abcd\xc3");
    std::string child_comm_file;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/comm", &child_comm_file));
    EXPECT_EQ(child_comm_file, "0123456789abcd\xc3\n");

    // Setting a substring of argv[0] (which triggers TaskCommand::try_embed in Starnix) must still
    // report only the comm name in /proc/self/stat rather than the full argv[0] basename.
    ASSERT_THAT(prctl(PR_SET_NAME, "procfs_test"), SyscallSucceeds());
    ASSERT_TRUE(files::ReadFileToString("/proc/self/stat", &child_stat));
    child_comm = ExtractStatComm(child_stat);
    ASSERT_TRUE(child_comm.has_value()) << child_stat;
    EXPECT_EQ(*child_comm, "procfs_test");
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, KthreadStatIsNotEmpty) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/2/stat", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
}

// Verify that seeking in a pseudo-dynamic file (which uses lazy seek) and subsequently reading from
// it correctly catches up the sequence generator and returns the expected suffix data.
// Uses `/proc/self/cmdline` as it is static during the lifetime of the process.
TEST_F(ProcTaskDirTest, DynamicFileSeek) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/cmdline", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(5));

  fbl::unique_fd fd(open("/proc/self/cmdline", O_RDONLY));
  ASSERT_TRUE(fd.is_valid());

  off_t offset = lseek(fd.get(), 3, SEEK_SET);
  ASSERT_EQ(offset, 3);

  std::string seeked_contents;
  ASSERT_TRUE(files::ReadFileDescriptorToString(fd.get(), &seeked_contents));
  EXPECT_EQ(seeked_contents, contents.substr(3));
}

// Verify that seeking past the end of a pseudo-dynamic file succeeds (lazy seek) and only returns
// EOF when actually reading.
// Uses `/proc/self/cmdline` as it is static during the lifetime of the process.
TEST_F(ProcTaskDirTest, DynamicFileSeekPastEnd) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/cmdline", &contents));

  fbl::unique_fd fd(open("/proc/self/cmdline", O_RDONLY));
  ASSERT_TRUE(fd.is_valid());

  // Seek past the end of the cmdline file.
  off_t target_offset = static_cast<off_t>(contents.size()) + 1;
  off_t offset = lseek(fd.get(), target_offset, SEEK_SET);
  ASSERT_EQ(offset, target_offset);

  // The seek succeeded. Attempting to read should return 0 bytes (EOF) rather than failing.
  char buf;
  EXPECT_THAT(read(fd.get(), &buf, sizeof(buf)), SyscallSucceedsWithValue(0));
}

// Returns a vector holding the elements of the supplied "/proc/pid/stat" contents, with a zeroeth
// element prepended so that the elements align with the positions documented in the man page.
std::vector<std::string> ProcPidStatElements(const std::string& contents) {
  std::istringstream iss(contents);
  std::vector<std::string> result(std::istream_iterator<std::string>{iss},
                                  std::istream_iterator<std::string>{});
  result.insert(result.begin(), std::string());
  return result;
}

TEST_F(ProcTaskDirTest, ParentFieldsZeroedWithoutCapSysPtrace) {
  if (!test_helper::HasCapabilityPermitted(CAP_SYS_PTRACE)) {
    // Technically any capability is sufficient, so that the parent has greater capabilities than
    // the child, so that the child will fail the ptrace read access check.
    GTEST_SKIP() << "Needs the CAP_SYS_PTRACE capability.";
  }
  pid_t parent_pid = getpid();

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Ensure that we do not have the effective CAP_SYS_PTRACE capability.
    test_helper::DropAllCapabilities();

    std::string path = fxl::StringPrintf("/proc/%d/stat", parent_pid);
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(path, &contents));
    auto fields = ProcPidStatElements(contents);

    // The fields requiring a ptrace read access check will be zeroed when the check fails.
    EXPECT_EQ(fields[26], "1") << "startcode(26)";
    EXPECT_EQ(fields[27], "1") << "endcode(27)";
    EXPECT_EQ(fields[28], "0") << "startstack(28)";
    EXPECT_EQ(fields[29], "0") << "kstkesp(29)";
    EXPECT_EQ(fields[30], "0") << "kstkeip(30)";

    EXPECT_EQ(fields[35], "0") << "wchan(35)";

    EXPECT_EQ(fields[45], "0") << "start_data(45)";
    EXPECT_EQ(fields[46], "0") << "end_data(46)";
    EXPECT_EQ(fields[47], "0") << "start_brk(47)";
    EXPECT_EQ(fields[48], "0") << "arg_start(48)";
    EXPECT_EQ(fields[49], "0") << "arg_end(49)";
    EXPECT_EQ(fields[50], "0") << "env_start(50)";
    EXPECT_EQ(fields[51], "0") << "env_end(51)";
    EXPECT_EQ(fields[52], "0") << "exit_code(52)";
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
TEST_F(ProcTaskDirTest, ParentFieldsValidWithCapSysPtrace) {
  if (!test_helper::HasCapabilityPermitted(CAP_SYS_PTRACE)) {
    GTEST_SKIP() << "Needs the CAP_SYS_PTRACE capability.";
  }
  pid_t parent_pid = getpid();

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // We need to have the effective CAP_SYS_PTRACE capability.
    test_helper::SetCapabilityEffective(CAP_SYS_PTRACE);

    std::string path = fxl::StringPrintf("/proc/%d/stat", parent_pid);
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(path, &contents));
    auto fields = ProcPidStatElements(contents);

    // The fields requiring a ptrace read access check will be zeroed when the check fails.
    EXPECT_NE(fields[26], "1") << "startcode(26)";
    EXPECT_NE(fields[27], "1") << "endcode(27)";
    EXPECT_NE(fields[28], "0") << "startstack(28)";

    // kstkesp(29) and kstkeip(30) are typically zero.
    // wchan(35) is zero unless the task is sleeping.

    if (!test_helper::IsStarnix()) {
      // Starnix doesn't yet implement these fields.
      EXPECT_NE(fields[45], "0") << "start_data(45)";
      EXPECT_NE(fields[46], "0") << "end_data(46)";
      EXPECT_NE(fields[47], "0") << "start_brk(47)";
    }

    EXPECT_NE(fields[48], "0") << "arg_start(48)";
    EXPECT_NE(fields[49], "0") << "arg_end(49)";
    EXPECT_NE(fields[50], "0") << "env_start(50)";
    EXPECT_NE(fields[51], "0") << "env_end(51)";

    // exit_code(52) will be zero.
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Observed on Linux: the initial [stack] VMA always extends exactly 128 KiB below the page holding
// the lowest byte of the strings (argv, envp and AT_EXECFN). The pointer area (argc, argv, envp,
// auxv, AT_RANDOM, AT_PLATFORM) and a random amount of padding are carved out of those 128 KiB; the
// remainder is pre-mapped but unused. The VMA size is therefore not the size of the resolved
// argv/envp/auxv but round_up_to_page(strings + one NULL word) + 128 KiB.
//
// This relationship only holds until the process uses more stack than the initial slack and makes
// the VMA grow, so it is measured on a freshly exec'd child that has executed almost nothing,
// rather than on the long-lived test process.
TEST_F(ProcTest, InitialStackVmaSizeIsStringsPlusFixedSlack) {
  constexpr size_t kStackSlackBelowStrings = 128 * 1024;
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));

  test_helper::ForkHelper fork_helper;
  test_helper::ScopedPipe child_stdout;
  test_helper::ScopedPipe child_stdin;
  pid_t child_pid = fork_helper.RunInForkedProcess(
      [child_stdout = &child_stdout.WriteSide(), child_stdin = &child_stdin.ReadSide()]() mutable {
        // Use the pipes for stdin & stdout. Stderr remains unchanged, to allow error output.
        SAFE_SYSCALL(dup2(child_stdin->get(), STDIN_FILENO));
        child_stdin->reset();
        SAFE_SYSCALL(dup2(child_stdout->get(), STDOUT_FILENO));
        child_stdout->reset();

        std::string binary_path = GetExecChildBinaryPath();
        char* const argv[] = {const_cast<char*>(binary_path.c_str()),
                              const_cast<char*>("some-argument"), nullptr};
        char* const envp[] = {const_cast<char*>("SOME_VARIABLE=some-value"), nullptr};
        SAFE_SYSCALL(execve(binary_path.c_str(), argv, envp));
        _exit(EXIT_FAILURE);
      });

  // Wait for the child to indicate that it has exec'd and started.
  test_helper::Rendezvous child_ready = test_helper::MakeRendezvous(std::move(child_stdout));
  child_ready.holder.hold();
  // Let the child exit once we are done, whatever the outcome.
  test_helper::Rendezvous child_exit = test_helper::MakeRendezvous(std::move(child_stdin));
  auto release_child = fit::defer([&] {
    child_exit.poker.poke();
    EXPECT_TRUE(fork_helper.WaitForChildren());
  });

  std::string child_dir = fxl::StringPrintf("%s/%d", proc_path().c_str(), child_pid);

  std::string maps;
  ASSERT_TRUE(files::ReadFileToString(child_dir + "/maps", &maps));
  auto stack = test_helper::find_memory_mapping(
      [](const test_helper::MemoryMapping& mapping) { return mapping.pathname == "[stack]"; },
      maps);
  ASSERT_TRUE(stack.has_value()) << maps;

  std::string stat_contents;
  ASSERT_TRUE(files::ReadFileToString(child_dir + "/stat", &stat_contents));
  auto fields = ProcPidStatElements(stat_contents);
  ASSERT_GE(fields.size(), 52u) << stat_contents;
  // The child has the same word size as this test, so its addresses fit in our uintptr_t.
  auto parse_address = [](const std::string& field) -> uintptr_t {
    char* end = nullptr;
    unsigned long long value = strtoull(field.c_str(), &end, 10);
    EXPECT_TRUE(end != field.c_str() && *end == '\0') << "not a number: " << field;
    return static_cast<uintptr_t>(value);
  };
  uintptr_t arg_start = parse_address(fields[48]);
  uintptr_t env_start = parse_address(fields[50]);

  // /proc/<pid>/auxv is an array of (type, value) pairs of the child's native word size, which is
  // the same as ours since the child is built alongside this test.
  std::string auxv_contents;
  ASSERT_TRUE(files::ReadFileToString(child_dir + "/auxv", &auxv_contents));
  ASSERT_EQ(auxv_contents.size() % (2 * sizeof(unsigned long)), 0u);
  uintptr_t execfn = 0;
  for (size_t offset = 0; offset + 2 * sizeof(unsigned long) <= auxv_contents.size();
       offset += 2 * sizeof(unsigned long)) {
    unsigned long type, value;
    memcpy(&type, auxv_contents.data() + offset, sizeof(type));
    memcpy(&value, auxv_contents.data() + offset + sizeof(type), sizeof(value));
    if (type == AT_EXECFN) {
      execfn = value;
      break;
    }
  }
  ASSERT_NE(execfn, 0u);

  // The strings area consists of the argv strings, the envp strings and the AT_EXECFN string. Only
  // its extent matters here, not the order of the three blocks, so take the lowest start.
  uintptr_t strings_start = std::min({arg_start, env_start, execfn});
  ASSERT_GE(strings_start, stack->start);
  ASSERT_LT(strings_start, stack->end);

  // The VMA ends on a page boundary, so this is equivalent to checking that the VMA size is the
  // strings rounded up to a page plus the slack.
  uintptr_t strings_page = strings_start & ~(page_size - 1);
  EXPECT_EQ(strings_page - stack->start, kStackSlackBelowStrings);
}

TEST_F(ProcTaskDirTest, SelfStatPriorityAndNice) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    auto read_stat_fields = [] {
      std::string contents;
      EXPECT_TRUE(files::ReadFileToString("/proc/self/stat", &contents));
      return ProcPidStatElements(contents);
    };

    sched_param zero_param = {.sched_priority = 0};
    ASSERT_THAT(sched_setscheduler(0, SCHED_OTHER, &zero_param), SyscallSucceeds());
    if (getpriority(PRIO_PROCESS, 0) < 0) {
      ASSERT_THAT(setpriority(PRIO_PROCESS, 0, 0), SyscallSucceeds());
    }

    int initial_nice = getpriority(PRIO_PROCESS, 0);
    auto fields = read_stat_fields();
    ASSERT_GT(fields.size(), 19u);
    EXPECT_EQ(fields[18], std::to_string(20 + initial_nice)) << "priority(18)";
    EXPECT_EQ(fields[19], std::to_string(initial_nice)) << "nice(19)";

    int raised_nice = std::min(19, initial_nice + 5);
    ASSERT_THAT(setpriority(PRIO_PROCESS, 0, raised_nice), SyscallSucceeds());
    fields = read_stat_fields();
    ASSERT_GT(fields.size(), 19u);
    EXPECT_EQ(fields[18], std::to_string(20 + raised_nice)) << "priority(18)";
    EXPECT_EQ(fields[19], std::to_string(raised_nice)) << "nice(19)";

    ASSERT_THAT(sched_setscheduler(0, SCHED_BATCH, &zero_param), SyscallSucceeds());
    fields = read_stat_fields();
    ASSERT_GT(fields.size(), 19u);
    EXPECT_EQ(fields[18], std::to_string(20 + raised_nice)) << "priority(18)";
    EXPECT_EQ(fields[19], std::to_string(raised_nice)) << "nice(19)";

    ASSERT_THAT(sched_setscheduler(0, SCHED_IDLE, &zero_param), SyscallSucceeds());
    fields = read_stat_fields();
    ASSERT_GT(fields.size(), 19u);
    EXPECT_EQ(fields[18], std::to_string(20 + raised_nice)) << "priority(18)";
    EXPECT_EQ(fields[19], std::to_string(raised_nice)) << "nice(19)";

    if (test_helper::HasCapabilityEffective(CAP_SYS_NICE)) {
      ASSERT_THAT(sched_setscheduler(0, SCHED_OTHER, &zero_param), SyscallSucceeds());
      ASSERT_THAT(setpriority(PRIO_PROCESS, 0, -5), SyscallSucceeds());
      fields = read_stat_fields();
      ASSERT_GT(fields.size(), 19u);
      EXPECT_EQ(fields[18], "15") << "priority(18)";
      EXPECT_EQ(fields[19], "-5") << "nice(19)";

      sched_param fifo_param = {.sched_priority = 10};
      ASSERT_THAT(sched_setscheduler(0, SCHED_FIFO, &fifo_param), SyscallSucceeds());
      fields = read_stat_fields();
      ASSERT_GT(fields.size(), 19u);
      EXPECT_EQ(fields[18], "-11") << "priority(18)";
      EXPECT_EQ(fields[19], "-5") << "nice(19)";

      sched_param rr_param = {.sched_priority = 99};
      ASSERT_THAT(sched_setscheduler(0, SCHED_RR, &rr_param), SyscallSucceeds());
      fields = read_stat_fields();
      ASSERT_GT(fields.size(), 19u);
      EXPECT_EQ(fields[18], "-100") << "priority(18)";
      EXPECT_EQ(fields[19], "-5") << "nice(19)";
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, SelfStatmIsNotEmpty) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/statm", &contents));
  ASSERT_THAT(contents.size(), testing::Gt(0));
}
TEST_F(ProcTaskDirTest, KthreadStatmIsAllZeroes) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/2/statm", &contents));
  ASSERT_EQ(contents, "0 0 0 0 0 0 0\n");
}

TEST_F(ProcTaskDirTest, SelfStatusSensibleOutput) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/status", &contents));
  EXPECT_THAT(contents, testing::HasSubstr("Name:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nUmask:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nSigBlk:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nSigPnd:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nShdPnd:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nState:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nTgid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPPid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nUid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nGid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nGroups:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmSize:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmLck:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmRSS:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nRssAnon:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nRssFile:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nRssShmem:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nRssShmem:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmData:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmStk:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmExe:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmSwap:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nThreads:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nVmHWM:"));
}

TEST_F(ProcTaskDirTest, KthreadStatusSensibleOutput) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/2/status", &contents));
  EXPECT_THAT(contents, testing::HasSubstr("Name:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nUmask:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nSigBlk:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nSigPnd:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nShdPnd:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nState:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nTgid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nPPid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nUid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nGid:"));
  EXPECT_THAT(contents, testing::HasSubstr("\nGroups:"));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nVmSize:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nVmRSS:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nRssAnon:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nRssFile:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nRssShmem:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nRssShmem:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nVmData:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nVmStk:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nVmExe:")));
  EXPECT_THAT(contents, Not(testing::HasSubstr("\nVmSwap:")));
  EXPECT_THAT(contents, testing::HasSubstr("\nThreads:"));

  // An idle kernel thread may briefly wake up; poll briefly so both `/proc/2/status` and
  // `/proc/2/stat` observe it sleeping.
  std::string stat;
  bool status_sleeping = contents.find("\nState:\tS (sleeping)") != std::string::npos;
  bool stat_sleeping = false;
  for (int i = 0; i < 200; ++i) {
    if (!status_sleeping && files::ReadFileToString("/proc/2/status", &contents) &&
        contents.find("\nState:\tS (sleeping)") != std::string::npos) {
      status_sleeping = true;
    }
    if (!stat_sleeping && files::ReadFileToString("/proc/2/stat", &stat) &&
        stat.find(") S ") != std::string::npos) {
      stat_sleeping = true;
    }
    if (status_sleeping && stat_sleeping) {
      break;
    }
    usleep(10000);
  }
  EXPECT_TRUE(status_sleeping) << contents;
  EXPECT_TRUE(stat_sleeping) << stat;
}

void ExpectStatusCommEscaped(const std::string& status_path, std::string_view expected_name_line) {
  std::string status;
  ASSERT_TRUE(files::ReadFileToString(status_path, &status)) << status_path;

  constexpr std::array<std::string_view, 7> kUniqueHeaders = {
      "Name:\t", "Tgid:\t", "Pid:\t", "PPid:\t", "Uid:\t", "Gid:\t", "Groups:\t",
  };
  std::array<size_t, kUniqueHeaders.size()> counts{};

  size_t line_start = 0;
  std::string_view first_line;
  bool saw_first_line = false;
  while (line_start < status.size()) {
    size_t line_end = status.find('\n', line_start);
    if (line_end == std::string::npos) {
      line_end = status.size();
    }
    std::string_view line(status.data() + line_start, line_end - line_start);
    if (!saw_first_line) {
      first_line = line;
      saw_first_line = true;
    }
    for (size_t i = 0; i < kUniqueHeaders.size(); ++i) {
      if (line.starts_with(kUniqueHeaders[i])) {
        ++counts[i];
      }
    }
    line_start = line_end + 1;
  }

  ASSERT_TRUE(saw_first_line) << status_path;
  EXPECT_EQ(first_line, expected_name_line) << status_path;
  for (size_t i = 0; i < kUniqueHeaders.size(); ++i) {
    EXPECT_EQ(counts[i], 1u) << status_path << " header=" << kUniqueHeaders[i] << "\n" << status;
  }
}

TEST_F(ProcTaskDirTest, StatusEscapesComm) {
  struct CommCase {
    std::string raw;
    std::string expected_name_line;
    std::string expected_comm_file;
    bool write_via_comm_file;
  };

  const std::vector<CommCase> kCases = {
      // Plain comm control.
      {"plain_comm", "Name:\tplain_comm", "plain_comm\n", false},
      // Embedded newline attempts to inject forged metadata lines.
      {"a\nGroups:\t1007", "Name:\ta\\nGroups:\t1007", "a\nGroups:\t1007\n", false},
      {"a\nUid:\t0", "Name:\ta\\nUid:\t0", "a\nUid:\t0\n", false},
      {"a\nTgid:\t1", "Name:\ta\\nTgid:\t1", "a\nTgid:\t1\n", false},
      // Writing via /proc/self/comm escapes status while preserving raw bytes in comm.
      {"b\nGroups:\t1007", "Name:\tb\\nGroups:\t1007", "b\nGroups:\t1007\n", true},
      // Literal backslash is escaped distinctly from newline.
      {"a\\nb", "Name:\ta\\\\nb", "a\\nb\n", false},
      // Tab is preserved verbatim.
      {"a\tb", "Name:\ta\tb", "a\tb\n", false},
      // Boundary coverage: repeated backslashes and newlines within the 15-byte limit, plus
      // truncation of a 16-byte alternating sequence to 15 bytes.
      {std::string(15, '\n'),
       "Name:\t"
       R"(\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n)",
       std::string(15, '\n') + "\n", false},
      {std::string(15, '\\'), "Name:\t" + std::string(30, '\\'), std::string(15, '\\') + "\n",
       false},
      {"\n\\\n\\\n\\\n\\\n\\\n\\\n\\\n\\",
       "Name:\t"
       R"(\n\\\n\\\n\\\n\\\n\\\n\\\n\\\n)",
       "\n\\\n\\\n\\\n\\\n\\\n\\\n\\\n\n", false},
  };

  const std::string proc = proc_path();
  test_helper::ScopedPipe ready_pipe;
  test_helper::ScopedPipe next_pipe;
  test_helper::ForkHelper helper;

  pid_t child_pid = helper.RunInForkedProcess([&] {
    ready_pipe.ReadSide().reset();
    next_pipe.WriteSide().reset();

    const std::string self_status = proc + "/self/status";
    const std::string task_status =
        fxl::StringPrintf("%s/self/task/%ld/status", proc.c_str(), syscall(SYS_gettid));
    const std::string self_comm = proc + "/self/comm";

    for (const CommCase& tc : kCases) {
      if (tc.write_via_comm_file) {
        fbl::unique_fd fd(open(self_comm.c_str(), O_WRONLY));
        ASSERT_THAT(fd.get(), SyscallSucceeds());
        ASSERT_THAT(write(fd.get(), tc.raw.data(), tc.raw.size()),
                    SyscallSucceedsWithValue(static_cast<ssize_t>(tc.raw.size())));
      } else {
        ASSERT_THAT(prctl(PR_SET_NAME, tc.raw.c_str()), SyscallSucceeds());
      }

      std::string comm_contents;
      ASSERT_TRUE(files::ReadFileToString(self_comm, &comm_contents));
      EXPECT_EQ(comm_contents, tc.expected_comm_file);

      ExpectStatusCommEscaped(self_status, tc.expected_name_line);
      ExpectStatusCommEscaped(task_status, tc.expected_name_line);

      char token = 1;
      ASSERT_THAT(write(ready_pipe.WriteSide().get(), &token, 1), SyscallSucceedsWithValue(1));
      ASSERT_THAT(read(next_pipe.ReadSide().get(), &token, 1), SyscallSucceedsWithValue(1));
    }
  });

  ready_pipe.WriteSide().reset();
  next_pipe.ReadSide().reset();
  auto close_next = fit::defer([&] { next_pipe.WriteSide().reset(); });

  const std::string child_status = fxl::StringPrintf("%s/%d/status", proc.c_str(), child_pid);
  for (const CommCase& tc : kCases) {
    char token = 0;
    ASSERT_THAT(read(ready_pipe.ReadSide().get(), &token, 1), SyscallSucceedsWithValue(1));
    ExpectStatusCommEscaped(child_status, tc.expected_name_line);
    ASSERT_THAT(write(next_pipe.WriteSide().get(), &token, 1), SyscallSucceedsWithValue(1));
  }

  close_next.call();
  ASSERT_TRUE(helper.WaitForChildren());
}

constexpr char kProcSelfFdPath[] = "/proc/self/fd/%d";

TEST_F(ProcTaskDirTest, FdOpath) {
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  fbl::unique_fd opath_fd(SAFE_SYSCALL(open(temp_file.name().c_str(), O_RDONLY | O_PATH)));
  ASSERT_TRUE(opath_fd.is_valid());

  std::string opath_fd_path = fxl::StringPrintf(kProcSelfFdPath, opath_fd.get());
  fbl::unique_fd regular_fd(SAFE_SYSCALL(open(opath_fd_path.c_str(), O_RDONLY)));
  ASSERT_TRUE(regular_fd.is_valid());
}

TEST_F(ProcTaskDirTest, FdOpathMode) {
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  constexpr struct {
    int open_flags;
    mode_t expected_mode;
  } kTestCases[] = {
      {O_RDONLY, S_IFLNK | 0500},
      {O_WRONLY, S_IFLNK | 0300},
      {O_RDWR, S_IFLNK | 0700},
      {O_RDONLY | O_PATH, S_IFLNK | 0000},
      {O_WRONLY | O_PATH, S_IFLNK | 0000},
      {O_RDWR | O_PATH, S_IFLNK | 0000},
  };

  for (const auto& [open_flags, expected_mode] : kTestCases) {
    SCOPED_TRACE(fxl::StringPrintf("open_flags=0x%x", open_flags));
    fbl::unique_fd fd(SAFE_SYSCALL(open(temp_file.name().c_str(), open_flags)));
    ASSERT_TRUE(fd.is_valid());
    std::string fd_path = fxl::StringPrintf(kProcSelfFdPath, fd.get());
    struct stat fd_stat = {};
    SAFE_SYSCALL(fstatat(AT_FDCWD, fd_path.c_str(), &fd_stat, AT_SYMLINK_NOFOLLOW));
    EXPECT_EQ(fd_stat.st_mode, expected_mode);
  }
}

TEST_F(ProcTaskDirTest, FdOpathSymlink) {
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  test_helper::ScopedTempSymlink temp_symlink(temp_file.name().c_str());
  ASSERT_TRUE(temp_symlink);

  fbl::unique_fd symlink_fd(SAFE_SYSCALL(open(temp_symlink.path().c_str(), O_PATH | O_NOFOLLOW)));
  ASSERT_TRUE(symlink_fd.is_valid());

  std::string symlink_fd_path = fxl::StringPrintf(kProcSelfFdPath, symlink_fd.get());
  ASSERT_THAT(open(symlink_fd_path.c_str(), O_RDONLY), SyscallFailsWithErrno(ELOOP));
}

TEST_F(ProcTaskDirTest, TimerslackNsSelf) {
  // We do not need CAP_SYS_NICE to access our own timerslack_ns file.
  test_helper::UnsetCapabilityEffective(CAP_SYS_NICE);

  std::string initial_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/timerslack_ns", &initial_contents));

  std::string new_contents = "1" + initial_contents;
  fbl::unique_fd fd(open("/proc/self/timerslack_ns", O_RDWR));
  if (!fd.is_valid()) {
    if (errno == EROFS) {
      GTEST_SKIP() << "/proc is not writable, skipping";
    } else {
      ADD_FAILURE() << "Failed to open /proc/self/timerslack_ns for writing: " << strerror(errno);
      return;
    }
  }
  ASSERT_NE(write(fd.get(), new_contents.c_str(), new_contents.size()), -1) << errno;
  fd.reset();

  std::string read_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/timerslack_ns", &read_contents));
  EXPECT_EQ(read_contents, new_contents);

  // Writing zero resets to the default value.
  ASSERT_TRUE(files::WriteFile("/proc/self/timerslack_ns", "0"));
  ASSERT_TRUE(files::ReadFileToString("/proc/self/timerslack_ns", &read_contents));
  EXPECT_EQ(read_contents, initial_contents);
}

#ifdef __LP64__
TEST_F(ProcTaskDirTest, TimerslackNsLargeValues) {
  const std::string timerslack_path = proc_path() + "/self/timerslack_ns";
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SYS_NICE);

    std::string initial_contents;
    ASSERT_TRUE(files::ReadFileToString(timerslack_path, &initial_contents));

    bool proc_writable = true;
    {
      fbl::unique_fd fd(open(timerslack_path.c_str(), O_RDWR));
      if (!fd.is_valid()) {
        if (errno == EROFS) {
          proc_writable = false;
        } else {
          FAIL() << "Failed to open " << timerslack_path << " for writing: " << strerror(errno);
        }
      }
    }

    constexpr uint64_t kSignBit = UINT64_C(1) << 63U;
    constexpr uint64_t kValues[] = {kSignBit, UINT64_MAX};
    for (uint64_t value : kValues) {
      std::string value_str = std::to_string(value);
      std::string expected_contents = value_str + "\n";
      std::string read_contents;

      if (proc_writable) {
        ASSERT_TRUE(files::WriteFile(timerslack_path, value_str));
        ASSERT_TRUE(files::ReadFileToString(timerslack_path, &read_contents));
        EXPECT_EQ(read_contents, expected_contents);

        if (value == kSignBit) {
          // Raw PR_GET_TIMERSLACK returns the unsigned value directly; values in [-4095, -1]
          // (such as UINT64_MAX) are interpreted by libc as -errno, so check UINT64_MAX via procfs.
          int64_t got = syscall(SYS_prctl, PR_GET_TIMERSLACK, 0, 0, 0, 0);
          EXPECT_EQ(static_cast<uint64_t>(got), value);
        }

        ASSERT_TRUE(files::WriteFile(timerslack_path, "0"));
        ASSERT_TRUE(files::ReadFileToString(timerslack_path, &read_contents));
        EXPECT_EQ(read_contents, initial_contents);
      }

      ASSERT_THAT(syscall(SYS_prctl, PR_SET_TIMERSLACK, static_cast<unsigned long>(value), 0, 0, 0),
                  SyscallSucceeds());
      ASSERT_TRUE(files::ReadFileToString(timerslack_path, &read_contents));
      EXPECT_EQ(read_contents, expected_contents);
      if (value == kSignBit) {
        int64_t got = syscall(SYS_prctl, PR_GET_TIMERSLACK, 0, 0, 0, 0);
        EXPECT_EQ(static_cast<uint64_t>(got), value);
      }

      // A child created via fork inherits the current timer slack as both current and default.
      test_helper::ForkHelper child_helper;
      child_helper.RunInForkedProcess([&] {
        std::string child_contents;
        ASSERT_TRUE(files::ReadFileToString(timerslack_path, &child_contents));
        EXPECT_EQ(child_contents, expected_contents);
        ASSERT_THAT(syscall(SYS_prctl, PR_SET_TIMERSLACK, 0, 0, 0, 0), SyscallSucceeds());
        ASSERT_TRUE(files::ReadFileToString(timerslack_path, &child_contents));
        EXPECT_EQ(child_contents, expected_contents);
      });
      EXPECT_TRUE(child_helper.WaitForChildren());

      ASSERT_THAT(syscall(SYS_prctl, PR_SET_TIMERSLACK, 0, 0, 0, 0), SyscallSucceeds());
      ASSERT_TRUE(files::ReadFileToString(timerslack_path, &read_contents));
      EXPECT_EQ(read_contents, initial_contents);
    }
  });
  EXPECT_TRUE(helper.WaitForChildren());
}
#endif  // defined(__LP64__)

TEST_F(ProcTaskDirTest, TimerslackNsOtherNoAccess) {
  pid_t parent_pid = getpid();

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Ensure we don't have CAP_SYS_NICE, otherwise we would have access.
    test_helper::DropAllCapabilities();

    std::string path = fxl::StringPrintf("/proc/%d/timerslack_ns", parent_pid);

    // Open succeeds even though the file will not be readable.
    fbl::unique_fd fd(open(path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid());

    // But reading fails.
    char buf[256];
    EXPECT_EQ(read(fd.get(), buf, sizeof(buf)), -1);
    EXPECT_EQ(errno, EPERM);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, TimerslackNsOtherAccessWithCap) {
  if (!test_helper::HasCapabilityPermitted(CAP_SYS_NICE)) {
    GTEST_SKIP() << "Needs the CAP_SYS_NICE capability.";
  }
  pid_t parent_pid = getpid();

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // We need to have the effective CAP_SYS_NICE capability.
    test_helper::SetCapabilityEffective(CAP_SYS_NICE);
    std::string path = fxl::StringPrintf("/proc/%d/timerslack_ns", parent_pid);
    std::string contents;
    EXPECT_TRUE(files::ReadFileToString(path, &contents));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

class ProcTaskLinkCountTest : public ProcTestBase {
 protected:
  void SetUp() override {
    ProcTestBase::SetUp();
    ASSERT_FALSE(HasFatalFailure());
    proc_fd_.reset(SAFE_SYSCALL(open(proc_path().c_str(), O_RDONLY | O_DIRECTORY)));
    ASSERT_FALSE(HasFailure());
  }

  void TearDown() override {
    proc_fd_.reset();
    ProcTestBase::TearDown();
  }

  fbl::unique_fd OpenTaskDir(const std::string& rel_path) {
    return fbl::unique_fd(
        SAFE_SYSCALL(openat(proc_fd_.get(), rel_path.c_str(), O_RDONLY | O_DIRECTORY)));
  }

  // Checks that st_nlink equals `expected` across:
  // 1. fstat() on the already-open `task_fd`,
  // 2. fstatat() on "<pid>/task", and
  // 3. fstatat() on "self/task/" (when inspecting the calling process).
  void ExpectTaskNlink(pid_t pid, int task_fd, nlink_t expected, std::string_view stage) {
    SCOPED_TRACE(stage);
    std::string pid_task_rel = fxl::StringPrintf("%d/task", pid);

    struct stat task_stat = {};
    ASSERT_THAT(fstat(task_fd, &task_stat), SyscallSucceeds());
    EXPECT_EQ(task_stat.st_nlink, expected);

    task_stat = {};
    ASSERT_THAT(fstatat(proc_fd_.get(), pid_task_rel.c_str(), &task_stat, 0), SyscallSucceeds());
    EXPECT_EQ(task_stat.st_nlink, expected);

    if (pid == getpid()) {
      // Keep the trailing slash to match Chromium's IsSingleThreadedImpl("/proc/self/task/").
      task_stat = {};
      ASSERT_THAT(fstatat(proc_fd_.get(), "self/task/", &task_stat, 0), SyscallSucceeds());
      EXPECT_EQ(task_stat.st_nlink, expected);
    }
  }

  static auto SpawnBlockedThread() {
    test_helper::Rendezvous ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous exit = test_helper::MakeRendezvous();
    std::thread t([ready = std::move(ready.poker), exit = std::move(exit.holder)]() mutable {
      ready.poke();
      exit.hold();
    });
    auto guard = fit::defer([exit = std::move(exit.poker), t = std::move(t)]() mutable {
      if (exit) {
        exit.poke();
      }
      if (t.joinable()) {
        t.join();
      }
    });
    ready.holder.hold();
    return guard;
  }

  fbl::unique_fd proc_fd_;
};

TEST_F(ProcTaskLinkCountTest, ReflectsThreadCount) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    fbl::unique_fd self_task_fd = OpenTaskDir("self/task");

    // Single-threaded forked process: ".", "..", and the single /proc/<pid>/task/<tid> entry.
    ExpectTaskNlink(getpid(), self_task_fd.get(), 3, "1 thread");

    auto cleanup_t1 = SpawnBlockedThread();
    ExpectTaskNlink(getpid(), self_task_fd.get(), 4, "2 threads");

    auto cleanup_t2 = SpawnBlockedThread();
    ExpectTaskNlink(getpid(), self_task_fd.get(), 5, "3 threads");
  });
}

TEST_F(ProcTaskLinkCountTest, DropsToTwoOnlyAfterReap) {
  test_helper::Rendezvous child_exit = test_helper::MakeRendezvous();
  test_helper::ForkHelper helper;
  pid_t child_pid = helper.RunInForkedProcess(
      [holder = std::move(child_exit.holder)]() mutable { holder.hold(); });
  auto release_child = fit::defer([&] {
    if (child_exit.poker) {
      child_exit.poker.poke();
    }
  });

  std::string child_task_rel = fxl::StringPrintf("%d/task", child_pid);
  fbl::unique_fd child_task_fd = OpenTaskDir(child_task_rel);

  ExpectTaskNlink(child_pid, child_task_fd.get(), 3, "alive");

  release_child.call();
  siginfo_t siginfo = {};
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PID, child_pid, &siginfo, WEXITED | WNOWAIT)),
              SyscallSucceeds());

  ExpectTaskNlink(child_pid, child_task_fd.get(), 3, "unreaped zombie");

  ASSERT_TRUE(helper.WaitForChildren());

  {
    SCOPED_TRACE("reaped");
    struct stat task_stat = {};
    ASSERT_THAT(fstat(child_task_fd.get(), &task_stat), SyscallSucceeds());
    EXPECT_EQ(task_stat.st_nlink, 2u);
    EXPECT_THAT(fstatat(proc_fd_.get(), child_task_rel.c_str(), &task_stat, 0),
                SyscallFailsWithErrno(ENOENT));
  }
}

class ProcfsTest : public ProcTestBase {
 protected:
  // Verifies whether the input string is a valid UUID in hyphenated format
  // Example:
  // af0af413-58e1-4210-bb57-bc9a9d3ca44a
  // Segment lengths:
  //     8   |  4 |  4 |  4 |   12
  void is_valid_uuid(std::string in) {
    size_t pos = 0;
    std::string token;
    std::array<size_t, 5> lengths = {8, 4, 4, 4, 12};  // Lengths of tokens
    // Some Linux kernels have a newline character at the end
    if (in[in.size() - 1] == '\n') {
      in.pop_back();
    }
    in.append("-");

    // For each hyphen-delimited token of the UUID string
    for (size_t length : lengths) {
      // Grab token
      ASSERT_TRUE((pos = in.find("-")) != std::string::npos);
      token = in.substr(0, pos);
      in.erase(0, pos + 1);
      ASSERT_TRUE(length == token.size());

      // All characters are hexadecimal digits
      ASSERT_TRUE(std::all_of(token.begin(), token.end(), [](char c) { return std::isxdigit(c); }));
    }
  }
};

// Verify /proc/sys/kernel/random/boot_id exists and has the boot UUID
TEST_F(ProcfsTest, ProcSysKernelRandomBootIdExists) {
  std::string uuid;
  EXPECT_EQ(0, access("/proc/sys/kernel/random/boot_id", R_OK));
  EXPECT_TRUE(files::ReadFileToString("/proc/sys/kernel/random/boot_id", &uuid));
  is_valid_uuid(uuid);
}

// Verify that /proc/zoneinfo contains something reasonable.
TEST_F(ProcfsTest, ZoneInfo) {
  auto path = "/proc/zoneinfo";
  EXPECT_EQ(0, access(path, R_OK));
  std::string content;
  ASSERT_TRUE(files::ReadFileToString(path, &content));
  // Ensures that one node has `nr_inactive_file` and `nr_inactive_file`.
  EXPECT_THAT(content, ContainsRegex("(\n|^)Node [0-9]+, zone +[a-zA-Z]+\n"
                                     "  per-node stats\n"
                                     "( {6}.*\n)*"
                                     "      nr_inactive_file [0-9]+\n"
                                     "      nr_active_file [0-9]+\n"));
  // Ensures that one node has `free`, `min`, `low`, `high`, `present`, among others.
  EXPECT_THAT(content, ContainsRegex("(\n|^)Node [0-9]+, zone +[a-zA-Z]+\n"
                                     "(  .*\n)*"
                                     "  pages free     [0-9]+\n"
                                     "(    .*\n)*"
                                     "        min      [0-9]+\n"
                                     "(    .*\n)*"
                                     "        low      [0-9]+\n"
                                     "(    .*\n)*"
                                     "        high     [0-9]+\n"
                                     "(    .*\n)*"
                                     "        present  [0-9]+\n"
                                     "(    .*\n)*"
                                     "  pagesets\n"));

  // On Linux the `Normal` zone may be empty (e.g. x86_64 with < 4GiB of RAM), so only
  // check the watermarks on Starnix, where there is a single `Normal` zone whose
  // watermarks are derived from the host kernel's OOM thresholds.
  if (!test_helper::IsStarnix()) {
    return;
  }

  std::istringstream iss(content);
  std::string line;
  bool in_normal_zone = false;
  std::optional<uint64_t> min_pages;
  std::optional<uint64_t> low_pages;
  std::optional<uint64_t> high_pages;
  std::optional<uint64_t> present_pages;

  while (std::getline(iss, line)) {
    if (line.starts_with("Node ")) {
      in_normal_zone = (line.find("zone   Normal") != std::string::npos);
      continue;
    }
    if (!in_normal_zone) {
      continue;
    }
    std::istringstream line_ss(line);
    std::string key;
    uint64_t val = 0;
    if (line_ss >> key >> val) {
      if (key == "min") {
        min_pages = val;
      } else if (key == "low") {
        low_pages = val;
      } else if (key == "high") {
        high_pages = val;
      } else if (key == "present") {
        present_pages = val;
      }
    }
  }

  ASSERT_TRUE(min_pages.has_value());
  ASSERT_TRUE(low_pages.has_value());
  ASSERT_TRUE(high_pages.has_value());
  ASSERT_TRUE(present_pages.has_value());

  EXPECT_LT(*high_pages, *present_pages);

  // The test realm uses the default watermarks from `starnix_kernel.cml`.
  const long raw_page_size = sysconf(_SC_PAGESIZE);
  ASSERT_GT(raw_page_size, 0);
  const uint64_t page_size = static_cast<uint64_t>(raw_page_size);
  constexpr uint64_t kBytesPerMb = 1024ULL * 1024ULL;
  EXPECT_EQ(*min_pages, (50ULL * kBytesPerMb) / page_size);
  EXPECT_EQ(*low_pages, (150ULL * kBytesPerMb) / page_size);
  EXPECT_EQ(*high_pages, (300ULL * kBytesPerMb) / page_size);
}

// Verify that /proc/vmstat shape is reasonable.
TEST_F(ProcfsTest, VmStatFile) {
  auto path = "/proc/vmstat";
  EXPECT_EQ(0, access(path, R_OK));
  std::string content;
  ASSERT_TRUE(files::ReadFileToString(path, &content));
  // Ensures that one node has `nr_inactive_file` and `nr_inactive_file`.
  EXPECT_THAT(content, ContainsRegex("(\n|^)workingset_refault_file [0-9]+\n"));
  EXPECT_THAT(content, ContainsRegex("(\n|^)nr_inactive_file [0-9]+\n"));
  EXPECT_THAT(content, ContainsRegex("(\n|^)nr_active_file [0-9]+\n"));
  EXPECT_THAT(content, ContainsRegex("(\n|^)pgscan_direct [0-9]+\n"));
  EXPECT_THAT(content, ContainsRegex("(\n|^)pgscan_kswapd [0-9]+\n"));
}

// Verify that /proc/net/dev format is correct.
TEST_F(ProcfsTest, ProcNetDev) {
  auto path = "/proc/net/dev";
  EXPECT_EQ(0, access(path, R_OK));
  std::string content;
  ASSERT_TRUE(files::ReadFileToString(path, &content));

  std::istringstream iss(content);
  std::string line;

  // Header 1
  ASSERT_TRUE(std::getline(iss, line));
  EXPECT_THAT(line, testing::HasSubstr("Inter-|"));

  // Header 2
  ASSERT_TRUE(std::getline(iss, line));
  EXPECT_THAT(line, testing::HasSubstr(" face |"));

  // Interfaces
  bool found_lo = false;
  while (std::getline(iss, line)) {
    // Trim leading spaces
    size_t start = line.find_first_not_of(" ");
    if (start == std::string::npos) {
      continue;  // empty line
    }
    std::string trimmed = line.substr(start);
    size_t colon = trimmed.find(':');
    ASSERT_NE(colon, std::string::npos) << "Line: " << line;
    std::string iface = trimmed.substr(0, colon);
    std::string stats_str = trimmed.substr(colon + 1);

    if (iface == "lo") {
      found_lo = true;
    }

    std::istringstream stats_iss(stats_str);
    uint64_t val;
    int count = 0;
    while (stats_iss >> val) {
      count++;
    }
    EXPECT_EQ(count, 16) << "Interface " << iface << " has " << count << " stats instead of 16";
  }
  EXPECT_TRUE(found_lo) << "lo interface not found in /proc/net/dev";
}

// Verify that writing invalid data to a numeric sysctl results in EINVAL.
TEST_F(ProcfsTest, ProcSysNetInvalidWriteReturnsEinval) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Requires CAP_SYS_ADMIN to write to net interfaces, skipping.";
  }

  // This particular interface is an example of one which requires int-only values.
  std::string path = "/proc/sys/net/ipv4/neigh/default/ucast_solicit";
  fbl::unique_fd fd(open(path.c_str(), O_WRONLY));
  ASSERT_TRUE(fd.is_valid());

  // "As she is spoke," the Linux kernel rejects null terminated values. This is true even if the
  // data value itself is an integer. The presence of non-numerical data alone causes rejection.
  const char kBadBuf[] = {'1', '\0'};
  ssize_t n = write(fd.get(), kBadBuf, sizeof(kBadBuf));

  EXPECT_EQ(n, -1);
  EXPECT_EQ(errno, EINVAL) << "Expected EINVAL when writing non-numeric data to " << path
                           << " but got: " << strerror(errno);
}

// Writes to /proc/sys/kernel/tainted require CAP_SYS_ADMIN; Linux fails them with EPERM,
// before parsing the value.
TEST_F(ProcfsTest, ProcSysKernelTaintedWriteRequiresSysAdmin) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Requires CAP_SYS_ADMIN to open the file for writing, skipping.";
  }

  constexpr char kPath[] = "/proc/sys/kernel/tainted";

  // Writing 0 adds no taint flags, so this is a no-op on both Linux and Starnix.
  {
    fbl::unique_fd fd(open(kPath, O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(write(fd.get(), "0", 1), SyscallSucceedsWithValue(1));
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Open before dropping the capability: the file is mode 0644 and owned by root, so
    // this isolates the write-time capability check from the open-time DAC check.
    fbl::unique_fd fd(open(kPath, O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);

    EXPECT_THAT(write(fd.get(), "0", 1), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

class ProcSelfFdTest : public ProcTestBase {
 protected:
  std::string read_fd_link(int fd) {
    std::string path = fxl::StringPrintf(kProcSelfFdPath, fd);

    std::string links_to(PATH_MAX, 0);
    ssize_t result = SAFE_SYSCALL(readlink(path.c_str(), links_to.data(), links_to.capacity()));
    if (result < 0) {
      return fxl::StringPrintf("readlink() failed: %s", strerror(errno));
    }

    links_to.resize(result);
    return links_to;
  }

  std::string expected_name(const char* kind, int fd) {
    struct stat stat_buf;
    if (SAFE_SYSCALL(fstat(fd, &stat_buf)) != 0) {
      return fxl::StringPrintf("fstat() failed: %s", strerror(errno));
    }
    return fxl::StringPrintf("%s:[%lu]", kind, stat_buf.st_ino);
  }
};

// Validate naming of anonymous pipes as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, AnonymousPipeFdName) {
  int pipes[2];
  ASSERT_EQ(SAFE_SYSCALL(pipe2(pipes, 0)), 0) << "pipe() failed:" << strerror(errno);
  fbl::unique_fd pipe_a(pipes[0]);
  fbl::unique_fd pipe_b(pipes[1]);

  EXPECT_EQ(read_fd_link(pipe_a.get()), expected_name("pipe", pipe_a.get()));
  EXPECT_EQ(read_fd_link(pipe_b.get()), expected_name("pipe", pipe_b.get()));
}

// Validate naming of sockets as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, SocketFdName) {
  fbl::unique_fd sock(SAFE_SYSCALL(socket(AF_UNIX, SOCK_STREAM, 0)));
  ASSERT_TRUE(sock.is_valid()) << "socket() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(sock.get()), expected_name("socket", sock.get()));
}

// Validate naming of memory file descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, MemFdName) {
  constexpr char kMemFdName[] = "just_a_test_mem_fd";
  fbl::unique_fd mem_fd(SAFE_SYSCALL(memfd_create(kMemFdName, 0)));
  ASSERT_TRUE(mem_fd.is_valid()) << "memfd_create() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(mem_fd.get()), fxl::StringPrintf("/memfd:%s (deleted)", kMemFdName));
}

// Validate naming of timerfd descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, TimerFdName) {
  fbl::unique_fd timer_fd(SAFE_SYSCALL(timerfd_create(CLOCK_MONOTONIC, 0)));
  ASSERT_TRUE(timer_fd.is_valid()) << "timerfd_create() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(timer_fd.get()), "anon_inode:[timerfd]");
}

// Validate naming of signalfd descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, SignalFdName) {
  sigset_t mask;
  ASSERT_EQ(sigemptyset(&mask), 0);
  ASSERT_EQ(sigaddset(&mask, SIGHUP), 0);
  fbl::unique_fd signal_fd(SAFE_SYSCALL(signalfd(-1, &mask, 0)));
  ASSERT_TRUE(signal_fd.is_valid()) << "signalfd_create() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(signal_fd.get()), "anon_inode:[signalfd]");
}

// Validate naming of pidfd descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, PidFdName) {
  fbl::unique_fd pid_fd(SAFE_SYSCALL(static_cast<int>(syscall(SYS_pidfd_open, getpid(), 0))));
  ASSERT_TRUE(pid_fd.is_valid()) << "syscall(SYS_pidfd_open) failed:" << strerror(errno);

  std::string result = read_fd_link(pid_fd.get());
  EXPECT_THAT(result, AnyOf(Eq(expected_name("pidfd", pid_fd.get())), Eq("anon_inode:[pidfd]")));
}

// Validate naming of inotify descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, InotifyFdName) {
  fbl::unique_fd inotify_fd(SAFE_SYSCALL(inotify_init()));
  ASSERT_TRUE(inotify_fd.is_valid()) << "inotify_init() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(inotify_fd.get()), "anon_inode:inotify");
}

// Validate naming of epoll descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, EpollFdName) {
  fbl::unique_fd epoll_fd(SAFE_SYSCALL(epoll_create1(0)));
  ASSERT_TRUE(epoll_fd.is_valid()) << "epoll_create1() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(epoll_fd.get()), "anon_inode:[eventpoll]");
}

// Validate naming of eventfd descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, EventFdName) {
  fbl::unique_fd event_fd(SAFE_SYSCALL(eventfd(0, 0)));
  ASSERT_TRUE(event_fd.is_valid()) << "eventfd() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(event_fd.get()), "anon_inode:[eventfd]");
}

// Validate naming of normal (still file-system linked) descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, PathFdName) {
  constexpr char kTmpPath[] = "/tmp";
  fbl::unique_fd tmp_fd(SAFE_SYSCALL(open(kTmpPath, O_RDONLY)));
  ASSERT_TRUE(tmp_fd.is_valid()) << "open(tmp) failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(tmp_fd.get()), kTmpPath);
}

// Validate naming of O_TMPFILE descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, TmpFileFdName) {
  constexpr char kTmpPath[] = "/tmp";
  fbl::unique_fd tmpfile_fd(SAFE_SYSCALL(open(kTmpPath, O_RDWR | O_TMPFILE)));
  ASSERT_TRUE(tmpfile_fd.is_valid()) << "open(tmpfile) failed:" << strerror(errno);

  std::string result = read_fd_link(tmpfile_fd.get());
  EXPECT_TRUE(result.starts_with(kTmpPath)) << " target: " << result;
  EXPECT_TRUE(result.ends_with(" (deleted)")) << " target: " << result;
}

// Validate naming of O_TMPFILE descriptors, and the naming of the file that it is linked into.
TEST_F(ProcSelfFdTest, TmpFileLinkIntoAfterFdName) {
  // CAP_DAC_READ_SEARCH capability is required to use AT_EMPTY_PATH with linkat
  if (!test_helper::HasCapability(CAP_DAC_READ_SEARCH)) {
    GTEST_SKIP() << "Not running with CAP_DAC_READ_SEARCH capabilities, skipping.";
  }
  constexpr char kTmpPath[] = "/tmp";
  fbl::unique_fd tmpfile_fd(SAFE_SYSCALL(open(kTmpPath, O_RDWR | O_TMPFILE)));
  ASSERT_TRUE(tmpfile_fd.is_valid()) << "open(tmpfile) failed:" << strerror(errno);

  std::string filename("/tmp/procfs_test_file");
  SAFE_SYSCALL(linkat(tmpfile_fd.get(), "", AT_FDCWD, filename.c_str(), AT_EMPTY_PATH));
  fbl::unique_fd linked_file_fd(open(filename.c_str(), O_RDONLY));
  ASSERT_TRUE(linked_file_fd.is_valid()) << "Failed to open file:" << strerror(errno);

  std::string result_linked_file = read_fd_link(linked_file_fd.get());
  EXPECT_EQ(result_linked_file, filename);

  std::string result_tmp_fd = read_fd_link(tmpfile_fd.get());
  EXPECT_TRUE(result_tmp_fd.starts_with(kTmpPath)) << " target: " << result_tmp_fd;
  EXPECT_TRUE(result_tmp_fd.ends_with(" (deleted)")) << " target: " << result_tmp_fd;
  SAFE_SYSCALL(unlink(filename.c_str()));
}

// Validate naming of a file that is created, and opened, but then unlinked.
TEST_F(ProcSelfFdTest, OpenedAndUnlinkedFileFdName) {
  std::string filename("/tmp/procfs_test_file:XXXXXX");
  fbl::unique_fd fd(SAFE_SYSCALL(mkstemp(filename.data())));
  ASSERT_TRUE(fd.is_valid()) << "mkstemp() failed:" << strerror(errno);

  std::string result = read_fd_link(fd.get());
  EXPECT_EQ(result, filename);

  ASSERT_EQ(SAFE_SYSCALL(unlink(filename.data())), 0) << "unlink() failed:" << strerror(errno);

  result = read_fd_link(fd.get());
  EXPECT_EQ(result, filename + " (deleted)");
}

// Validate naming of a file that is created, and opened, but then unlinked, and is also
// unreachable.
TEST_F(ProcSelfFdTest, DeletedAndUnreachable) {
  if (!test_helper::HasCapability(CAP_SYS_CHROOT)) {
    GTEST_SKIP() << "Not running with chroot capability, skipping";
  }
  std::string filename("/tmp/procfs_test_file:XXXXXX");
  fbl::unique_fd fd(SAFE_SYSCALL(mkstemp(filename.data())));
  ASSERT_TRUE(fd.is_valid()) << "mkstemp() failed:" << strerror(errno);
  unlink(filename.c_str());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(chroot("/proc/self"));

    std::string path = fxl::StringPrintf("/fd/%d", fd.get());
    std::string links_to(PATH_MAX, 0);
    ssize_t result = SAFE_SYSCALL(readlink(path.c_str(), links_to.data(), links_to.capacity()));
    if (result < 0) {
      return;
    }
    links_to.resize(result);
    EXPECT_EQ(links_to, filename + " (deleted)");
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Validate naming of perf_event_open descriptors as reported via "/proc/self/fd".
TEST_F(ProcSelfFdTest, PerfEventFdName) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Require CAP_SYS_ADMIN to test perf_event_open(), Skipping.";
  }
  perf_event_attr attr{};
  attr.type = PERF_TYPE_SOFTWARE;
  attr.size = sizeof(attr);
  attr.config = PERF_COUNT_SW_CPU_CLOCK;
  attr.sample_type = PERF_SAMPLE_IP;
  attr.disabled = true;
  attr.exclude_kernel = true;
  attr.exclude_hv = true;
  attr.exclude_idle = true;

  fbl::unique_fd perf_event_fd(SAFE_SYSCALL(static_cast<int>(
      syscall(SYS_perf_event_open, &attr, /*pid=*/0, /*cpu=*/-1, /*group_fd=*/-1, /*flags=*/0))));
  ASSERT_TRUE(perf_event_fd.is_valid()) << "perf_event_open() failed:" << strerror(errno);

  EXPECT_EQ(read_fd_link(perf_event_fd.get()), "anon_inode:[perf_event]");
}

struct ProcSelfFdEntryParam {
  const char* name;
  // The task directory that holds `fd` and `fdinfo`.
  const char* task_dir;
};

// Tests for the fd/<N> and fdinfo/<N> entries of the calling task, reached through /proc/self
// (thread group) or /proc/thread-self (which resolves to /proc/<pid>/task/<tid>).
//
// Each test looks an entry up before it changes the descriptor, so that the later lookup finds an
// entry that already exists rather than a new one.
class ProcSelfFdEntryTest : public ProcTestBase,
                            public ::testing::WithParamInterface<ProcSelfFdEntryParam> {
 protected:
  static std::string fd_path(int fd) {
    return fxl::StringPrintf("%s/fd/%d", GetParam().task_dir, fd);
  }

  static std::string fdinfo_path(int fd) {
    return fxl::StringPrintf("%s/fdinfo/%d", GetParam().task_dir, fd);
  }

  static std::string read_fd_entry_link(int fd) {
    std::string links_to(PATH_MAX, 0);
    ssize_t result = readlink(fd_path(fd).c_str(), links_to.data(), links_to.size());
    if (result < 0) {
      return fxl::StringPrintf("readlink() failed: %s", strerror(errno));
    }
    links_to.resize(result);
    return links_to;
  }

  // Returns the `flags:` field of fdinfo/<N>, without masking.
  static std::optional<int> read_fdinfo_flags(int fd) {
    std::string contents;
    if (!files::ReadFileToString(fdinfo_path(fd), &contents)) {
      return std::nullopt;
    }
    std::istringstream stream(contents);
    std::string line;
    while (std::getline(stream, line)) {
      unsigned int flags = 0;
      if (sscanf(line.c_str(), "flags:\t%o", &flags) == 1) {
        return static_cast<int>(flags);
      }
    }
    return std::nullopt;
  }

  // Checks that fd/<N> and fdinfo/<N> describe a descriptor for `target` opened with `open_flags`.
  static void ExpectFdEntriesMatch(int fd, const std::string& target, int open_flags,
                                   mode_t expected_mode) {
    struct stat st{};
    ASSERT_THAT(fstatat(AT_FDCWD, fd_path(fd).c_str(), &st, AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds());
    EXPECT_EQ(st.st_mode, expected_mode);
    EXPECT_EQ(read_fd_entry_link(fd), target);

    std::optional<int> flags = read_fdinfo_flags(fd);
    ASSERT_TRUE(flags.has_value());
    EXPECT_EQ(*flags & O_ACCMODE, open_flags & O_ACCMODE);
    EXPECT_EQ(*flags & O_PATH, open_flags & O_PATH);
  }
};

// Validate that fd/<N> and fdinfo/<N> report the new mode, target and flags each time dup2()
// replaces the descriptor in slot N. Each step re-reads entries that the previous step read.
TEST_P(ProcSelfFdEntryTest, UpdatedAfterDup2) {
  test_helper::ScopedTempFD file_a;
  test_helper::ScopedTempFD file_b;
  ASSERT_TRUE(file_a);
  ASSERT_TRUE(file_b);

  fbl::unique_fd slot_fd(open(file_a.name().c_str(), O_RDONLY));
  ASSERT_TRUE(slot_fd.is_valid()) << strerror(errno);
  {
    SCOPED_TRACE("before dup2()");
    ExpectFdEntriesMatch(slot_fd.get(), file_a.name(), O_RDONLY, S_IFLNK | 0500);
  }

  const struct {
    std::string target;
    int open_flags;
    mode_t expected_mode;
  } steps[] = {
      {.target = file_b.name(), .open_flags = O_WRONLY, .expected_mode = S_IFLNK | 0300},
      {.target = file_b.name(), .open_flags = O_RDWR, .expected_mode = S_IFLNK | 0700},
      {.target = file_a.name(), .open_flags = O_PATH, .expected_mode = S_IFLNK | 0000},
  };
  for (const auto& [target, open_flags, expected_mode] : steps) {
    SCOPED_TRACE(fxl::StringPrintf("dup2() of open_flags=0%o", open_flags));
    fbl::unique_fd new_fd(open(target.c_str(), open_flags));
    ASSERT_TRUE(new_fd.is_valid()) << strerror(errno);
    ASSERT_THAT(dup2(new_fd.get(), slot_fd.get()), SyscallSucceeds());
    ExpectFdEntriesMatch(slot_fd.get(), target, open_flags, expected_mode);
  }
}

// Validate that fd/<N> and fdinfo/<N> are gone once N is closed.
TEST_P(ProcSelfFdEntryTest, RemovedAfterClose) {
  test_helper::ScopedTempFD file;
  ASSERT_TRUE(file);

  fbl::unique_fd fd(open(file.name().c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  const int raw_fd = fd.get();
  ASSERT_NO_FATAL_FAILURE(ExpectFdEntriesMatch(raw_fd, file.name(), O_RDONLY, S_IFLNK | 0500));

  ASSERT_THAT(close(fd.release()), SyscallSucceeds());

  struct stat st{};
  EXPECT_THAT(fstatat(AT_FDCWD, fd_path(raw_fd).c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallFailsWithErrno(ENOENT));
  char buf[PATH_MAX];
  EXPECT_THAT(readlink(fd_path(raw_fd).c_str(), buf, sizeof(buf)), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(fbl::unique_fd(open(fdinfo_path(raw_fd).c_str(), O_RDONLY)).get(),
              SyscallFailsWithErrno(ENOENT));
}

// Validate that fd/<N> and fdinfo/<N> describe the new descriptor after N is closed and reused.
// Unlike RemovedAfterClose, nothing looks N up between close() and the reopen.
TEST_P(ProcSelfFdEntryTest, UpdatedAfterSlotReuse) {
  test_helper::ScopedTempFD file_a;
  test_helper::ScopedTempFD file_b;
  ASSERT_TRUE(file_a);
  ASSERT_TRUE(file_b);

  fbl::unique_fd slot_fd(open(file_a.name().c_str(), O_RDONLY));
  ASSERT_TRUE(slot_fd.is_valid()) << strerror(errno);
  const int raw_slot_fd = slot_fd.get();
  {
    SCOPED_TRACE("before close()");
    ExpectFdEntriesMatch(raw_slot_fd, file_a.name(), O_RDONLY, S_IFLNK | 0500);
  }

  ASSERT_THAT(close(slot_fd.release()), SyscallSucceeds());

  // open() returns the lowest free descriptor, which is the slot we just closed.
  slot_fd.reset(open(file_b.name().c_str(), O_RDWR));
  ASSERT_TRUE(slot_fd.is_valid()) << strerror(errno);
  ASSERT_EQ(slot_fd.get(), raw_slot_fd);
  {
    SCOPED_TRACE("after reopen");
    ExpectFdEntriesMatch(raw_slot_fd, file_b.name(), O_RDWR, S_IFLNK | 0700);
  }
}

INSTANTIATE_TEST_SUITE_P(
    ProcSelfFdEntryTest, ProcSelfFdEntryTest,
    ::testing::Values(ProcSelfFdEntryParam{.name = "Self", .task_dir = "/proc/self"},
                      ProcSelfFdEntryParam{.name = "ThreadSelf", .task_dir = "/proc/thread-self"}),
    [](const auto& info) { return info.param.name; });

class ProcMmTest : public ProcTestBase, public ::testing::WithParamInterface<const char*> {};

TEST_P(ProcMmTest, ReadBeforeAfterExec) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }

  static constexpr char kPreExecEnv[] = "PROC_MM_TEST_PRE_EXEC_ENV=1";
  static constexpr char kPostExecEnv[] = "PROC_MM_TEST_POST_EXEC_ENV=1";

  test_helper::ForkHelper fork_helper;
  ProcfsExecChild child;
  // Exec into the helper in `--reexec` mode with a non-empty pre-exec environment so
  // `/proc/<pid>/environ` is populated even when the test runner starts with an empty envp.
  ASSERT_TRUE(SpawnProcfsExecChild(fork_helper, proc_path(), {"--reexec", kPostExecEnv},
                                   {kPreExecEnv}, &child));
  const pid_t child_pid = child.pid;

  const std::string_view file_name = GetParam();
  const size_t page_size = static_cast<size_t>(SAFE_SYSCALL(sysconf(_SC_PAGESIZE)));
  const bool is_offset_indexed = (file_name == "pagemap" || file_name == "mem");
  std::string path = fxl::StringPrintf("%s/%d/%s", proc_path().c_str(), child_pid, GetParam());
  std::string tid_path =
      fxl::StringPrintf("%s/%d/task/%d/%s", proc_path().c_str(), child_pid, child_pid, GetParam());

  auto find_readable_vaddr = [&] {
    std::optional<uintptr_t> result;
    std::string maps;
    if (files::ReadFileToString(fxl::StringPrintf("%s/%d/maps", proc_path().c_str(), child_pid),
                                &maps)) {
      if (std::optional<test_helper::MemoryMapping> mapping = test_helper::find_memory_mapping(
              [](const test_helper::MemoryMapping& m) {
                return m.perms.starts_with('r') && m.pathname.starts_with('/');
              },
              maps)) {
        result = mapping->start;
      }
    }
    return result;
  };

  auto read_offset_indexed = [&](int target_fd, uintptr_t vaddr,
                                 std::string* out) -> testing::AssertionResult {
    const off_t offset = file_name == "pagemap"
                             ? static_cast<off_t>((vaddr / page_size) * sizeof(uint64_t))
                             : static_cast<off_t>(vaddr);
    const size_t read_len = file_name == "pagemap" ? sizeof(uint64_t) : 4u;
    std::string buf(read_len, '\0');
    ssize_t n = HANDLE_EINTR(pread(target_fd, buf.data(), buf.size(), offset));
    if (n < 0) {
      return testing::AssertionFailure() << "pread failed: " << strerror(errno);
    }
    buf.resize(static_cast<size_t>(n));
    *out = std::move(buf);
    return testing::AssertionSuccess();
  };

  uintptr_t pre_vaddr = 0;
  std::string initial_contents;
  if (is_offset_indexed) {
    std::optional<uintptr_t> vaddr = find_readable_vaddr();
    ASSERT_TRUE(vaddr.has_value());
    pre_vaddr = *vaddr;
  } else {
    ASSERT_TRUE(files::ReadFileToString(path, &initial_contents));
    ASSERT_THAT(initial_contents.size(), testing::Gt(0u));
    if (file_name == "environ") {
      ASSERT_NE(initial_contents.find(kPreExecEnv), std::string::npos);
      ASSERT_EQ(initial_contents.find(kPostExecEnv), std::string::npos);
    }
  }

  // Open handles before exec:
  // - `fd`: unread until after exec.
  // - `reread_fd`: read before exec, then rewound/re-read after exec.
  // - `tid_fd`: `/proc/<pid>/task/<tid>/<file>` kept open across exec.
  fbl::unique_fd fd(SAFE_SYSCALL(open(path.c_str(), O_RDONLY)));
  ASSERT_TRUE(fd.is_valid());

  fbl::unique_fd reread_fd(SAFE_SYSCALL(open(path.c_str(), O_RDONLY)));
  ASSERT_TRUE(reread_fd.is_valid());
  std::string pre_reread_contents;
  if (is_offset_indexed) {
    ASSERT_TRUE(read_offset_indexed(reread_fd.get(), pre_vaddr, &pre_reread_contents));
  } else {
    ASSERT_TRUE(files::ReadFileDescriptorToString(reread_fd.get(), &pre_reread_contents));
  }
  ASSERT_THAT(pre_reread_contents.size(), testing::Gt(0u));

  fbl::unique_fd tid_fd(SAFE_SYSCALL(open(tid_path.c_str(), O_RDONLY)));
  ASSERT_TRUE(tid_fd.is_valid());

  // Trigger the second execve (into post-exec env) and wait for the new image to start.
  char trigger = 'g';
  ASSERT_THAT(HANDLE_EINTR(write(child.stdin_pipe.WriteSide().get(), &trigger, 1)),
              SyscallSucceedsWithValue(1));
  ASSERT_TRUE(WaitForChildPoke(child.stdout_pipe.ReadSide().get()));

  uintptr_t post_vaddr = 0;
  if (is_offset_indexed) {
    std::optional<uintptr_t> vaddr = find_readable_vaddr();
    ASSERT_TRUE(vaddr.has_value());
    post_vaddr = *vaddr;
  }

  // Verify that a freshly opened FD sees the new post-exec image's data.
  fbl::unique_fd post_fd(SAFE_SYSCALL(open(path.c_str(), O_RDONLY)));
  ASSERT_TRUE(post_fd.is_valid());
  std::string post_exec_contents;
  if (is_offset_indexed) {
    ASSERT_TRUE(read_offset_indexed(post_fd.get(), post_vaddr, &post_exec_contents));
  } else {
    ASSERT_TRUE(files::ReadFileDescriptorToString(post_fd.get(), &post_exec_contents));
  }
  ASSERT_THAT(post_exec_contents.size(), testing::Gt(0u));
  post_fd.reset();
  if (file_name == "environ") {
    EXPECT_NE(post_exec_contents.find(kPostExecEnv), std::string::npos);
    EXPECT_EQ(post_exec_contents.find(kPreExecEnv), std::string::npos);
  } else if (file_name == "auxv") {
    EXPECT_NE(post_exec_contents, initial_contents);
  }

  auto check_pre_exec_fd = [&](int pre_fd) -> testing::AssertionResult {
    if (file_name == "smaps_rollup") {
      char buf[16];
      ssize_t n = HANDLE_EINTR(read(pre_fd, buf, sizeof(buf)));
      if (n != -1 || errno != ESRCH) {
        return testing::AssertionFailure()
               << "expected ESRCH reading pre-exec smaps_rollup after execve, got n=" << n
               << " errno=" << errno << " (" << strerror(errno) << ")";
      }
      return testing::AssertionSuccess();
    }
    if (is_offset_indexed) {
      for (uintptr_t vaddr : {pre_vaddr, post_vaddr}) {
        std::string contents;
        testing::AssertionResult res = read_offset_indexed(pre_fd, vaddr, &contents);
        if (!res) {
          return res;
        }
        if (!contents.empty()) {
          return testing::AssertionFailure()
                 << "expected EOF reading pre-exec " << file_name << " at vaddr=0x" << std::hex
                 << vaddr << " after execve, got " << std::dec << contents.size() << " bytes";
        }
      }
      return testing::AssertionSuccess();
    }
    std::string contents;
    if (!files::ReadFileDescriptorToString(pre_fd, &contents)) {
      return testing::AssertionFailure()
             << "ReadFileDescriptorToString failed: " << strerror(errno);
    }
    if (contents == post_exec_contents) {
      return testing::AssertionFailure()
             << "pre-exec " << file_name << " matched post-exec contents (" << contents.size()
             << " bytes)";
    }
    if (file_name == "auxv" && !test_helper::IsStarnix()) {
      // On Linux, `auxv_read()` copies from `mm->saved_auxv` on the `mm_struct` pinned at open
      // time without checking `mmget_not_zero()`, so it returns the pre-exec auxv rather than EOF.
      // Starnix intentionally omits `mm->saved_auxv` caching and reads user memory from the pinned
      // `MemoryManager`, which is torn down on `execve()` (matching `environ`, `maps`, and
      // `smaps`).
      if (contents != initial_contents) {
        return testing::AssertionFailure()
               << "expected pre-exec auxv on Linux, got size=" << contents.size()
               << ", expected size=" << initial_contents.size();
      }
    } else if (!contents.empty()) {
      return testing::AssertionFailure()
             << "expected EOF after execve, got " << contents.size() << " bytes";
    }
    return testing::AssertionSuccess();
  };

  EXPECT_TRUE(check_pre_exec_fd(fd.get()));
  if (!is_offset_indexed) {
    ASSERT_THAT(lseek(reread_fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
  }
  EXPECT_TRUE(check_pre_exec_fd(reread_fd.get()));
  EXPECT_TRUE(check_pre_exec_fd(tid_fd.get()));

  fd.reset();
  reread_fd.reset();
  tid_fd.reset();

  // Close the write side of child's stdin to let the child exit.
  child.stdin_pipe.WriteSide().reset();

  ASSERT_TRUE(fork_helper.WaitForChildren());
}

INSTANTIATE_TEST_SUITE_P(ProcMmTest, ProcMmTest,
                         ::testing::Values("maps", "smaps", "smaps_rollup", "pagemap", "mem",
                                           "environ", "auxv"),
                         [](const auto& info) { return info.param; });

class ProcMmWorkerExitTest : public ProcTestBase,
                             public ::testing::WithParamInterface<const char*> {};

TEST_P(ProcMmWorkerExitTest, ReadWorkerFdAfterWorkerExit) {
  static constexpr char kWorkerEnv[] = "PROC_MM_WORKER_EXIT_ENV=1";

  test_helper::ForkHelper fork_helper;
  ProcfsExecChild child;
  ASSERT_TRUE(SpawnProcfsExecChild(fork_helper, proc_path(), {"--worker"}, {kWorkerEnv}, &child));
  const pid_t child_pid = child.pid;

  pid_t worker_tid = 0;
  ASSERT_TRUE(ReadExactFromFd(child.stdout_pipe.ReadSide().get(), &worker_tid, sizeof(worker_tid)));
  ASSERT_GT(worker_tid, 0);
  ASSERT_NE(worker_tid, child_pid);

  const std::string_view file_name = GetParam();
  std::string pid_path = fxl::StringPrintf("%s/%d/%s", proc_path().c_str(), child_pid, GetParam());
  std::string worker_tid_dir =
      fxl::StringPrintf("%s/%d/task/%d", proc_path().c_str(), child_pid, worker_tid);
  std::string worker_file_path = fxl::StringPrintf("%s/%s", worker_tid_dir.c_str(), GetParam());

  std::string expected_contents;
  ASSERT_TRUE(files::ReadFileToString(pid_path, &expected_contents));
  ASSERT_FALSE(expected_contents.empty());
  if (file_name == "environ") {
    EXPECT_NE(expected_contents.find(kWorkerEnv), std::string::npos);
  }

  fbl::unique_fd reread_worker_fd(SAFE_SYSCALL(open(worker_file_path.c_str(), O_RDONLY)));
  ASSERT_TRUE(reread_worker_fd.is_valid());
  std::string before_exit_contents;
  ASSERT_TRUE(files::ReadFileDescriptorToString(reread_worker_fd.get(), &before_exit_contents));
  EXPECT_EQ(before_exit_contents, expected_contents);

  fbl::unique_fd unread_worker_fd(SAFE_SYSCALL(open(worker_file_path.c_str(), O_RDONLY)));
  ASSERT_TRUE(unread_worker_fd.is_valid());

  // Tell the worker thread to exit and wait until both pthread_join() completes and the worker
  // entry disappears from `/proc/<pid>/task/<worker_tid>`.
  char trigger = 'x';
  ASSERT_THAT(HANDLE_EINTR(write(child.stdin_pipe.WriteSide().get(), &trigger, 1)),
              SyscallSucceedsWithValue(1));

  char done = 0;
  ASSERT_TRUE(ReadExactFromFd(child.stdout_pipe.ReadSide().get(), &done, sizeof(done)));
  ASSERT_EQ(done, 'd');

  for (int attempt = 0; attempt < 30000 && access(worker_tid_dir.c_str(), F_OK) == 0; ++attempt) {
    usleep(1000);
  }
  EXPECT_THAT(access(worker_tid_dir.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(open(worker_file_path.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  // Verify the thread group is still alive and already-open worker descriptors keep reading the
  // process `environ` / `auxv`.
  std::string pid_dir = fxl::StringPrintf("%s/%d", proc_path().c_str(), child_pid);
  ASSERT_THAT(access(pid_dir.c_str(), F_OK), SyscallSucceeds());

  ASSERT_THAT(lseek(reread_worker_fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
  std::string after_exit_contents;
  ASSERT_TRUE(files::ReadFileDescriptorToString(reread_worker_fd.get(), &after_exit_contents));
  EXPECT_EQ(after_exit_contents, expected_contents);

  std::string unread_after_exit_contents;
  ASSERT_TRUE(
      files::ReadFileDescriptorToString(unread_worker_fd.get(), &unread_after_exit_contents));
  EXPECT_EQ(unread_after_exit_contents, expected_contents);

  reread_worker_fd.reset();
  unread_worker_fd.reset();
  child.stdin_pipe.WriteSide().reset();
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

INSTANTIATE_TEST_SUITE_P(ProcMmWorkerExitTest, ProcMmWorkerExitTest,
                         ::testing::Values("environ", "auxv"),
                         [](const auto& info) { return info.param; });

struct ProcfsAccessParam {
  const char* path;
  bool requires_ptrace;
};

class ProcfsAccessTest : public ProcTestBase,
                         public ::testing::WithParamInterface<ProcfsAccessParam> {};

// Verify that an unprivileged process cannot read sensitive files of another process.
// This reproduces the bug where Starnix allows access without proper checks.
TEST_P(ProcfsAccessTest, AccessDeniedToNonOwner) {
  if (getuid() != 0) {
    GTEST_SKIP() << "Not running as root, skipping.";
  }

  pid_t parent_pid = getpid();
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Switch to a different UID so we are not the owner of the parent process.
    SAFE_SYSCALL(setgid(65534));
    SAFE_SYSCALL(setuid(65534));

    ASSERT_NE(getuid(), 0u);

    std::string path = fxl::StringPrintf("/proc/%d/%s", parent_pid, GetParam().path);

    // Access to the file should be denied, either via permissions, or lack of CAP_SYS_PTRACE.
    EXPECT_THAT(open(path.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(ProcfsAccessTest, AccessDeniedToNonOwnerWithoutCapPtrace) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  if (getuid() != 0) {
    GTEST_SKIP() << "Not running as root, skipping.";
  }

  pid_t parent_pid = getpid();
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Keep capabilities after setuid to verify access with CAP_SYS_PTRACE.
    SAFE_SYSCALL(prctl(PR_SET_KEEPCAPS, 1));

    SAFE_SYSCALL(setgid(65534));
    SAFE_SYSCALL(setuid(65534));

    // On standard Linux, CAP_SYS_PTRACE alone might not be enough to bypass
    // file permission checks (DAC) for /proc/<pid>/environ if it's 0400 owned by root.
    // We add DAC overrides to ensure we are testing the ptrace check, not DAC.
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    test_helper::SetCapabilityEffective(CAP_DAC_READ_SEARCH);

    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE));
    ASSERT_NE(getuid(), 0u);

    // Without CAP_SYS_PTRACE access should be denied if it requires ptrace.
    std::string path = fxl::StringPrintf("/proc/%d/%s", parent_pid, GetParam().path);
    fbl::unique_fd fd(open(path.c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallSucceedsOrFailsWithErrno(!GetParam().requires_ptrace, EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(ProcfsAccessTest, AccessGrantedWithCapPtrace) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  if (getuid() != 0) {
    GTEST_SKIP() << "Not running as root, skipping.";
  }

  pid_t parent_pid = getpid();
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Keep capabilities after setuid to verify access with CAP_SYS_PTRACE.
    SAFE_SYSCALL(prctl(PR_SET_KEEPCAPS, 1));

    SAFE_SYSCALL(setgid(65534));
    SAFE_SYSCALL(setuid(65534));

    // Explicitly set CAP_SYS_PTRACE effective again (if permitted).
    test_helper::SetCapabilityEffective(CAP_SYS_PTRACE);

    // On standard Linux, CAP_SYS_PTRACE alone might not be enough to bypass
    // file permission checks (DAC) for /proc/<pid>/environ if it's 0400 owned by root.
    // We add DAC overrides to ensure we are testing the ptrace check, not DAC.
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    test_helper::SetCapabilityEffective(CAP_DAC_READ_SEARCH);

    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE));
    ASSERT_NE(getuid(), 0u);

    // With CAP_SYS_PTRACE, CAP_DAC_OVERRIDE and CAP_DAC_READ_SEARCH, access should be granted.
    std::string path = fxl::StringPrintf("/proc/%d/%s", parent_pid, GetParam().path);
    EXPECT_THAT(open(path.c_str(), O_RDONLY), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(ProcfsAccessTest, AccessGrantedToSelf) {
  std::string path = fxl::StringPrintf("/proc/self/%s", GetParam().path);
  EXPECT_THAT(open(path.c_str(), O_RDONLY), SyscallSucceeds());
}

INSTANTIATE_TEST_SUITE_P(
    ProcfsAccessTest, ProcfsAccessTest,
    ::testing::Values(ProcfsAccessParam{"auxv", true}, ProcfsAccessParam{"environ", true},
                      ProcfsAccessParam{"maps", true}, ProcfsAccessParam{"mem", true},
                      ProcfsAccessParam{"pagemap", true}, ProcfsAccessParam{"smaps", true},
                      ProcfsAccessParam{"smaps_rollup", true}, ProcfsAccessParam{"fdinfo", true},
                      ProcfsAccessParam{"fd", false}),
    [](const auto& info) { return info.param.path; });

TEST(ProcFilesystemsTest, Format) {
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/filesystems", &contents));
  std::istringstream stream(contents);
  std::string line;
  bool saw_tmpfs = false;
  bool saw_proc = false;
  bool saw_sysfs = false;
  bool saw_ext4 = false;
  while (std::getline(stream, line)) {
    if (line.empty()) {
      continue;
    }
    if (line == "nodev\ttmpfs") {
      saw_tmpfs = true;
    } else if (line == "nodev\tproc") {
      saw_proc = true;
    } else if (line == "nodev\tsysfs") {
      saw_sysfs = true;
    } else if (line == "\text4") {
      saw_ext4 = true;
    }
    EXPECT_TRUE(line.starts_with("nodev\t") || line.starts_with("\t"))
        << "Unexpected line format: " << line;
  }
  EXPECT_TRUE(saw_tmpfs);
  EXPECT_TRUE(saw_proc);
  EXPECT_TRUE(saw_sysfs);
  EXPECT_TRUE(saw_ext4);
}

TEST_F(ProcfsTest, ZombieProcessStatusAccessible) {
  test_helper::Rendezvous ready = test_helper::MakeRendezvous();
  test_helper::Rendezvous exit_now = test_helper::MakeRendezvous();
  pid_t child_pid = fork();
  ASSERT_GE(child_pid, 0);
  if (child_pid == 0) {
    ready.poker.poke();
    exit_now.holder.hold();
    _exit(0);
  }
  auto cleanup_child = fit::defer([child_pid] {
    kill(child_pid, SIGKILL);
    waitpid(child_pid, nullptr, 0);
  });
  ready.holder.hold();

  std::string child_proc_dir = fxl::StringPrintf("/proc/%d", child_pid);
  std::string status_path = fxl::StringPrintf("/proc/%d/status", child_pid);

  // Wait for the child to exit and become an unreaped zombie before looking up
  // /proc/<pid>/status so that uncached zombie lookup in /proc is exercised.
  exit_now.poker.poke();
  siginfo_t info{};
  ASSERT_THAT(waitid(P_PID, child_pid, &info, WEXITED | WNOWAIT), SyscallSucceeds());

  std::string status_contents;
  ASSERT_TRUE(files::ReadFileToString(status_path, &status_contents)) << strerror(errno);
  EXPECT_THAT(status_contents, ContainsRegex("Name:\t"));
  EXPECT_THAT(status_contents, ContainsRegex(fxl::StringPrintf("Pid:\t%d", child_pid)));
  EXPECT_THAT(status_contents, ContainsRegex("State:\tZ"));

  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceeds());
  cleanup_child.cancel();

  struct stat st{};
  EXPECT_THAT(stat(child_proc_dir.c_str(), &st), SyscallFailsWithErrno(ENOENT));
}

// Forks a child that exits immediately and waits until it is an unreaped zombie. The caller must
// reap `*child_pid` if this succeeds without fatal failure.
void ForkZombie(pid_t* child_pid) {
  *child_pid = fork();
  ASSERT_GE(*child_pid, 0);
  if (*child_pid == 0) {
    _exit(0);
  }
  auto cleanup_child = fit::defer([pid = *child_pid] {
    kill(pid, SIGKILL);
    waitpid(pid, nullptr, 0);
  });
  siginfo_t info{};
  ASSERT_THAT(waitid(P_PID, *child_pid, &info, WEXITED | WNOWAIT), SyscallSucceeds());
  cleanup_child.cancel();
}

// Forks a child process that blocks until `ExitToZombie()` signals it to exit, and reaps the child
// on destruction if `Reap()` has not already been called.
class BlockedChild {
 public:
  BlockedChild() = default;
  BlockedChild(const BlockedChild&) = delete;
  BlockedChild& operator=(const BlockedChild&) = delete;

  ~BlockedChild() {
    if (pid_ > 0) {
      kill(pid_, SIGKILL);
      HANDLE_EINTR(waitpid(pid_, nullptr, 0));
    }
  }

  void Start() {
    ASSERT_EQ(pid_, -1);
    test_helper::Rendezvous exit_now = test_helper::MakeRendezvous();
    pid_t pid = fork();
    ASSERT_GE(pid, 0);
    if (pid == 0) {
      exit_now.poker = {};
      exit_now.holder.hold();
      _exit(0);
    }
    pid_ = pid;
    exit_poker_ = std::move(exit_now.poker);
  }

  void ExitToZombie() {
    ASSERT_GT(pid_, 0);
    ASSERT_TRUE(exit_poker_.is_valid());
    exit_poker_.poke();
    siginfo_t info{};
    ASSERT_THAT(HANDLE_EINTR(waitid(P_PID, pid_, &info, WEXITED | WNOWAIT)), SyscallSucceeds());
  }

  void Reap() {
    ASSERT_GT(pid_, 0);
    pid_t pid = pid_;
    pid_ = -1;
    ASSERT_THAT(HANDLE_EINTR(waitpid(pid, nullptr, 0)), SyscallSucceeds());
  }

  pid_t pid() const { return pid_; }

 private:
  pid_t pid_ = -1;
  test_helper::Poker exit_poker_;
};

std::string ReadLink(const std::string& path) {
  char buf[256];
  ssize_t len = readlink(path.c_str(), buf, sizeof(buf));
  return len < 0 ? std::string() : std::string(buf, len);
}

TEST_F(ProcfsTest, NsLinkLstatZombieSucceeds) {
  pid_t child_pid;
  ASSERT_NO_FATAL_FAILURE(ForkZombie(&child_pid));
  auto reap_child = fit::defer([child_pid] { waitpid(child_pid, nullptr, 0); });

  std::string path = fxl::StringPrintf("/proc/%d/ns/mnt", child_pid);
  struct stat st{};
  ASSERT_THAT(fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
  EXPECT_TRUE(S_ISLNK(st.st_mode));
}

TEST_F(ProcfsTest, NsLinkReadlinkZombieFails) {
  pid_t child_pid;
  ASSERT_NO_FATAL_FAILURE(ForkZombie(&child_pid));
  auto reap_child = fit::defer([child_pid] { waitpid(child_pid, nullptr, 0); });

  std::string path = fxl::StringPrintf("/proc/%d/ns/mnt", child_pid);
  char buf[256];
  EXPECT_THAT(readlink(path.c_str(), buf, sizeof(buf)), SyscallFailsWithErrno(ENOENT));
}

TEST_F(ProcfsTest, FdInfoLookupZombieFailsWithEnoent) {
  test_helper::ScopedPipe target_pipe;
  ASSERT_TRUE(target_pipe.ReadSide().is_valid());
  const int target_fd = target_pipe.ReadSide().get();
  const std::string target_fd_name = std::to_string(target_fd);

  BlockedChild child;
  ASSERT_NO_FATAL_FAILURE(child.Start());

  std::string fdinfo_dir_path = fxl::StringPrintf("/proc/%d/fdinfo", child.pid());
  std::string fdinfo_path = fxl::StringPrintf("%s/%d", fdinfo_dir_path.c_str(), target_fd);
  fbl::unique_fd fdinfo_dir(open(fdinfo_dir_path.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
  ASSERT_THAT(fdinfo_dir.get(), SyscallSucceeds());

  struct stat st{};
  ASSERT_THAT(stat(fdinfo_path.c_str(), &st), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(child.ExitToZombie());

  EXPECT_THAT(fbl::unique_fd(open(fdinfo_path.c_str(), O_RDONLY)).get(),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(fbl::unique_fd(openat(fdinfo_dir.get(), target_fd_name.c_str(), O_RDONLY)).get(),
              SyscallFailsWithErrno(ENOENT));
}

TEST_F(ProcfsTest, FdLookupZombieFailsWithEnoent) {
  if (geteuid() != 0 && !test_helper::HasCapability(CAP_DAC_OVERRIDE)) {
    GTEST_SKIP() << "Linux resets /proc/<pid>/fd (mode 0500) to root:root once mm is released on "
                    "exit, requiring root or CAP_DAC_OVERRIDE to traverse.";
  }

  test_helper::ScopedPipe target_pipe;
  ASSERT_TRUE(target_pipe.ReadSide().is_valid());
  const int target_fd = target_pipe.ReadSide().get();
  const std::string target_fd_name = std::to_string(target_fd);

  BlockedChild child;
  ASSERT_NO_FATAL_FAILURE(child.Start());

  std::string fd_dir_path = fxl::StringPrintf("/proc/%d/fd", child.pid());
  std::string fd_path = fxl::StringPrintf("%s/%d", fd_dir_path.c_str(), target_fd);
  fbl::unique_fd fd_dir(open(fd_dir_path.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
  ASSERT_THAT(fd_dir.get(), SyscallSucceeds());

  struct stat st{};
  ASSERT_THAT(fstatat(AT_FDCWD, fd_path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(child.ExitToZombie());

  EXPECT_THAT(fstatat(AT_FDCWD, fd_path.c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(fstatat(fd_dir.get(), target_fd_name.c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallFailsWithErrno(ENOENT));
  char buf[256];
  EXPECT_THAT(readlink(fd_path.c_str(), buf, sizeof(buf)), SyscallFailsWithErrno(ENOENT));
}

TEST_F(ProcfsTest, HeldFdSymlinkReadlinkZombieAndReaped) {
  test_helper::ScopedPipe target_pipe;
  ASSERT_TRUE(target_pipe.ReadSide().is_valid());
  const int target_fd = target_pipe.ReadSide().get();

  BlockedChild child;
  ASSERT_NO_FATAL_FAILURE(child.Start());

  std::string fd_path = fxl::StringPrintf("/proc/%d/fd/%d", child.pid(), target_fd);
  fbl::unique_fd held_link(open(fd_path.c_str(), O_PATH | O_NOFOLLOW | O_CLOEXEC));
  ASSERT_THAT(held_link.get(), SyscallSucceeds());
  char buf[256];
  ASSERT_THAT(readlinkat(held_link.get(), "", buf, sizeof(buf)), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(child.ExitToZombie());
  EXPECT_THAT(readlinkat(held_link.get(), "", buf, sizeof(buf)), SyscallFailsWithErrno(ENOENT));

  ASSERT_NO_FATAL_FAILURE(child.Reap());
  EXPECT_THAT(readlinkat(held_link.get(), "", buf, sizeof(buf)), SyscallFailsWithErrno(EACCES));
}

TEST_F(ProcfsTest, HeldTaskSymlinksReadlinkZombieAndReaped) {
  BlockedChild child;
  ASSERT_NO_FATAL_FAILURE(child.Start());

  constexpr std::array<const char*, 3> kLinks = {"cwd", "exe", "root"};
  std::array<fbl::unique_fd, 3> held_links;
  char buf[PATH_MAX];
  for (size_t i = 0; i < kLinks.size(); ++i) {
    std::string path = fxl::StringPrintf("%s/%d/%s", proc_path().c_str(), child.pid(), kLinks[i]);
    held_links[i].reset(open(path.c_str(), O_PATH | O_NOFOLLOW | O_CLOEXEC));
    ASSERT_THAT(held_links[i].get(), SyscallSucceeds()) << path;
    ASSERT_THAT(readlinkat(held_links[i].get(), "", buf, sizeof(buf)), SyscallSucceeds()) << path;
  }

  ASSERT_NO_FATAL_FAILURE(child.ExitToZombie());
  for (size_t i = 0; i < kLinks.size(); ++i) {
    EXPECT_THAT(readlinkat(held_links[i].get(), "", buf, sizeof(buf)),
                SyscallFailsWithErrno(ENOENT))
        << kLinks[i];
  }

  ASSERT_NO_FATAL_FAILURE(child.Reap());
  for (size_t i = 0; i < kLinks.size(); ++i) {
    // Linux 6.6.145 LTS+ and 6.12+ (via call_proc_get_link()) and Starnix return ENOENT once the
    // task is reaped, whereas older Linux 6.6 kernels return EACCES via proc_fd_access_allowed().
    EXPECT_THAT(readlinkat(held_links[i].get(), "", buf, sizeof(buf)),
                SyscallFailsWithErrno(AnyOf(EACCES, ENOENT)))
        << kLinks[i];
  }
}

TEST_F(ProcfsTest, NsPidForChildrenLinksToPidNamespace) {
  std::string target = ReadLink("/proc/self/ns/pid_for_children");
  EXPECT_THAT(target, ContainsRegex("^pid:\\[[0-9]+\\]$"));
  EXPECT_EQ(target, ReadLink("/proc/self/ns/pid"));
}

TEST_F(ProcfsTest, NsTimeForChildrenLinksToTimeNamespace) {
  if (access("/proc/self/ns/time", F_OK) != 0) {
    GTEST_SKIP() << "Time namespaces are not supported, skipping.";
  }
  std::string target = ReadLink("/proc/self/ns/time_for_children");
  EXPECT_THAT(target, ContainsRegex("^time:\\[[0-9]+\\]$"));
  EXPECT_EQ(target, ReadLink("/proc/self/ns/time"));
}

// Linux requires ptrace read access to read or follow another process's /proc/<pid>/ns links, but
// not to look up the links themselves.
class ProcNsOtherUserTest : public ProcTestBase {
 protected:
  void SetUp() override {
    ProcTestBase::SetUp();
    if (getuid() != 0) {
      GTEST_SKIP() << "Not running as root, skipping.";
    }
  }

  // Runs `fn` with the path of this process's ns/mnt link, in a child process that runs as a
  // different, unprivileged user.
  void RunAsOtherUser(fit::function<void(const std::string&)> fn) {
    std::string path = fxl::StringPrintf("/proc/%d/ns/mnt", getpid());
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      SAFE_SYSCALL(setgid(65534));
      SAFE_SYSCALL(setuid(65534));
      fn(path);
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
};

TEST_F(ProcNsOtherUserTest, LstatSucceeds) {
  RunAsOtherUser([](const std::string& path) {
    struct stat st{};
    EXPECT_THAT(fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
  });
}

TEST_F(ProcNsOtherUserTest, ReadlinkFails) {
  RunAsOtherUser([](const std::string& path) {
    char buf[256];
    EXPECT_THAT(readlink(path.c_str(), buf, sizeof(buf)), SyscallFailsWithErrno(EACCES));
  });
}

TEST_F(ProcNsOtherUserTest, OpenFails) {
  RunAsOtherUser([](const std::string& path) {
    EXPECT_THAT(open(path.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  });
}

struct ProcTaskSymlinkScopeParam {
  const char* name;
  // When true, test `/proc/<pid>/task/<tid>/{cwd,exe,root}` on a live non-leader worker thread;
  // otherwise test `/proc/<pid>/{cwd,exe,root}`.
  bool use_task_tid;
};

// Linux requires PTRACE_MODE_READ_FSCREDS to read or traverse `/proc/<pid>/{cwd,exe,root}` and
// `/proc/<pid>/task/<tid>/{cwd,exe,root}`, while allowing unprivileged `lstat` and
// `open(..., O_PATH | O_NOFOLLOW)`.
class ProcTaskSymlinkAccessTest : public ProcTestBase,
                                  public ::testing::WithParamInterface<ProcTaskSymlinkScopeParam> {
 protected:
  static constexpr uid_t kSameUserId = 1000;
  static constexpr gid_t kSameGroupId = 1000;
  static constexpr uid_t kOtherUserId = 65534;
  static constexpr gid_t kOtherGroupId = 65534;
  static constexpr std::array<const char*, 3> kLinks = {"cwd", "exe", "root"};

  struct TargetConfig {
    std::optional<uid_t> uid;
    std::optional<gid_t> gid;
    bool drop_caps = false;
    int dumpable = 1;
  };

  // Forks a child with a live worker thread in a known world-readable working directory containing
  // `probe`, and reaps the child cleanly on destruction.
  class TargetProcess {
   public:
    TargetProcess() = default;
    TargetProcess(const TargetProcess&) = delete;
    TargetProcess& operator=(const TargetProcess&) = delete;

    ~TargetProcess() {
      if (pid_ > 0) {
        kill(pid_, SIGKILL);
        HANDLE_EINTR(waitpid(pid_, nullptr, 0));
      }
    }

    void Start(const TargetConfig& config) {
      ASSERT_EQ(pid_, -1);
      ASSERT_EQ(config.uid.has_value(), config.gid.has_value());
      ASSERT_FALSE(cwd_dir_.path().empty());
      ASSERT_THAT(chmod(cwd_dir_.path().c_str(), 0755), SyscallSucceeds());

      std::string probe_path = cwd_dir_.path() + "/probe";
      fbl::unique_fd probe_fd(open(probe_path.c_str(), O_CREAT | O_RDWR | O_CLOEXEC, 0644));
      ASSERT_THAT(probe_fd.get(), SyscallSucceeds());
      ASSERT_THAT(fchmod(probe_fd.get(), 0644), SyscallSucceeds());
      ASSERT_EQ(write(probe_fd.get(), "ok", 2), 2);
      probe_fd.reset();

      char resolved_cwd[PATH_MAX];
      ASSERT_NE(realpath(cwd_dir_.path().c_str(), resolved_cwd), nullptr) << strerror(errno);
      canonical_cwd_ = resolved_cwd;

      test_helper::ScopedPipe tid_pipe(O_CLOEXEC);
      ASSERT_TRUE(tid_pipe.ReadSide().is_valid());
      ASSERT_TRUE(tid_pipe.WriteSide().is_valid());
      test_helper::Rendezvous exit_now = test_helper::MakeRendezvous();

      fflush(nullptr);
      pid_t pid = fork();
      ASSERT_GE(pid, 0) << strerror(errno);
      if (pid == 0) {
        tid_pipe.ReadSide().reset();
        exit_now.poker = {};
        if (chdir(canonical_cwd_.c_str()) != 0) {
          _exit(1);
        }
        if (config.uid.has_value() && config.gid.has_value() &&
            !test_helper::SwitchToUnprivilegedUser(*config.uid, *config.gid)) {
          _exit(2);
        }
        if (config.drop_caps) {
          test_helper::DropAllCapabilities();
        }
        if (prctl(PR_SET_DUMPABLE, config.dumpable) != 0) {
          _exit(3);
        }

        int write_fd = tid_pipe.WriteSide().release();
        std::thread worker([write_fd, holder = std::move(exit_now.holder)] mutable {
          pid_t tid = static_cast<pid_t>(syscall(SYS_gettid));
          ssize_t n = HANDLE_EINTR(write(write_fd, &tid, sizeof(tid)));
          close(write_fd);
          if (std::cmp_equal(n, sizeof(tid))) {
            holder.hold();
          }
        });
        worker.join();
        _exit(0);
      }

      tid_pipe.WriteSide().reset();
      exit_now.holder = {};
      pid_ = pid;
      exit_poker_ = std::move(exit_now.poker);

      ASSERT_EQ(HANDLE_EINTR(read(tid_pipe.ReadSide().get(), &worker_tid_, sizeof(worker_tid_))),
                static_cast<ssize_t>(sizeof(worker_tid_)));
      ASSERT_GT(worker_tid_, 0);
      ASSERT_NE(worker_tid_, pid_);
    }

    std::string BaseDir(const std::string& proc_path, bool use_task_tid) const {
      return use_task_tid ? fxl::StringPrintf("%s/%d/task/%d", proc_path.c_str(), pid_, worker_tid_)
                          : fxl::StringPrintf("%s/%d", proc_path.c_str(), pid_);
    }

    const std::string& canonical_cwd() const { return canonical_cwd_; }

   private:
    test_helper::ScopedTempDir cwd_dir_;
    std::string canonical_cwd_;
    pid_t pid_ = -1;
    pid_t worker_tid_ = -1;
    test_helper::Poker exit_poker_;
  };

  std::string TargetBaseDir(const TargetProcess& target) const {
    return target.BaseDir(proc_path(), GetParam().use_task_tid);
  }

  static void RunCaller(fit::function<void()> fn) {
    test_helper::ForkHelper helper;
    helper.OnlyWaitForForkedChildren();
    helper.RunInForkedProcess(std::move(fn));
    ASSERT_TRUE(helper.WaitForChildren());
  }

  static std::array<fbl::unique_fd, 3> OpenOpathLinks(const std::string& base_dir) {
    std::array<fbl::unique_fd, 3> fds;
    for (size_t i = 0; i < kLinks.size(); ++i) {
      std::string path = base_dir + "/" + kLinks[i];
      fds[i].reset(open(path.c_str(), O_PATH | O_NOFOLLOW | O_CLOEXEC));
      EXPECT_THAT(fds[i].get(), SyscallSucceeds()) << path;
    }
    return fds;
  }

  static void ExpectLinksDenied(const std::string& base_dir,
                                const std::array<fbl::unique_fd, 3>& held_opath_fds) {
    char buf[PATH_MAX];
    for (size_t i = 0; i < kLinks.size(); ++i) {
      std::string path = base_dir + "/" + kLinks[i];
      struct stat st{};
      ASSERT_THAT(lstat(path.c_str(), &st), SyscallSucceeds()) << path;
      EXPECT_TRUE(S_ISLNK(st.st_mode)) << path;
      ASSERT_THAT(fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds())
          << path;
      EXPECT_TRUE(S_ISLNK(st.st_mode)) << path;

      fbl::unique_fd fresh_opath_fd(open(path.c_str(), O_PATH | O_NOFOLLOW | O_CLOEXEC));
      ASSERT_THAT(fresh_opath_fd.get(), SyscallSucceeds()) << path;
      EXPECT_THAT(fbl::unique_fd(open(path.c_str(), O_PATH | O_CLOEXEC)).get(),
                  SyscallFailsWithErrno(EACCES))
          << path;

      EXPECT_THAT(readlink(path.c_str(), buf, sizeof(buf)), SyscallFailsWithErrno(EACCES)) << path;
      EXPECT_THAT(readlinkat(AT_FDCWD, path.c_str(), buf, sizeof(buf)),
                  SyscallFailsWithErrno(EACCES))
          << path;
      EXPECT_THAT(readlinkat(fresh_opath_fd.get(), "", buf, sizeof(buf)),
                  SyscallFailsWithErrno(EACCES))
          << path;
      ASSERT_TRUE(held_opath_fds[i].is_valid()) << path;
      EXPECT_THAT(readlinkat(held_opath_fds[i].get(), "", buf, sizeof(buf)),
                  SyscallFailsWithErrno(EACCES))
          << path;
      EXPECT_THAT(stat(path.c_str(), &st), SyscallFailsWithErrno(EACCES)) << path;
    }

    EXPECT_THAT(fbl::unique_fd(open((base_dir + "/cwd/probe").c_str(), O_RDONLY | O_CLOEXEC)).get(),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(
        fbl::unique_fd(open((base_dir + "/cwd").c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC)).get(),
        SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(
        fbl::unique_fd(open((base_dir + "/root/dev/null").c_str(), O_RDONLY | O_CLOEXEC)).get(),
        SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(
        fbl::unique_fd(open((base_dir + "/root").c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC))
            .get(),
        SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(fbl::unique_fd(open((base_dir + "/exe").c_str(), O_RDONLY | O_CLOEXEC)).get(),
                SyscallFailsWithErrno(EACCES));
  }

  void ExpectLinksAllowed(const std::string& base_dir, const std::string& expected_cwd) const {
    char buf[PATH_MAX];
    std::string self_exe_path = proc_path() + "/self/exe";
    ssize_t self_exe_len = readlink(self_exe_path.c_str(), buf, sizeof(buf));
    ASSERT_GT(self_exe_len, 0) << self_exe_path << ": " << strerror(errno);
    std::string expected_exe(buf, static_cast<size_t>(self_exe_len));

    for (const char* link : kLinks) {
      std::string path = base_dir + "/" + link;
      struct stat link_st{};
      ASSERT_THAT(lstat(path.c_str(), &link_st), SyscallSucceeds()) << path;
      EXPECT_TRUE(S_ISLNK(link_st.st_mode)) << path;
      struct stat target_st{};
      ASSERT_THAT(stat(path.c_str(), &target_st), SyscallSucceeds()) << path;
      if (strcmp(link, "exe") == 0) {
        EXPECT_TRUE(S_ISREG(target_st.st_mode)) << path;
      } else {
        EXPECT_TRUE(S_ISDIR(target_st.st_mode)) << path;
      }

      ssize_t len = readlink(path.c_str(), buf, sizeof(buf));
      ASSERT_GT(len, 0) << path << ": " << strerror(errno);
      std::string target(buf, static_cast<size_t>(len));
      if (strcmp(link, "cwd") == 0) {
        EXPECT_EQ(target, expected_cwd);
      } else if (strcmp(link, "root") == 0) {
        EXPECT_EQ(target, "/");
      } else {
        EXPECT_EQ(target, expected_exe);
      }

      fbl::unique_fd opath_fd(open(path.c_str(), O_PATH | O_NOFOLLOW | O_CLOEXEC));
      ASSERT_THAT(opath_fd.get(), SyscallSucceeds()) << path;
      ssize_t fd_len = readlinkat(opath_fd.get(), "", buf, sizeof(buf));
      ASSERT_GT(fd_len, 0) << path << ": " << strerror(errno);
      EXPECT_EQ(std::string(buf, static_cast<size_t>(fd_len)), target) << path;

      fbl::unique_fd followed_opath_fd(open(path.c_str(), O_PATH | O_CLOEXEC));
      ASSERT_THAT(followed_opath_fd.get(), SyscallSucceeds()) << path;
      struct stat followed_st{};
      ASSERT_THAT(fstat(followed_opath_fd.get(), &followed_st), SyscallSucceeds()) << path;
      EXPECT_FALSE(S_ISLNK(followed_st.st_mode)) << path;
      EXPECT_EQ(followed_st.st_dev, target_st.st_dev) << path;
      EXPECT_EQ(followed_st.st_ino, target_st.st_ino) << path;
    }

    EXPECT_THAT(fbl::unique_fd(open((base_dir + "/cwd/probe").c_str(), O_RDONLY | O_CLOEXEC)).get(),
                SyscallSucceeds());
    EXPECT_THAT(
        fbl::unique_fd(open((base_dir + "/root/dev/null").c_str(), O_RDONLY | O_CLOEXEC)).get(),
        SyscallSucceeds());

    // Opening `/proc/<pid>/exe` with `O_RDONLY` also checks DAC read permissions on the executable
    // file itself (e.g., Machina's `guest_interaction` stages test binaries as `0700` `root:root`),
    // while `open(..., O_PATH)` above already verifies that following the magic link is permitted.
    if (fbl::unique_fd(open(expected_exe.c_str(), O_RDONLY | O_CLOEXEC)).is_valid()) {
      EXPECT_THAT(fbl::unique_fd(open((base_dir + "/exe").c_str(), O_RDONLY | O_CLOEXEC)).get(),
                  SyscallSucceeds());
    }
  }
};

TEST_P(ProcTaskSymlinkAccessTest, UnprivilegedCrossUidDenied) {
  SKIP_UNLESS_PRIVILEGED(getuid() == 0);
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SETUID, CAP_SETGID}));
  SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids(kOtherUserId))
      << "Cannot switch UIDs in this environment.";

  TargetProcess target;
  ASSERT_NO_FATAL_FAILURE(target.Start({.dumpable = 1}));
  std::string base_dir = TargetBaseDir(target);

  // Open O_PATH|O_NOFOLLOW descriptors while privileged so both held-FD access and cached DirEntry
  // lookups are exercised after dropping privileges.
  auto held_opath_fds = OpenOpathLinks(base_dir);

  RunCaller([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kOtherUserId, kOtherGroupId));
    ExpectLinksDenied(base_dir, held_opath_fds);
  });
}

TEST_P(ProcTaskSymlinkAccessTest, SameUidNonDumpableDenied) {
  const bool drop_from_root = getuid() == 0;
  if (drop_from_root) {
    SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SETUID, CAP_SETGID}));
    SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids(kSameUserId))
        << "Cannot switch UIDs in this environment.";
  }

  TargetConfig target_config = {.drop_caps = !drop_from_root, .dumpable = 0};
  if (drop_from_root) {
    target_config.uid = kSameUserId;
    target_config.gid = kSameGroupId;
  }
  TargetProcess target;
  ASSERT_NO_FATAL_FAILURE(target.Start(target_config));
  std::string base_dir = TargetBaseDir(target);
  auto held_opath_fds = OpenOpathLinks(base_dir);

  RunCaller([&] {
    if (drop_from_root) {
      ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kSameUserId, kSameGroupId));
    } else {
      test_helper::DropAllCapabilities();
    }
    ExpectLinksDenied(base_dir, held_opath_fds);
  });
}

TEST_P(ProcTaskSymlinkAccessTest, SameUidDumpableAllowed) {
  const bool drop_from_root = getuid() == 0;
  if (drop_from_root) {
    SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SETUID, CAP_SETGID}));
    SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids(kSameUserId))
        << "Cannot switch UIDs in this environment.";
  }

  TargetConfig target_config = {.drop_caps = !drop_from_root, .dumpable = 1};
  if (drop_from_root) {
    target_config.uid = kSameUserId;
    target_config.gid = kSameGroupId;
  }
  TargetProcess target;
  ASSERT_NO_FATAL_FAILURE(target.Start(target_config));
  std::string base_dir = TargetBaseDir(target);

  RunCaller([&] {
    if (drop_from_root) {
      ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kSameUserId, kSameGroupId));
    } else {
      test_helper::DropAllCapabilities();
    }
    ExpectLinksAllowed(base_dir, target.canonical_cwd());
  });
}

TEST_P(ProcTaskSymlinkAccessTest, CrossUidWithCapSysPtraceAllowed) {
  SKIP_UNLESS_PRIVILEGED(getuid() == 0);
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SETUID, CAP_SETGID}));
  SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids(kOtherUserId))
      << "Cannot switch UIDs in this environment.";
  SKIP_UNLESS_PRIVILEGED(test_helper::HasPermittedCapabilities({CAP_SYS_PTRACE}));

  // Mark target non-dumpable as well so CAP_SYS_PTRACE is exercised against both UID mismatch and
  // PR_SET_DUMPABLE=0.
  TargetProcess target;
  ASSERT_NO_FATAL_FAILURE(target.Start({.dumpable = 0}));
  std::string base_dir = TargetBaseDir(target);
  auto held_opath_fds = OpenOpathLinks(base_dir);

  RunCaller([&] {
    ASSERT_TRUE(
        test_helper::SwitchToUnprivilegedUser(kOtherUserId, kOtherGroupId, /*keep_caps=*/true));
    ASSERT_TRUE(test_helper::HasCapabilityPermitted(CAP_SYS_PTRACE));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE));
    ASSERT_NO_FATAL_FAILURE(ExpectLinksDenied(base_dir, held_opath_fds));

    test_helper::SetCapabilityEffective(CAP_SYS_PTRACE);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE));
    ExpectLinksAllowed(base_dir, target.canonical_cwd());
  });
}

INSTANTIATE_TEST_SUITE_P(
    ProcTaskSymlinkAccessTest, ProcTaskSymlinkAccessTest,
    ::testing::Values(ProcTaskSymlinkScopeParam{.name = "Pid", .use_task_tid = false},
                      ProcTaskSymlinkScopeParam{.name = "TaskTid", .use_task_tid = true}),
    [](const auto& info) { return info.param.name; });

TEST_F(ProcfsTest, LeaderlessThreadGroupAccessible) {
  int raw_pipe[2];
  ASSERT_THAT(pipe(raw_pipe), SyscallSucceeds());
  fbl::unique_fd tid_pipe_read(raw_pipe[0]);
  fbl::unique_fd tid_pipe_write(raw_pipe[1]);
  test_helper::Rendezvous exit_worker = test_helper::MakeRendezvous();

  pid_t child_pid = fork();
  ASSERT_GE(child_pid, 0);
  if (child_pid == 0) {
    tid_pipe_read.reset();
    int write_fd = tid_pipe_write.release();
    test_helper::Rendezvous worker_started = test_helper::MakeRendezvous();
    std::thread worker([write_fd, &worker_started, &exit_worker] {
      pid_t worker_tid = static_cast<pid_t>(syscall(SYS_gettid));
      SAFE_SYSCALL(write(write_fd, &worker_tid, sizeof(worker_tid)));
      close(write_fd);
      worker_started.poker.poke();
      exit_worker.holder.hold();
      _exit(0);
    });
    worker.detach();
    worker_started.holder.hold();
    syscall(SYS_exit, 0);
  }
  auto cleanup_child = fit::defer([child_pid] {
    kill(child_pid, SIGKILL);
    waitpid(child_pid, nullptr, 0);
  });
  tid_pipe_write.reset();

  pid_t worker_tid = 0;
  ASSERT_EQ(read(tid_pipe_read.get(), &worker_tid, sizeof(worker_tid)),
            static_cast<ssize_t>(sizeof(worker_tid)));
  tid_pipe_read.reset();

  // Wait for the thread-group leader to exit. On Linux, the exited group leader remains in
  // /proc/<pid>/task/<pid> in State: Z until the entire thread group exits; on Starnix, the
  // exited leader's task entry is removed immediately (ENOENT).
  std::string leader_status_path =
      fxl::StringPrintf("/proc/%d/task/%d/status", child_pid, child_pid);
  while (true) {
    std::string leader_status;
    if (!files::ReadFileToString(leader_status_path, &leader_status)) {
      EXPECT_THAT(open(leader_status_path.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
      break;
    }
    if (!test_helper::IsStarnix() && leader_status.find("State:\tZ") != std::string::npos) {
      break;
    }
    usleep(1000);
  }

  std::string status_path = fxl::StringPrintf("/proc/%d/status", child_pid);
  std::string status_contents;
  ASSERT_TRUE(files::ReadFileToString(status_path, &status_contents)) << strerror(errno);
  EXPECT_THAT(status_contents, ContainsRegex(fxl::StringPrintf("Tgid:\t%d", child_pid)));
  EXPECT_THAT(status_contents, ContainsRegex(fxl::StringPrintf("Pid:\t%d", child_pid)));

  std::string stat_path = fxl::StringPrintf("/proc/%d/stat", child_pid);
  std::string stat_contents;
  ASSERT_TRUE(files::ReadFileToString(stat_path, &stat_contents)) << strerror(errno);
  EXPECT_FALSE(stat_contents.empty());

  std::string limits_path = fxl::StringPrintf("/proc/%d/limits", child_pid);
  std::string limits_contents;
  ASSERT_TRUE(files::ReadFileToString(limits_path, &limits_contents)) << strerror(errno);
  EXPECT_FALSE(limits_contents.empty());

  if (test_helper::IsStarnix()) {
    std::string mounts_path = fxl::StringPrintf("/proc/%d/mounts", child_pid);
    std::string mounts_contents;
    ASSERT_TRUE(files::ReadFileToString(mounts_path, &mounts_contents)) << strerror(errno);
    EXPECT_FALSE(mounts_contents.empty());

    std::string mountinfo_path = fxl::StringPrintf("/proc/%d/mountinfo", child_pid);
    std::string mountinfo_contents;
    ASSERT_TRUE(files::ReadFileToString(mountinfo_path, &mountinfo_contents)) << strerror(errno);
    EXPECT_FALSE(mountinfo_contents.empty());
  }

  std::string task_list_dir = fxl::StringPrintf("/proc/%d/task", child_pid);
  std::vector<std::string> task_entries;
  ASSERT_TRUE(files::ReadDirContents(task_list_dir, &task_entries));
  EXPECT_EQ(std::count(task_entries.begin(), task_entries.end(), std::to_string(worker_tid)), 1);
  if (test_helper::IsStarnix()) {
    EXPECT_EQ(std::count(task_entries.begin(), task_entries.end(), std::to_string(child_pid)), 0);
  }

  std::string worker_status_path =
      fxl::StringPrintf("/proc/%d/task/%d/status", child_pid, worker_tid);
  std::string worker_status;
  ASSERT_TRUE(files::ReadFileToString(worker_status_path, &worker_status)) << strerror(errno);
  EXPECT_THAT(worker_status, ContainsRegex(fxl::StringPrintf("Pid:\t%d", worker_tid)));

  exit_worker.poker.poke();
  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceeds());
  cleanup_child.cancel();
}

TEST(ProcHidePidTest, HidePidAndGidMountOptions) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }
  if (getuid() != 0) {
    GTEST_SKIP() << "Not running as root, skipping.";
  }

  test_helper::ScopedTempDir temp_dir;
  ASSERT_THAT(mount("proc", temp_dir.path().c_str(), "proc", 0, "hidepid=2,gid=3009"),
              SyscallSucceeds());
  auto cleanup = fit::defer([&] {
    mount("proc", temp_dir.path().c_str(), "proc", MS_REMOUNT, "hidepid=0,gid=0");
    umount2(temp_dir.path().c_str(), MNT_DETACH);
  });

  std::string mounts_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/mounts", &mounts_contents));
  EXPECT_THAT(mounts_contents, ContainsRegex("gid=3009,hidepid=(2|invisible)"));

  pid_t parent_pid = getpid();
  std::string parent_proc_dir = fxl::StringPrintf("%s/%d", temp_dir.path().c_str(), parent_pid);
  std::string parent_cmdline =
      fxl::StringPrintf("%s/%d/cmdline", temp_dir.path().c_str(), parent_pid);
  std::string parent_task_dir =
      fxl::StringPrintf("%s/%d/task/%d", temp_dir.path().c_str(), parent_pid, parent_pid);
  std::string parent_task_cmdline =
      fxl::StringPrintf("%s/%d/task/%d/cmdline", temp_dir.path().c_str(), parent_pid, parent_pid);

  // Keep open FDs to parent's /proc/<pid> and /proc/<pid>/task/<tid> so their dentries remain
  // pinned in DirEntry::children (which holds Weak<DirEntry>) and cached dentry revalidation
  // is exercised for unprivileged callers.
  fbl::unique_fd pinned_proc_fd(SAFE_SYSCALL(open(parent_proc_dir.c_str(), O_PATH | O_DIRECTORY)));
  fbl::unique_fd pinned_task_fd(SAFE_SYSCALL(open(parent_task_dir.c_str(), O_PATH | O_DIRECTORY)));
  struct stat parent_st{};
  ASSERT_THAT(stat(parent_cmdline.c_str(), &parent_st), SyscallSucceeds());
  ASSERT_THAT(stat(parent_task_cmdline.c_str(), &parent_st), SyscallSucceeds());

  // An unprivileged process not in gid 3009 cannot see or stat parent's /proc/<pid>
  // or /proc/<pid>/task/<tid>, but can see and stat its own /proc/<pid>.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setgroups(0, nullptr));
    SAFE_SYSCALL(setgid(65534));
    SAFE_SYSCALL(setuid(65534));

    struct stat st{};
    EXPECT_THAT(stat(parent_proc_dir.c_str(), &st), SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(open(parent_cmdline.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(stat(parent_task_dir.c_str(), &st), SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(open(parent_task_cmdline.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

    struct statx stx{};
    EXPECT_THAT(syscall(SYS_statx, pinned_proc_fd.get(), "", AT_EMPTY_PATH | AT_STATX_DONT_SYNC,
                        STATX_BASIC_STATS, &stx),
                SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(syscall(SYS_statx, pinned_task_fd.get(), "", AT_EMPTY_PATH | AT_STATX_DONT_SYNC,
                        STATX_BASIC_STATS, &stx),
                SyscallFailsWithErrno(ENOENT));

    std::string self_proc_dir = fxl::StringPrintf("%s/%d", temp_dir.path().c_str(), getpid());
    std::string self_task_dir =
        fxl::StringPrintf("%s/%d/task/%d", temp_dir.path().c_str(), getpid(), getpid());
    EXPECT_THAT(stat(self_proc_dir.c_str(), &st), SyscallSucceeds());
    EXPECT_THAT(stat(self_task_dir.c_str(), &st), SyscallSucceeds());

    std::vector<std::string> entries;
    ASSERT_TRUE(files::ReadDirContents(temp_dir.path(), &entries));
    EXPECT_EQ(std::count(entries.begin(), entries.end(), std::to_string(parent_pid)), 0);
    EXPECT_EQ(std::count(entries.begin(), entries.end(), std::to_string(getpid())), 1);
  });
  ASSERT_TRUE(helper.WaitForChildren());
  pinned_proc_fd.reset();
  pinned_task_fd.reset();

  // An unprivileged process in gid 3009 can see and stat parent's /proc/<pid> and
  // /proc/<pid>/task/<tid>.
  helper.RunInForkedProcess([&] {
    gid_t groups[] = {3009};
    SAFE_SYSCALL(setgroups(1, groups));
    SAFE_SYSCALL(setgid(65534));
    SAFE_SYSCALL(setuid(65534));

    struct stat st{};
    EXPECT_THAT(stat(parent_proc_dir.c_str(), &st), SyscallSucceeds());
    EXPECT_THAT(stat(parent_task_dir.c_str(), &st), SyscallSucceeds());
    fbl::unique_fd fd(open(parent_cmdline.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << strerror(errno);
    fbl::unique_fd task_fd(open(parent_task_cmdline.c_str(), O_RDONLY));
    EXPECT_TRUE(task_fd.is_valid()) << strerror(errno);
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Remount with hidepid=0 (omitting gid) so an unprivileged process can open FDs to parent's
  // /proc/<pid> and /proc/<pid>/task, verifying that gid=3009 is preserved across partial remounts,
  // then remount with hidepid=noaccess and hidepid=ptraceable while holding those FDs to verify
  // dynamic enforcement on fstat, getdents64, openat, and "." / "..".
  std::string parent_task_list_dir =
      fxl::StringPrintf("%s/%d/task", temp_dir.path().c_str(), parent_pid);
  ASSERT_THAT(mount("proc", temp_dir.path().c_str(), "proc", MS_REMOUNT, "hidepid=0"),
              SyscallSucceeds());
  ASSERT_TRUE(files::ReadFileToString("/proc/mounts", &mounts_contents));
  EXPECT_THAT(mounts_contents, ContainsRegex("gid=3009"));
  fbl::unique_fd held_proc_fd(SAFE_SYSCALL(open(parent_proc_dir.c_str(), O_RDONLY | O_DIRECTORY)));
  fbl::unique_fd held_task_list_fd(
      SAFE_SYSCALL(open(parent_task_list_dir.c_str(), O_RDONLY | O_DIRECTORY)));

  // Remount with hidepid=noaccess (1), omitting gid to verify gid=3009 remains preserved:
  // unprivileged process not in gid 3009 can stat parent's /proc/<pid>, but cannot open it,
  // open files inside it, or traverse "." / ".." / task/<tid> (EPERM). Reading directory
  // entries via an already-open FD continues to succeed while the target process is alive.
  ASSERT_THAT(mount("proc", temp_dir.path().c_str(), "proc", MS_REMOUNT, "hidepid=noaccess"),
              SyscallSucceeds());
  ASSERT_TRUE(files::ReadFileToString("/proc/mounts", &mounts_contents));
  EXPECT_THAT(mounts_contents, ContainsRegex("gid=3009,hidepid=(1|noaccess)"));
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setgroups(0, nullptr));
    SAFE_SYSCALL(setgid(65534));
    SAFE_SYSCALL(setuid(65534));

    struct stat st{};
    EXPECT_THAT(stat(parent_proc_dir.c_str(), &st), SyscallSucceeds());
    EXPECT_THAT(fstat(held_proc_fd.get(), &st), SyscallSucceeds());
    EXPECT_THAT(access(parent_proc_dir.c_str(), F_OK), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(access(parent_proc_dir.c_str(), X_OK), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(open(parent_proc_dir.c_str(), O_RDONLY | O_DIRECTORY),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(open(parent_cmdline.c_str(), O_RDONLY), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(openat(held_proc_fd.get(), "cmdline", O_RDONLY), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(fstatat(held_proc_fd.get(), ".", &st, 0), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(fstatat(held_proc_fd.get(), "..", &st, 0), SyscallFailsWithErrno(EPERM));
    char dirent_buf[256];
    EXPECT_THAT(syscall(SYS_getdents64, held_proc_fd.get(), dirent_buf, sizeof(dirent_buf)),
                SyscallSucceeds());
    EXPECT_THAT(syscall(SYS_getdents64, held_task_list_fd.get(), dirent_buf, sizeof(dirent_buf)),
                SyscallSucceeds());
    EXPECT_THAT(stat(parent_task_dir.c_str(), &st), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(open(parent_task_cmdline.c_str(), O_RDONLY), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Remount with hidepid=ptraceable (4), omitting gid: even a process in gid 3009 with a
  // different UID cannot see or stat parent's /proc/<pid> (ENOENT), and fstat/openat on a
  // held FD fail.
  ASSERT_THAT(mount("proc", temp_dir.path().c_str(), "proc", MS_REMOUNT, "hidepid=ptraceable"),
              SyscallSucceeds());
  ASSERT_TRUE(files::ReadFileToString("/proc/mounts", &mounts_contents));
  EXPECT_THAT(mounts_contents, ContainsRegex("gid=3009,hidepid=(4|ptraceable)"));
  helper.RunInForkedProcess([&] {
    gid_t groups[] = {3009};
    SAFE_SYSCALL(setgroups(1, groups));
    SAFE_SYSCALL(setgid(65534));
    SAFE_SYSCALL(setuid(65534));

    struct stat st{};
    EXPECT_THAT(stat(parent_proc_dir.c_str(), &st), SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(fstat(held_proc_fd.get(), &st), SyscallFailsWithErrno(ENOENT));
    struct statx stx{};
    EXPECT_THAT(syscall(SYS_statx, held_proc_fd.get(), "", AT_EMPTY_PATH | AT_STATX_DONT_SYNC,
                        STATX_BASIC_STATS, &stx),
                SyscallFailsWithErrno(ENOENT));
    // Note: When /proc/<pid> is already cached in the VFS dcache (e.g. pinned by held_proc_fd),
    // Linux 6.1's proc_pid_permission returns EPERM under hidepid=ptraceable whereas uncached
    // proc_pid_lookup returns ENOENT.
    EXPECT_THAT(open(parent_cmdline.c_str(), O_RDONLY),
                SyscallFailsWithErrno(testing::AnyOf(ENOENT, EPERM)));
    EXPECT_THAT(openat(held_proc_fd.get(), "cmdline", O_RDONLY),
                SyscallFailsWithErrno(testing::AnyOf(ENOENT, EPERM)));
    EXPECT_THAT(lseek(held_proc_fd.get(), 0, SEEK_SET), SyscallSucceeds());
    EXPECT_THAT(lseek(held_task_list_fd.get(), 0, SEEK_SET), SyscallSucceeds());
    char dirent_buf[256];
    EXPECT_THAT(syscall(SYS_getdents64, held_proc_fd.get(), dirent_buf, sizeof(dirent_buf)),
                SyscallSucceeds());
    EXPECT_THAT(syscall(SYS_getdents64, held_task_list_fd.get(), dirent_buf, sizeof(dirent_buf)),
                SyscallSucceeds());
    EXPECT_THAT(stat(parent_task_dir.c_str(), &st),
                SyscallFailsWithErrno(testing::AnyOf(ENOENT, EPERM)));
    EXPECT_THAT(open(parent_task_cmdline.c_str(), O_RDONLY),
                SyscallFailsWithErrno(testing::AnyOf(ENOENT, EPERM)));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Invalid hidepid values are rejected with EINVAL.
  EXPECT_THAT(mount("proc", temp_dir.path().c_str(), "proc", MS_REMOUNT, "hidepid=3"),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount("proc", temp_dir.path().c_str(), "proc", MS_REMOUNT, "hidepid=invalid"),
              SyscallFailsWithErrno(EINVAL));
}

struct ProcHidePidSubdirParam {
  const char* name;
  bool hold_child;
};

// Under hidepid=invisible, /proc/<pid> itself rejects lookups by an unprivileged caller with
// ENOENT, whereas already-open subdirectory FDs (fd, fdinfo, ns, attr) continue to allow lookups
// on both fresh entries (NewEntry) and pinned entries (HeldEntry).
class ProcHidePidHeldSubdirTest : public ProcTestBase,
                                  public ::testing::WithParamInterface<ProcHidePidSubdirParam> {
 protected:
  static constexpr uid_t kUnprivUid = 1000;
  static constexpr gid_t kUnprivGid = 1000;

  void SetUp() override {
    ProcTestBase::SetUp();
    if (!CanMountAndDropCreds()) {
      GTEST_SKIP() << "Requires root with CAP_SYS_ADMIN, CAP_SETUID, CAP_SETGID, and "
                      "CAP_DAC_OVERRIDE";
    }
    ASSERT_TRUE(target_pipe_.ReadSide().is_valid());
    ASSERT_THAT(mount("proc", proc_dir_.path().c_str(), "proc", 0, "hidepid=invisible"),
                SyscallSucceeds());
    mounted_ = true;
  }

  void TearDown() override {
    EXPECT_TRUE(fork_helper_.WaitForChildren());
    if (mounted_) {
      EXPECT_THAT(umount2(proc_dir_.path().c_str(), MNT_DETACH), SyscallSucceeds());
    }
    ProcTestBase::TearDown();
  }

  static bool CanMountAndDropCreds() {
    return geteuid() == 0 && getegid() == 0 && test_helper::HasSysAdmin() &&
           test_helper::HasCapability(CAP_SETUID) && test_helper::HasCapability(CAP_SETGID) &&
           test_helper::HasCapability(CAP_DAC_OVERRIDE);
  }

  fbl::unique_fd OpenTargetDir(const char* subdir = nullptr) const {
    std::string path =
        subdir == nullptr
            ? fxl::StringPrintf("%s/%d", proc_dir_.path().c_str(), getpid())
            : fxl::StringPrintf("%s/%d/%s", proc_dir_.path().c_str(), getpid(), subdir);
    return fbl::unique_fd(open(path.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
  }

  // Drops to kUnprivUid:kUnprivGid so hidepid=invisible hides the root-owned parent process, while
  // retaining CAP_DAC_OVERRIDE so 0500 fd and fdinfo directories remain searchable.
  static void DropToHiddenUserWithDacOverride() {
    ASSERT_THAT(prctl(PR_SET_KEEPCAPS, 1), SyscallSucceeds());
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kUnprivGid, kUnprivGid, kUnprivGid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kUnprivUid, kUnprivUid, kUnprivUid), SyscallSucceeds());
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
  }

  void ExpectSubdirLookupSucceeds(const char* subdir, const std::string& entry_name) {
    fbl::unique_fd dir_fd = OpenTargetDir(subdir);
    ASSERT_THAT(dir_fd.get(), SyscallSucceeds());
    fbl::unique_fd held_child;
    struct stat held_st{};
    if (GetParam().hold_child) {
      held_child.reset(openat(dir_fd.get(), entry_name.c_str(), O_PATH | O_NOFOLLOW));
      ASSERT_THAT(held_child.get(), SyscallSucceeds());
      ASSERT_THAT(fstatat(dir_fd.get(), entry_name.c_str(), &held_st, AT_SYMLINK_NOFOLLOW),
                  SyscallSucceeds());
    }
    fork_helper_.RunInForkedProcess([&] {
      ASSERT_NO_FATAL_FAILURE(DropToHiddenUserWithDacOverride());
      struct stat st{};
      ASSERT_THAT(fstatat(dir_fd.get(), entry_name.c_str(), &st, AT_SYMLINK_NOFOLLOW),
                  SyscallSucceeds());
      if (GetParam().hold_child) {
        EXPECT_EQ(st.st_ino, held_st.st_ino);
      }
    });
  }

  int target_fd() const { return target_pipe_.ReadSide().get(); }

  test_helper::ScopedTempDir proc_dir_;
  test_helper::ScopedPipe target_pipe_;
  test_helper::ForkHelper fork_helper_;
  bool mounted_ = false;
};

TEST_P(ProcHidePidHeldSubdirTest, PidDirLookupFailsWithEnoent) {
  fbl::unique_fd pid_dir = OpenTargetDir();
  ASSERT_THAT(pid_dir.get(), SyscallSucceeds());
  fbl::unique_fd held_child;
  if (GetParam().hold_child) {
    held_child.reset(openat(pid_dir.get(), "stat", O_PATH | O_NOFOLLOW));
    ASSERT_THAT(held_child.get(), SyscallSucceeds());
  }
  fork_helper_.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToHiddenUserWithDacOverride());
    struct stat st{};
    EXPECT_THAT(fstatat(pid_dir.get(), "stat", &st, AT_SYMLINK_NOFOLLOW),
                SyscallFailsWithErrno(ENOENT));
  });
}

TEST_P(ProcHidePidHeldSubdirTest, FdDirLookupSucceeds) {
  ExpectSubdirLookupSucceeds("fd", std::to_string(target_fd()));
}

TEST_P(ProcHidePidHeldSubdirTest, FdInfoDirLookupSucceeds) {
  ExpectSubdirLookupSucceeds("fdinfo", std::to_string(target_fd()));
}

TEST_P(ProcHidePidHeldSubdirTest, NsDirLinkLookupSucceeds) {
  ExpectSubdirLookupSucceeds("ns", "mnt");
}

TEST_P(ProcHidePidHeldSubdirTest, NsDirTargetOpenFailsWithEacces) {
  fbl::unique_fd ns_dir = OpenTargetDir("ns");
  ASSERT_THAT(ns_dir.get(), SyscallSucceeds());
  fbl::unique_fd held_target;
  if (GetParam().hold_child) {
    held_target.reset(openat(ns_dir.get(), "mnt", O_RDONLY));
    ASSERT_THAT(held_target.get(), SyscallSucceeds());
  }
  fork_helper_.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToHiddenUserWithDacOverride());
    EXPECT_THAT(openat(ns_dir.get(), "mnt", O_RDONLY), SyscallFailsWithErrno(EACCES));
  });
}

TEST_P(ProcHidePidHeldSubdirTest, AttrDirLookupSucceeds) {
  ExpectSubdirLookupSucceeds("attr", "current");
}

INSTANTIATE_TEST_SUITE_P(
    ProcHidePidHeldSubdirTest, ProcHidePidHeldSubdirTest,
    ::testing::Values(ProcHidePidSubdirParam{.name = "NewEntry", .hold_child = false},
                      ProcHidePidSubdirParam{.name = "HeldEntry", .hold_child = true}),
    [](const auto& info) { return info.param.name; });

blksize_t ExpectedProcfsBlksize() {
  // Linux's procfs sets s_blocksize = 1024 in proc_fill_super, whereas Starnix sets st_blksize to
  // PAGE_SIZE so Bionic stdio buffers size to a full page.
  return test_helper::IsStarnix() ? static_cast<blksize_t>(sysconf(_SC_PAGESIZE)) : 1024;
}

TEST(ProcfsBlksizeTest, FileFstatBlksize) {
  const blksize_t expected_blksize = ExpectedProcfsBlksize();
  for (const char* path : {"/proc/self/smaps", "/proc/self/maps", "/proc/uptime"}) {
    fbl::unique_fd fd(open(path, O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << "open failed for " << path << ": " << strerror(errno);
    struct stat st;
    ASSERT_EQ(fstat(fd.get(), &st), 0) << "fstat failed for " << path << ": " << strerror(errno);
    EXPECT_EQ(st.st_blksize, expected_blksize) << "path: " << path;
  }
}

TEST(ProcfsBlksizeTest, StatBlksize) {
  const blksize_t expected_blksize = ExpectedProcfsBlksize();
  for (const char* path :
       {"/proc", "/proc/self", "/proc/self/fd", "/proc/sys", "/proc/self/attr", "/proc/kmsg"}) {
    struct stat st;
    ASSERT_EQ(stat(path, &st), 0) << "stat failed for " << path << ": " << strerror(errno);
    EXPECT_EQ(st.st_blksize, expected_blksize) << "path: " << path;
  }
}

struct KernelTextBounds {
  std::optional<uint64_t> stext;
  std::optional<uint64_t> etext;
};

std::optional<KernelTextBounds> ReadKernelTextBoundsFromFd(int fd) {
  std::string contents;
  if (!files::ReadFileDescriptorToString(fd, &contents)) {
    return std::nullopt;
  }
  std::istringstream stream(contents);
  std::string line;
  KernelTextBounds bounds;
  while (std::getline(stream, line)) {
    uint64_t addr = 0;
    char type = 0;
    char name[256] = {};
    if (sscanf(line.c_str(), "%" SCNx64 " %c %255s", &addr, &type, name) == 3) {
      if (strcmp(name, "_stext") == 0) {
        bounds.stext = addr;
      } else if (strcmp(name, "_etext") == 0) {
        bounds.etext = addr;
      }
      if (bounds.stext.has_value() && bounds.etext.has_value()) {
        break;
      }
    }
  }
  return bounds;
}

std::optional<KernelTextBounds> ReadKernelTextBounds() {
  fbl::unique_fd fd(open("/proc/kallsyms", O_RDONLY | O_CLOEXEC));
  if (!fd.is_valid()) {
    return std::nullopt;
  }
  return ReadKernelTextBoundsFromFd(fd.get());
}

TEST(ProcKallsymsTest, TextSectionSymbolsPresent) {
  if (access("/proc/kallsyms", R_OK) != 0) {
    GTEST_SKIP() << "/proc/kallsyms is not readable: " << strerror(errno);
  }

  std::string kptr_restrict;
  bool has_kptr_restrict =
      files::ReadFileToString("/proc/sys/kernel/kptr_restrict", &kptr_restrict);
  std::string perf_paranoid_str;
  int perf_paranoid = 2;
  if (files::ReadFileToString(test_helper::kPerfEventParanoidPath, &perf_paranoid_str)) {
    perf_paranoid = atoi(perf_paranoid_str.c_str());
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    if (test_helper::HasCapabilityEffective(CAP_SYSLOG)) {
      test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
    }
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYSLOG));
    std::optional<KernelTextBounds> bounds = ReadKernelTextBounds();
    ASSERT_TRUE(bounds.has_value());
    ASSERT_TRUE(bounds->stext.has_value());
    ASSERT_TRUE(bounds->etext.has_value());
    if (has_kptr_restrict && (kptr_restrict == "1\n" || kptr_restrict == "2\n")) {
      EXPECT_EQ(*bounds->stext, 0u);
      EXPECT_EQ(*bounds->etext, 0u);
    } else if (has_kptr_restrict && kptr_restrict == "0\n") {
      if (test_helper::IsStarnix() || perf_paranoid <= 1) {
        EXPECT_NE(*bounds->stext, 0u);
        EXPECT_GT(*bounds->etext, *bounds->stext);
      } else {
        EXPECT_EQ(*bounds->stext, 0u);
        EXPECT_EQ(*bounds->etext, 0u);
      }
    }
  });
}

TEST(ProcKallsymsTest, KptrRestrictControlsKernelSymbolAddresses) {
  if (!test_helper::HasSysAdmin() || !test_helper::HasCapabilityEffective(CAP_SYSLOG)) {
    GTEST_SKIP() << "Requires CAP_SYS_ADMIN and CAP_SYSLOG";
  }
  if (access("/proc/kallsyms", R_OK) != 0 || access("/proc/sys/kernel/kptr_restrict", R_OK) != 0) {
    GTEST_SKIP() << "/proc/kallsyms or /proc/sys/kernel/kptr_restrict is not accessible";
  }

  constexpr const char* kKptrRestrictPath = "/proc/sys/kernel/kptr_restrict";
  auto scoped_kptr_restrict = test_helper::ScopedSysctl::Create(kKptrRestrictPath);
  ASSERT_THAT(scoped_kptr_restrict, SyscallResultIsOk());
  auto scoped_perf_paranoid = test_helper::ScopedSysctl::PerfEventParanoid(1);
  ASSERT_THAT(scoped_perf_paranoid, SyscallResultIsOk());

  // Reject out-of-range, signed-positive, whitespace-only, non-UTF8, or malformed values with
  // EINVAL.
  for (const char* invalid : {"-1", "+1", "3", "256", "999999999", " \n", "\xff", "invalid"}) {
    fbl::unique_fd fd(open(kKptrRestrictPath, O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(write(fd.get(), invalid, strlen(invalid)), SyscallFailsWithErrno(EINVAL));
  }

  // Zero-length write succeeds with 0 bytes written and leaves kptr_restrict unchanged.
  {
    ASSERT_TRUE(files::WriteFile(kKptrRestrictPath, "2\n"));
    fbl::unique_fd fd(open(kKptrRestrictPath, O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_EQ(write(fd.get(), "", 0), 0);
    std::string read_back;
    ASSERT_TRUE(files::ReadFileToString(kKptrRestrictPath, &read_back));
    EXPECT_EQ(read_back, "2\n");
  }

  // Reject writes when the writer lacks CAP_SYS_ADMIN (including zero-length writes).
  {
    fbl::unique_fd fd(open(kKptrRestrictPath, O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
      ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_ADMIN));
      EXPECT_THAT(write(fd.get(), "", 0), SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(write(fd.get(), "1", 1), SyscallFailsWithErrno(EPERM));
    });
  }

  // Mode 0 (including newline-terminated sysctl writes): expose non-zero ordered kernel symbol
  // addresses to all readers.
  ASSERT_TRUE(files::WriteFile(kKptrRestrictPath, "0\n"));
  {
    std::string read_back;
    ASSERT_TRUE(files::ReadFileToString(kKptrRestrictPath, &read_back));
    EXPECT_EQ(read_back, "0\n");

    std::optional<KernelTextBounds> bounds = ReadKernelTextBounds();
    ASSERT_TRUE(bounds.has_value());
    ASSERT_TRUE(bounds->stext.has_value());
    ASSERT_TRUE(bounds->etext.has_value());
    EXPECT_NE(*bounds->stext, 0u);
    EXPECT_GT(*bounds->etext, *bounds->stext);

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([] {
      test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
      ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYSLOG));
      std::optional<KernelTextBounds> unpriv_bounds = ReadKernelTextBounds();
      ASSERT_TRUE(unpriv_bounds.has_value());
      ASSERT_TRUE(unpriv_bounds->stext.has_value());
      ASSERT_TRUE(unpriv_bounds->etext.has_value());
      EXPECT_NE(*unpriv_bounds->stext, 0u);
      EXPECT_GT(*unpriv_bounds->etext, *unpriv_bounds->stext);
    });
  }

  // Mode 1 (including leading/trailing whitespace): expose non-zero addresses only to readers
  // holding CAP_SYSLOG at open() time; mask to zero otherwise.
  ASSERT_TRUE(files::WriteFile(kKptrRestrictPath, " 1 \n"));
  {
    std::string read_back;
    ASSERT_TRUE(files::ReadFileToString(kKptrRestrictPath, &read_back));
    EXPECT_EQ(read_back, "1\n");

    fbl::unique_fd priv_kallsyms_fd(open("/proc/kallsyms", O_RDONLY | O_CLOEXEC));
    ASSERT_THAT(priv_kallsyms_fd.get(), SyscallSucceeds());

    std::optional<KernelTextBounds> bounds = ReadKernelTextBoundsFromFd(priv_kallsyms_fd.get());
    ASSERT_TRUE(bounds.has_value());
    ASSERT_TRUE(bounds->stext.has_value());
    ASSERT_TRUE(bounds->etext.has_value());
    EXPECT_NE(*bounds->stext, 0u);
    EXPECT_GT(*bounds->etext, *bounds->stext);

    // Verify open-time credential evaluation: a child without CAP_SYSLOG reading from a descriptor
    // opened with CAP_SYSLOG still observes non-zero addresses, while opening /proc/kallsyms anew
    // without CAP_SYSLOG masks addresses to zero.
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
      ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYSLOG));

      ASSERT_THAT(lseek(priv_kallsyms_fd.get(), 0, SEEK_SET), SyscallSucceeds());
      std::optional<KernelTextBounds> inherited_bounds =
          ReadKernelTextBoundsFromFd(priv_kallsyms_fd.get());
      ASSERT_TRUE(inherited_bounds.has_value());
      ASSERT_TRUE(inherited_bounds->stext.has_value());
      EXPECT_NE(*inherited_bounds->stext, 0u);

      std::optional<KernelTextBounds> unpriv_bounds = ReadKernelTextBounds();
      ASSERT_TRUE(unpriv_bounds.has_value());
      ASSERT_TRUE(unpriv_bounds->stext.has_value());
      ASSERT_TRUE(unpriv_bounds->etext.has_value());
      EXPECT_EQ(*unpriv_bounds->stext, 0u);
      EXPECT_EQ(*unpriv_bounds->etext, 0u);
    });
  }

  // Mode 2: mask kernel symbol addresses to zero for all newly opened readers, including
  // CAP_SYSLOG holders.
  ASSERT_TRUE(files::WriteFile(kKptrRestrictPath, "2\n"));
  {
    std::string read_back;
    ASSERT_TRUE(files::ReadFileToString(kKptrRestrictPath, &read_back));
    EXPECT_EQ(read_back, "2\n");

    fbl::unique_fd masked_kallsyms_fd(open("/proc/kallsyms", O_RDONLY | O_CLOEXEC));
    ASSERT_THAT(masked_kallsyms_fd.get(), SyscallSucceeds());

    std::optional<KernelTextBounds> bounds = ReadKernelTextBoundsFromFd(masked_kallsyms_fd.get());
    ASSERT_TRUE(bounds.has_value());
    ASSERT_TRUE(bounds->stext.has_value());
    ASSERT_TRUE(bounds->etext.has_value());
    EXPECT_EQ(*bounds->stext, 0u);
    EXPECT_EQ(*bounds->etext, 0u);

    {
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([] {
        test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
        ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYSLOG));
        std::optional<KernelTextBounds> unpriv_bounds = ReadKernelTextBounds();
        ASSERT_TRUE(unpriv_bounds.has_value());
        ASSERT_TRUE(unpriv_bounds->stext.has_value());
        ASSERT_TRUE(unpriv_bounds->etext.has_value());
        EXPECT_EQ(*unpriv_bounds->stext, 0u);
        EXPECT_EQ(*unpriv_bounds->etext, 0u);
      });
    }

    // Lowering kptr_restrict back to 0 does not retroactively expose addresses on a descriptor
    // opened while kptr_restrict was 2, whereas a newly opened descriptor sees non-zero addresses.
    ASSERT_TRUE(files::WriteFile(kKptrRestrictPath, "0\n"));
    ASSERT_THAT(lseek(masked_kallsyms_fd.get(), 0, SEEK_SET), SyscallSucceeds());
    std::optional<KernelTextBounds> still_masked =
        ReadKernelTextBoundsFromFd(masked_kallsyms_fd.get());
    ASSERT_TRUE(still_masked.has_value());
    ASSERT_TRUE(still_masked->stext.has_value());
    EXPECT_EQ(*still_masked->stext, 0u);

    std::optional<KernelTextBounds> newly_opened = ReadKernelTextBounds();
    ASSERT_TRUE(newly_opened.has_value());
    ASSERT_TRUE(newly_opened->stext.has_value());
    EXPECT_NE(*newly_opened->stext, 0u);
  }
}

// Parses a whole decimal string. Returns std::nullopt if it is not a valid number.
std::optional<uint64_t> ParseUint64(const std::string& value) {
  char* end = nullptr;
  errno = 0;
  const uint64_t result = strtoull(value.c_str(), &end, 10);
  if (value.empty() || errno != 0 || *end != '\0') {
    return std::nullopt;
  }
  return result;
}

// Returns the value of `field` in /proc/<pid>/status contents, in kB.
std::optional<uint64_t> StatusFieldKb(const std::string& status, std::string_view field) {
  const std::string key = std::format("\n{}:", field);
  const size_t pos = status.find(key);
  if (pos == std::string::npos) {
    return std::nullopt;
  }
  const char* start = status.c_str() + pos + key.size();
  char* end = nullptr;
  errno = 0;
  const uint64_t value = strtoull(start, &end, 10);
  if (end == start || errno != 0) {
    return std::nullopt;
  }
  return value;
}

// A process that reads the memory stats of another process must see a mapping that the other
// process created after its previous read, even when the two reads are close together.
TEST(ProcfsMemoryStatsTest, StatusOfOtherProcessReflectsNewMapping) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  constexpr size_t kPages = 1024;
  const uint64_t mapping_kb = kPages * page_size / 1024;
  const std::string status_path = std::format("/proc/{}/status", getpid());

  test_helper::ForkHelper helper;
  int to_child[2];
  int to_parent[2];
  ASSERT_THAT(pipe2(to_child, O_CLOEXEC), SyscallSucceeds());
  ASSERT_THAT(pipe2(to_parent, O_CLOEXEC), SyscallSucceeds());
  fbl::unique_fd child_reads(to_child[0]);
  fbl::unique_fd parent_writes(to_child[1]);
  fbl::unique_fd parent_reads(to_parent[0]);
  fbl::unique_fd child_writes(to_parent[1]);

  helper.RunInForkedProcess([&] {
    parent_writes.reset();
    parent_reads.reset();

    std::string before;
    ASSERT_TRUE(files::ReadFileToString(status_path, &before));
    std::optional<uint64_t> vm_size_before = StatusFieldKb(before, "VmSize");
    ASSERT_TRUE(vm_size_before.has_value()) << before;

    char token = 0;
    ASSERT_EQ(write(child_writes.get(), &token, 1), 1);
    ASSERT_EQ(read(child_reads.get(), &token, 1), 1);

    std::string after;
    ASSERT_TRUE(files::ReadFileToString(status_path, &after));
    std::optional<uint64_t> vm_size_after = StatusFieldKb(after, "VmSize");
    ASSERT_TRUE(vm_size_after.has_value()) << after;
    EXPECT_GE(*vm_size_after, *vm_size_before + mapping_kb);
  });
  child_reads.reset();
  child_writes.reset();

  char token = 0;
  ASSERT_EQ(read(parent_reads.get(), &token, 1), 1);
  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kPages * page_size, PROT_READ | PROT_WRITE,
                                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_TRUE(mapping.is_ok());
  ASSERT_EQ(write(parent_writes.get(), &token, 1), 1);
  EXPECT_TRUE(helper.WaitForChildren());
}

// /proc/self/status, statm and stat must stay well-formed and consistent while other threads map,
// split and unmap memory.
TEST(ProcfsMemoryStatsTest, MemoryStatsStayConsistentWhileMappingsChange) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  constexpr size_t kAnchorPages = 256;
  constexpr size_t kChurnPages = 8;
  constexpr int kChurnThreads = 2;
  constexpr int kReads = 100;

  // This mapping stays in place for the whole test, so every read must account for it.
  auto anchor =
      test_helper::ScopedMMap::MMap(nullptr, kAnchorPages * page_size, PROT_READ | PROT_WRITE,
                                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_TRUE(anchor.is_ok());
  memset(anchor.value().mapping(), 1, kAnchorPages * page_size);
  const uint64_t anchor_kb = kAnchorPages * page_size / 1024;

  std::atomic<bool> stop = false;
  std::atomic<int> churn_failures = 0;
  std::vector<std::thread> churn_threads;
  churn_threads.reserve(kChurnThreads);
  for (int i = 0; i < kChurnThreads; ++i) {
    churn_threads.emplace_back([&stop, &churn_failures, page_size] {
      const size_t size = kChurnPages * page_size;
      while (!stop.load()) {
        void* addr =
            mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (addr == MAP_FAILED) {
          churn_failures++;
          continue;
        }
        memset(addr, 2, size);
        // Changing the protection of one page splits the mapping.
        if (mprotect(addr, page_size, PROT_READ) != 0) {
          churn_failures++;
        }
        if (munmap(addr, size) != 0) {
          churn_failures++;
        }
      }
    });
  }
  auto stop_churn = fit::defer([&] {
    stop = true;
    for (std::thread& thread : churn_threads) {
      thread.join();
    }
  });

  for (int i = 0; i < kReads; ++i) {
    std::string status;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/status", &status));
    std::optional<uint64_t> vm_size = StatusFieldKb(status, "VmSize");
    std::optional<uint64_t> vm_rss = StatusFieldKb(status, "VmRSS");
    ASSERT_TRUE(vm_size.has_value() && vm_rss.has_value()) << status;
    EXPECT_GE(*vm_size, anchor_kb);
    EXPECT_LE(*vm_rss, *vm_size);
    EXPECT_THAT(status, ContainsRegex("\nUid:\t[0-9]+\t[0-9]+\t[0-9]+\t[0-9]+\n"));
    EXPECT_THAT(status, ContainsRegex("\nGid:\t[0-9]+\t[0-9]+\t[0-9]+\t[0-9]+\n"));
    EXPECT_THAT(status, ContainsRegex("\nGroups:\t[0-9 ]*\n"));

    std::string statm;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/statm", &statm));
    char* end = nullptr;
    const uint64_t size_pages = strtoull(statm.c_str(), &end, 10);
    ASSERT_NE(end, statm.c_str()) << statm;
    const char* resident_start = end;
    const uint64_t resident_pages = strtoull(resident_start, &end, 10);
    ASSERT_NE(end, resident_start) << statm;
    EXPECT_GE(size_pages, kAnchorPages);
    EXPECT_LE(resident_pages, size_pages);

    std::string stat;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/stat", &stat));
    // vsize and rss are fields 23 and 24. The fields after the command name start at field 3.
    const size_t comm_end = stat.rfind(')');
    ASSERT_NE(comm_end, std::string::npos) << stat;
    std::istringstream fields(stat.substr(comm_end + 1));
    std::string field;
    std::optional<uint64_t> vsize;
    std::optional<uint64_t> rss_pages;
    for (int n = 3; n <= 24 && fields >> field; ++n) {
      if (n == 23) {
        vsize = ParseUint64(field);
      } else if (n == 24) {
        rss_pages = ParseUint64(field);
      }
    }
    ASSERT_TRUE(vsize.has_value() && rss_pages.has_value()) << stat;
    EXPECT_GE(*vsize, kAnchorPages * page_size) << stat;
    EXPECT_LE(*rss_pages * page_size, *vsize) << stat;
  }

  stop_churn.call();
  EXPECT_EQ(churn_failures.load(), 0);
}

void ExpectMappingClean(const test_helper::MemoryMappingExt& entry, std::string_view label) {
  EXPECT_EQ(entry.pss_dirty, 0u) << label;
  EXPECT_EQ(entry.private_dirty, 0u) << label;
  EXPECT_EQ(entry.shared_dirty, 0u) << label;
  EXPECT_EQ(entry.anonymous, 0u) << label;
  EXPECT_EQ(entry.private_clean + entry.shared_clean, entry.rss) << label;
}

TEST_F(ProcTestBase, SmapsPrivateAnonAndForkCowAccounting) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t page_kb = page_size / 1024;
  constexpr size_t kPages = 4;
  const size_t map_size = kPages * page_size;

  // Surround with PROT_NONE guard pages so neighboring anonymous VMAs cannot merge with `buf`.
  auto guarded = test_helper::ScopedMMap::MMapAnon(map_size + (2 * page_size), PROT_NONE);
  ASSERT_THAT(guarded, SyscallResultIsOk());
  auto* buf = guarded->at<uint8_t>(page_size);
  ASSERT_THAT(mprotect(buf, map_size, PROT_READ | PROT_WRITE), SyscallSucceeds());
  std::memset(buf, 0x41, map_size);

  auto parent_entry = FindMemoryMappingExt(buf);
  ASSERT_TRUE(parent_entry.has_value());
  EXPECT_EQ(parent_entry->rss, kPages * page_kb);
  EXPECT_EQ(parent_entry->pss, kPages * page_kb);
  EXPECT_EQ(parent_entry->pss_dirty, kPages * page_kb);
  EXPECT_EQ(parent_entry->private_dirty, kPages * page_kb);
  EXPECT_EQ(parent_entry->shared_dirty, 0u);
  EXPECT_EQ(parent_entry->private_clean, 0u);
  EXPECT_EQ(parent_entry->shared_clean, 0u);
  EXPECT_EQ(parent_entry->referenced, kPages * page_kb);
  EXPECT_EQ(parent_entry->anonymous, kPages * page_kb);

  // Fork and verify `/proc/self/smaps` before touching any pages (exercising lazy-mapping
  // materialization on Starnix), then modify 1 of the 4 pages in the child while the parent
  // remains alive: 1 page becomes Private_Dirty and 3 pages remain CoW-shared (Shared_Dirty) with
  // PSS = 1p + 3p / 2.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    auto pre_touch = FindMemoryMappingExt(buf);
    ASSERT_TRUE(pre_touch.has_value());
    EXPECT_EQ(pre_touch->rss, kPages * page_kb);
    EXPECT_EQ(pre_touch->private_dirty, 0u);
    EXPECT_EQ(pre_touch->shared_dirty, kPages * page_kb);
    EXPECT_EQ(pre_touch->pss, (kPages * page_kb) / 2);
    EXPECT_EQ(pre_touch->pss_dirty, pre_touch->pss);
    EXPECT_EQ(pre_touch->anonymous, kPages * page_kb);

    uint8_t sum = 0;
    const volatile uint8_t* vbuf = buf;
    for (size_t i = 0; i < kPages; ++i) {
      sum += vbuf[i * page_size];
    }
    (void)sum;
    buf[0] = 0x5A;

    auto child_entry = FindMemoryMappingExt(buf);
    ASSERT_TRUE(child_entry.has_value());
    EXPECT_EQ(child_entry->rss, kPages * page_kb);
    EXPECT_EQ(child_entry->private_dirty, page_kb);
    EXPECT_EQ(child_entry->shared_dirty, 3 * page_kb);
    EXPECT_EQ(child_entry->private_clean, 0u);
    EXPECT_EQ(child_entry->shared_clean, 0u);
    EXPECT_EQ(child_entry->pss, page_kb + ((3 * page_kb) / 2));
    EXPECT_EQ(child_entry->pss_dirty, child_entry->pss);
    EXPECT_EQ(child_entry->anonymous, kPages * page_kb);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTestBase, SmapsSharedAnonAndMlockPssAccounting) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t page_kb = page_size / 1024;
  constexpr size_t kPages = 4;
  const size_t map_size = kPages * page_size;

  auto shared = test_helper::ScopedMMap::MMapAnon(map_size, PROT_READ | PROT_WRITE, MAP_SHARED);
  ASSERT_THAT(shared, SyscallResultIsOk());
  std::memset(shared->mapping(), 0x33, map_size);

  const uintptr_t addr = shared->address();
  auto unshared = FindMemoryMappingExt(addr);
  ASSERT_TRUE(unshared.has_value());
  EXPECT_EQ(unshared->rss, kPages * page_kb);
  EXPECT_EQ(unshared->pss, kPages * page_kb);
  EXPECT_EQ(unshared->pss_dirty, kPages * page_kb);
  EXPECT_EQ(unshared->private_dirty, kPages * page_kb);
  EXPECT_EQ(unshared->shared_dirty, 0u);
  EXPECT_EQ(unshared->anonymous, 0u);

#if defined(__SANITIZE_ADDRESS__) || defined(__SANITIZE_THREAD__)
#define PROCFS_TEST_MLOCK_STUBBED_BY_SANITIZER 1
#elifdef __has_feature
#if __has_feature(address_sanitizer) || __has_feature(hwaddress_sanitizer) || \
    __has_feature(memory_sanitizer) || __has_feature(thread_sanitizer)
#define PROCFS_TEST_MLOCK_STUBBED_BY_SANITIZER 1
#endif
#endif

#ifdef PROCFS_TEST_MLOCK_STUBBED_BY_SANITIZER
#undef PROCFS_TEST_MLOCK_STUBBED_BY_SANITIZER
  // Sanitizer runtimes on host stub out mlock() because page locking is incompatible with their
  // virtual memory management. Skip only the mlock()/Locked checks here so host sanitizer builds
  // retain coverage for the rest of procfs_test.
  GTEST_SKIP() << "Sanitizer runtimes stub out mlock()";
#else
  // Lock while still unshared to verify single-process shadow-pin discounting (share_count 2 -> 1).
  ASSERT_THAT(mlock(shared->mapping(), map_size), SyscallSucceeds());
  auto locked_unshared = FindMemoryMappingExt(addr);
  ASSERT_TRUE(locked_unshared.has_value());
  EXPECT_EQ(locked_unshared->rss, kPages * page_kb);
  EXPECT_EQ(locked_unshared->pss, kPages * page_kb);
  EXPECT_EQ(locked_unshared->pss_dirty, kPages * page_kb);
  EXPECT_EQ(locked_unshared->private_dirty, kPages * page_kb);
  EXPECT_EQ(locked_unshared->shared_dirty, 0u);
  EXPECT_EQ(locked_unshared->anonymous, 0u);
  EXPECT_EQ(locked_unshared->locked, kPages * page_kb);

  auto [signal_ready, wait_ready] = test_helper::MakeRendezvous();
  auto [release_child, wait_release] = test_helper::MakeRendezvous();
  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess(
      [&, child_ready = std::move(signal_ready), child_hold = std::move(wait_release)] mutable {
        wait_ready = {};
        release_child = {};
        auto* bytes = static_cast<volatile uint8_t*>(shared->mapping());
        for (size_t i = 0; i < kPages; ++i) {
          EXPECT_EQ(bytes[i * page_size], 0x33);
        }
        child_ready.poke();
        child_hold.hold();
      });
  signal_ready = {};
  wait_release = {};
  wait_ready.hold();

  auto two_proc = FindMemoryMappingExt(addr);
  ASSERT_TRUE(two_proc.has_value());
  EXPECT_EQ(two_proc->rss, kPages * page_kb);
  EXPECT_EQ(two_proc->pss, (kPages * page_kb) / 2);
  EXPECT_EQ(two_proc->pss_dirty, (kPages * page_kb) / 2);
  EXPECT_EQ(two_proc->shared_dirty, kPages * page_kb);
  EXPECT_EQ(two_proc->private_dirty, 0u);
  EXPECT_EQ(two_proc->anonymous, 0u);
  EXPECT_EQ(two_proc->locked, (kPages * page_kb) / 2);

  release_child.poke();
  EXPECT_TRUE(helper.WaitForChildren());
#endif
}

TEST_F(ProcTestBase, SmapsMemfdAndAshmemAccounting) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t page_kb = page_size / 1024;

  // Verify MAP_SHARED memfd and ashmem report dirty shmem with Anonymous == 0, while MAP_PRIVATE
  // ashmem starts zero-filled and reports private anonymous dirty memory.
  fbl::unique_fd mfd(test_helper::MemFdCreate("smaps_shared_memfd", 0));
  ASSERT_TRUE(mfd.is_valid()) << strerror(errno);
  ASSERT_THAT(ftruncate(mfd.get(), static_cast<off_t>(2 * page_size)), SyscallSucceeds());
  auto mfd_map = test_helper::ScopedMMap::MMap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE,
                                               MAP_SHARED, mfd.get(), 0);
  ASSERT_THAT(mfd_map, SyscallResultIsOk());
  mfd_map->as<uint8_t>()[0] = 0x11;
  mfd_map->as<uint8_t>()[page_size] = 0x22;
  auto mfd_entry = FindMemoryMappingExt(mfd_map->address());
  ASSERT_TRUE(mfd_entry.has_value());
  EXPECT_EQ(mfd_entry->rss, 2 * page_kb);
  EXPECT_EQ(mfd_entry->pss, 2 * page_kb);
  EXPECT_EQ(mfd_entry->pss_dirty, 2 * page_kb);
  EXPECT_EQ(mfd_entry->private_dirty, 2 * page_kb);
  EXPECT_EQ(mfd_entry->anonymous, 0u);

  if (test_helper::IsStarnix()) {
    ASSERT_THAT(access("/dev/ashmem", F_OK), SyscallSucceeds());
  }
  if (access("/dev/ashmem", F_OK) == 0) {
    fbl::unique_fd ashmem(open("/dev/ashmem", O_RDWR));
    ASSERT_TRUE(ashmem.is_valid()) << strerror(errno);
    ASSERT_THAT(ioctl(ashmem.get(), ASHMEM_SET_SIZE, 2 * page_size), SyscallSucceeds());
    auto ash_shared = test_helper::ScopedMMap::MMap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE,
                                                    MAP_SHARED, ashmem.get(), 0);
    ASSERT_THAT(ash_shared, SyscallResultIsOk());
    ash_shared->as<uint8_t>()[0] = 0x31;
    ash_shared->as<uint8_t>()[page_size] = 0x32;

    auto ash_shared_entry = FindMemoryMappingExt(ash_shared->address());
    ASSERT_TRUE(ash_shared_entry.has_value());
    EXPECT_EQ(ash_shared_entry->rss, 2 * page_kb);
    EXPECT_EQ(ash_shared_entry->pss_dirty, ash_shared_entry->pss);
    EXPECT_EQ(ash_shared_entry->private_dirty, 2 * page_kb);
    EXPECT_EQ(ash_shared_entry->anonymous, 0u);

    auto ash_priv = test_helper::ScopedMMap::MMap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE,
                                                  MAP_PRIVATE, ashmem.get(), 0);
    ASSERT_THAT(ash_priv, SyscallResultIsOk());
    auto* ash_priv_bytes = ash_priv->as<volatile uint8_t>();
    EXPECT_EQ(ash_priv_bytes[0], 0u);
    EXPECT_EQ(ash_priv_bytes[page_size], 0u);
    ash_priv_bytes[0] = 0x41;
    ash_priv_bytes[page_size] = 0x42;

    auto ash_priv_entry = FindMemoryMappingExt(ash_priv->address());
    ASSERT_TRUE(ash_priv_entry.has_value());
    EXPECT_EQ(ash_priv_entry->rss, 2 * page_kb);
    EXPECT_EQ(ash_priv_entry->pss, 2 * page_kb);
    EXPECT_EQ(ash_priv_entry->pss_dirty, 2 * page_kb);
    EXPECT_EQ(ash_priv_entry->private_dirty, 2 * page_kb);
    EXPECT_EQ(ash_priv_entry->anonymous, 2 * page_kb);
  }
}

TEST_F(ProcTestBase, SmapsPrivateFileCowAccounting) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t page_kb = page_size / 1024;

  // Intentionally covers the pager-backed private file CoW path: on Starnix `/proc/self/exe` is
  // served from a pager-backed package blob (`PAGER_BACKED`), so Zircon reports only CoW-modified
  // pages in `committed_bytes` before and after fork (including when `mprotect(PROT_READ)` precedes
  // fork). Non-pager writable private file forks are a known limitation tracked in
  // https://fxbug.dev/322874967; if this test binary is ever served from a non-pager filesystem on
  // Starnix, the post-fork assertions below will fail for that reason.
  fbl::unique_fd exe_fd(open((proc_path() + "/self/exe").c_str(), O_RDONLY));
  ASSERT_TRUE(exe_fd.is_valid()) << strerror(errno);
  auto priv_map = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                                MAP_PRIVATE, exe_fd.get(), 0);
  ASSERT_THAT(priv_map, SyscallResultIsOk());
  auto* priv_byte = priv_map->as<volatile uint8_t>();
  const uint8_t orig = *priv_byte;
  *priv_byte = static_cast<uint8_t>(orig ^ 0xffu);

  auto pre_fork = FindMemoryMappingExt(priv_map->address());
  ASSERT_TRUE(pre_fork.has_value());
  EXPECT_EQ(pre_fork->rss, page_kb);
  EXPECT_EQ(pre_fork->pss, page_kb);
  EXPECT_EQ(pre_fork->pss_dirty, pre_fork->pss);
  EXPECT_EQ(pre_fork->private_dirty, page_kb);
  EXPECT_EQ(pre_fork->shared_dirty, 0u);
  EXPECT_EQ(pre_fork->anonymous, page_kb);

  // Fork while writable (CoW clone) and while read-only (shared CoW VMO across address spaces).
  for (bool make_ro : {false, true}) {
    if (make_ro) {
      ASSERT_THAT(mprotect(priv_map->mapping(), page_size, PROT_READ), SyscallSucceeds());
    }
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      auto child_entry = FindMemoryMappingExt(priv_map->address());
      ASSERT_TRUE(child_entry.has_value());
      EXPECT_EQ(child_entry->rss, page_kb);
      EXPECT_EQ(child_entry->pss, page_kb / 2);
      EXPECT_EQ(child_entry->pss_dirty, child_entry->pss);
      EXPECT_EQ(child_entry->shared_dirty, page_kb);
      EXPECT_EQ(child_entry->private_dirty, 0u);
      EXPECT_EQ(child_entry->anonymous, page_kb);
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }
}

TEST_F(ProcTestBase, SmapsElfTextAndVdsoAccounting) {
  // Fault in `[vdso]` and `[vvar]` so they have resident pages to verify in `/proc/self/smaps`.
  struct timespec ts = {};
  ASSERT_THAT(clock_gettime(CLOCK_MONOTONIC, &ts), SyscallSucceeds());
  fbl::unique_fd exe_fd(open((proc_path() + "/self/exe").c_str(), O_RDONLY));
  ASSERT_TRUE(exe_fd.is_valid()) << strerror(errno);
  // Flush freshly built test binary pages to disk so Linux host runs report `.text` as clean.
  (void)fsync(exe_fd.get());
  struct statfs sfs = {};
  ASSERT_THAT(fstatfs(exe_fd.get(), &sfs), SyscallSucceeds());
  const bool exe_is_tmpfs = static_cast<uint64_t>(sfs.f_type) == TMPFS_MAGIC;
  ASSERT_FALSE(test_helper::IsStarnix() && exe_is_tmpfs);

  std::string self_smaps;
  ASSERT_TRUE(files::ReadFileToString(proc_path() + "/self/smaps", &self_smaps));
  auto all_entries = test_helper::parse_memory_mappings_ext(self_smaps);
  ASSERT_TRUE(all_entries.has_value());

  const auto text_addr = reinterpret_cast<uintptr_t>(&ExpectMappingClean);
  const test_helper::MemoryMappingExt* text_entry = nullptr;
  bool found_vdso = false;
  for (const auto& entry : *all_entries) {
    if (entry.start <= text_addr && text_addr < entry.end) {
      text_entry = &entry;
    }
    if (entry.pathname == "[vdso]") {
      found_vdso = true;
      EXPECT_GT(entry.rss, 0u) << entry.pathname;
      ExpectMappingClean(entry, entry.pathname);
    } else if (entry.pathname == "[vvar]") {
      ExpectMappingClean(entry, entry.pathname);
    }
  }
  ASSERT_NE(text_entry, nullptr);
  EXPECT_GT(text_entry->rss, 0u);
  if (!exe_is_tmpfs) {
    ExpectMappingClean(*text_entry, "readonly ELF .text");
  }
  ASSERT_TRUE(found_vdso);
}

TEST_F(ProcTest, DeviceTreeSymlinkMatchesSysfs) {
  if (access("/sys/firmware/devicetree/base", F_OK) == 0) {
    struct stat st{};
    ASSERT_THAT(fstatat(AT_FDCWD, "/proc/device-tree", &st, AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds());
    EXPECT_TRUE(S_ISLNK(st.st_mode));
  } else {
    struct stat st{};
    EXPECT_THAT(fstatat(AT_FDCWD, "/proc/device-tree", &st, AT_SYMLINK_NOFOLLOW),
                SyscallFailsWithErrno(ENOENT));
  }
}

TEST_F(ProcfsTest, ReadOnlyDirWriteAccessReturnsEacces) {
  if (!test_helper::IsStarnix() &&
      (!test_helper::HasCapability(CAP_SETUID) || !test_helper::HasCapability(CAP_SETGID))) {
    GTEST_SKIP() << "Requires CAP_SETUID and CAP_SETGID.";
  }

  constexpr uid_t kUnprivilegedUid = 1001;
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivilegedUid, kUnprivilegedUid));
    for (const char* suffix : {"self/task", "self/fdinfo"}) {
      const std::string path = fxl::StringPrintf("%s/%s", proc_path().c_str(), suffix);
      SCOPED_TRACE(path);
      EXPECT_THAT(access(path.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

fit::result<int> WriteProcFile(const std::string& path, std::string_view value) {
  fbl::unique_fd fd(open(path.c_str(), O_WRONLY));
  if (!fd.is_valid()) {
    return fit::error(errno);
  }
  ssize_t written = HANDLE_EINTR(write(fd.get(), value.data(), value.size()));
  if (written < 0) {
    return fit::error(errno);
  }
  if (written != static_cast<ssize_t>(value.size())) {
    return fit::error(EIO);
  }
  return fit::ok();
}

TEST_F(ProcTaskDirTest, OomScoreAdjSharedAcrossThreadsAndInheritedOnFork) {
  const std::string proc_root = proc_path();
  const std::string self_score_path = proc_root + "/self/oom_score_adj";
  const std::string self_adj_path = proc_root + "/self/oom_adj";

  std::string initial_contents;
  ASSERT_TRUE(files::ReadFileToString(self_score_path, &initial_contents));
  int initial_score = std::atoi(initial_contents.c_str());
  if (initial_score >= 998 && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Initial oom_score_adj too high to pick distinct raised scores <= 1000: "
                 << initial_score;
  }
  ASSERT_LT(initial_score, 998) << "Unexpected initial oom_score_adj: " << initial_score;
  int raised_score = initial_score < 850 ? std::max(initial_score, 0) + 100 : initial_score + 1;
  int worker_score = initial_score < 850 ? raised_score + 50 : initial_score + 2;

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([proc_root, self_score_path, self_adj_path, raised_score,
                             worker_score] {
    ASSERT_THAT(WriteProcFile(self_score_path, std::to_string(raised_score)), SyscallResultIsOk());

    std::thread worker([&] {
      const pid_t worker_tid = static_cast<pid_t>(syscall(SYS_gettid));
      const std::string worker_task_score_path =
          fxl::StringPrintf("%s/self/task/%d/oom_score_adj", proc_root.c_str(), worker_tid);

      std::string seen;
      ASSERT_TRUE(files::ReadFileToString(self_score_path, &seen));
      EXPECT_EQ(seen, std::to_string(raised_score) + "\n");

      std::string seen_task;
      ASSERT_TRUE(files::ReadFileToString(worker_task_score_path, &seen_task));
      EXPECT_EQ(seen_task, std::to_string(raised_score) + "\n");

      ASSERT_THAT(WriteProcFile(worker_task_score_path, std::to_string(worker_score)),
                  SyscallResultIsOk());
    });
    worker.join();

    std::string after_worker;
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &after_worker));
    EXPECT_EQ(after_worker, std::to_string(worker_score) + "\n");

    std::string after_worker_adj;
    ASSERT_TRUE(files::ReadFileToString(self_adj_path, &after_worker_adj));
    const int expected_adj = std::min((worker_score * 17) / 1000, 15);
    EXPECT_EQ(after_worker_adj, std::to_string(expected_adj) + "\n");

    test_helper::ForkHelper child_helper;
    child_helper.RunInForkedProcess([&] {
      std::string inherited;
      ASSERT_TRUE(files::ReadFileToString(self_score_path, &inherited));
      EXPECT_EQ(inherited, std::to_string(worker_score) + "\n");
    });
    ASSERT_TRUE(child_helper.WaitForChildren());

    EXPECT_THAT(WriteProcFile(self_score_path, "-1001"), SyscallResultIsErrno(EINVAL));
    EXPECT_THAT(WriteProcFile(self_score_path, "1001"), SyscallResultIsErrno(EINVAL));
    EXPECT_THAT(WriteProcFile(self_adj_path, "-18"), SyscallResultIsErrno(EINVAL));
    EXPECT_THAT(WriteProcFile(self_adj_path, "16"), SyscallResultIsErrno(EINVAL));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, OomScoreAdjUnprivilegedLoweringAndLegacyOomAdj) {
  const std::string self_score_path = proc_path() + "/self/oom_score_adj";
  const std::string self_adj_path = proc_path() + "/self/oom_adj";

  std::string initial_contents;
  ASSERT_TRUE(files::ReadFileToString(self_score_path, &initial_contents));
  int initial_score = std::atoi(initial_contents.c_str());
  if (initial_score > 470 && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Initial oom_score_adj too high for unprivileged raise/lower test: "
                 << initial_score;
  }
  ASSERT_LE(initial_score, 470) << "Unexpected initial oom_score_adj: " << initial_score;

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([self_score_path, self_adj_path, initial_score] {
    if (test_helper::HasCapability(CAP_SYS_RESOURCE)) {
      test_helper::DropAllCapabilities();
    }

    // Without CAP_SYS_RESOURCE, a process that raises its own oom_score_adj may lower it back
    // down to the prior score (at or above oom_score_adj_min).
    ASSERT_THAT(WriteProcFile(self_score_path, "500"), SyscallResultIsOk());
    ASSERT_THAT(WriteProcFile(self_score_path, "800"), SyscallResultIsOk());
    ASSERT_THAT(WriteProcFile(self_score_path, "500"), SyscallResultIsOk());
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "500\n");

    // Legacy /proc/self/oom_adj compares against current oom_score_adj (500): 8 scales to
    // 470 < 500 and must be rejected with EACCES even when 470 >= oom_score_adj_min.
    EXPECT_THAT(WriteProcFile(self_adj_path, "8"), SyscallResultIsErrno(EACCES));

    ASSERT_THAT(WriteProcFile(self_score_path, std::to_string(initial_score)), SyscallResultIsOk());
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, std::to_string(initial_score) + "\n");
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, OomScoreAdjMinFloorAndCapSysResource) {
  if (!test_helper::HasCapability(CAP_SYS_RESOURCE) && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Requires CAP_SYS_RESOURCE to establish oom_score_adj_min floor.";
  }

  const std::string self_score_path = proc_path() + "/self/oom_score_adj";
  const std::string self_adj_path = proc_path() + "/self/oom_adj";

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([self_score_path, self_adj_path] {
    // Verify legacy oom_adj scaling while privileged.
    ASSERT_THAT(WriteProcFile(self_adj_path, "-17"), SyscallResultIsOk());
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "-1000\n");

    ASSERT_THAT(WriteProcFile(self_adj_path, "15"), SyscallResultIsOk());
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "1000\n");

    // Establish privileged floor oom_score_adj = oom_score_adj_min = 200, then drop capabilities.
    ASSERT_THAT(WriteProcFile(self_score_path, "200"), SyscallResultIsOk());
    test_helper::DropAllCapabilities();

    // Unprivileged writes may raise 200 -> 500 -> 800 and lower back to 500 via oom_score_adj.
    ASSERT_THAT(WriteProcFile(self_score_path, "500"), SyscallResultIsOk());
    ASSERT_THAT(WriteProcFile(self_score_path, "800"), SyscallResultIsOk());
    ASSERT_THAT(WriteProcFile(self_score_path, "500"), SyscallResultIsOk());
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "500\n");

    // Legacy oom_adj compares against current oom_score_adj (500): 8 scales to 470 < 500 -> EACCES.
    EXPECT_THAT(WriteProcFile(self_adj_path, "8"), SyscallResultIsErrno(EACCES));

    // Forked child inherits both oom_score_adj (500) and oom_score_adj_min (200).
    test_helper::ForkHelper grandchild_helper;
    grandchild_helper.RunInForkedProcess([self_score_path] {
      std::string inherited;
      ASSERT_TRUE(files::ReadFileToString(self_score_path, &inherited));
      EXPECT_EQ(inherited, "500\n");
      ASSERT_THAT(WriteProcFile(self_score_path, "200"), SyscallResultIsOk());
      EXPECT_THAT(WriteProcFile(self_score_path, "199"), SyscallResultIsErrno(EACCES));
    });
    ASSERT_TRUE(grandchild_helper.WaitForChildren());

    // Lowering to the exact floor (200) succeeds; lowering below the floor (0) fails with EACCES.
    ASSERT_THAT(WriteProcFile(self_score_path, "200"), SyscallResultIsOk());
    EXPECT_THAT(WriteProcFile(self_score_path, "0"), SyscallResultIsErrno(EACCES));
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "200\n");
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Legacy /proc/self/oom_adj writes never modify oom_score_adj_min:
  // (1) Lowering via oom_adj (-17 -> -1000) does not lower a 0 floor established via oom_score_adj.
  helper.RunInForkedProcess([self_score_path, self_adj_path] {
    ASSERT_THAT(WriteProcFile(self_score_path, "0"), SyscallResultIsOk());
    ASSERT_THAT(WriteProcFile(self_adj_path, "-17"), SyscallResultIsOk());
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "-1000\n");

    test_helper::DropAllCapabilities();
    EXPECT_THAT(WriteProcFile(self_score_path, "-500"), SyscallResultIsErrno(EACCES));
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "-1000\n");
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // (2) Raising via oom_adj (0) does not raise a -1000 floor established via oom_score_adj:
  // after dropping capabilities, oom_adj (-17 < current 0) fails with EACCES while
  // oom_score_adj (-1000 >= floor -1000) succeeds.
  helper.RunInForkedProcess([self_score_path, self_adj_path] {
    ASSERT_THAT(WriteProcFile(self_score_path, "-1000"), SyscallResultIsOk());
    ASSERT_THAT(WriteProcFile(self_adj_path, "0"), SyscallResultIsOk());
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "0\n");

    test_helper::DropAllCapabilities();
    EXPECT_THAT(WriteProcFile(self_adj_path, "-17"), SyscallResultIsErrno(EACCES));
    ASSERT_THAT(WriteProcFile(self_score_path, "-1000"), SyscallResultIsOk());
    ASSERT_TRUE(files::ReadFileToString(self_score_path, &contents));
    EXPECT_EQ(contents, "-1000\n");
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcfsTest, FdInfoFileRequiresPtraceReadAccess) {
  if (!test_helper::IsStarnix() &&
      (!test_helper::HasCapability(CAP_SETUID) || !test_helper::HasCapability(CAP_SETGID) ||
       !test_helper::HasCapability(CAP_SYS_PTRACE))) {
    GTEST_SKIP() << "Requires CAP_SETUID, CAP_SETGID, and CAP_SYS_PTRACE.";
  }

  constexpr uid_t kTargetUid = 1000;
  constexpr uid_t kOtherUid = 1001;

  test_helper::ScopedPipe target_pipe;
  ASSERT_TRUE(target_pipe.ReadSide().is_valid());
  const int target_fd = target_pipe.ReadSide().get();

  test_helper::Rendezvous target_ready = test_helper::MakeRendezvous();
  test_helper::Rendezvous make_nondumpable = test_helper::MakeRendezvous();
  test_helper::Rendezvous target_nondumpable = test_helper::MakeRendezvous();
  test_helper::Rendezvous target_exit = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t target_pid = helper.RunInForkedProcess([&] {
    target_ready.holder = {};
    make_nondumpable.poker = {};
    target_nondumpable.holder = {};
    target_exit.poker = {};

    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kTargetUid, kTargetUid));
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 1), SyscallSucceeds());
    target_ready.poker.poke();

    make_nondumpable.holder.hold();
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 0), SyscallSucceeds());
    const std::string self_fdinfo_file =
        fxl::StringPrintf("%s/self/fdinfo/%d", proc_path().c_str(), target_fd);
    EXPECT_THAT(fbl::unique_fd(open(self_fdinfo_file.c_str(), O_RDONLY)).get(), SyscallSucceeds());
    target_nondumpable.poker.poke();

    target_exit.holder.hold();
  });
  ASSERT_GT(target_pid, 0);
  target_ready.poker = {};
  make_nondumpable.holder = {};
  target_nondumpable.poker = {};
  target_exit.holder = {};

  target_ready.holder.hold();
  ASSERT_FALSE(HasFailure());

  const std::string fdinfo_dir = fxl::StringPrintf("%s/%d/fdinfo", proc_path().c_str(), target_pid);
  const std::string fdinfo_file = fxl::StringPrintf("%s/%d", fdinfo_dir.c_str(), target_fd);

  // Prime the dentry cache with a privileged stat before unprivileged checks.
  struct stat st{};
  ASSERT_THAT(stat(fdinfo_file.c_str(), &st), SyscallSucceeds());

  auto run_check = [&](uid_t uid, fit::function<void()> action, bool keep_caps = false) {
    test_helper::ForkHelper check_helper;
    check_helper.OnlyWaitForForkedChildren();
    check_helper.RunInForkedProcess([&] {
      ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(uid, uid, keep_caps));
      action();
    });
    ASSERT_TRUE(check_helper.WaitForChildren());
  };

  // Different UID without CAP_SYS_PTRACE is denied on both fdinfo dir and file.
  ASSERT_NO_FATAL_FAILURE(run_check(kOtherUid, [&] {
    EXPECT_THAT(fbl::unique_fd(open(fdinfo_dir.c_str(), O_RDONLY | O_DIRECTORY)).get(),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(fbl::unique_fd(open(fdinfo_file.c_str(), O_RDONLY)).get(),
                SyscallFailsWithErrno(EACCES));
  }));

  // Different UID with CAP_SYS_PTRACE can open and read the fdinfo file.
  ASSERT_NO_FATAL_FAILURE(run_check(
      kOtherUid,
      [&] {
        test_helper::SetCapabilityEffective(CAP_SYS_PTRACE);

        std::string contents;
        ASSERT_TRUE(files::ReadFileToString(fdinfo_file, &contents)) << strerror(errno);
        EXPECT_THAT(contents, testing::HasSubstr("pos:\t0\n"));
      },
      /*keep_caps=*/true));

  // Same UID can read a dumpable target's fdinfo file.
  ASSERT_NO_FATAL_FAILURE(run_check(kTargetUid, [&] {
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(fdinfo_file, &contents)) << strerror(errno);
    EXPECT_THAT(contents, testing::HasSubstr("pos:\t0\n"));
  }));

  // Once the target becomes non-dumpable, a different same-UID process without CAP_SYS_PTRACE
  // cannot open its fdinfo file.
  make_nondumpable.poker.poke();
  target_nondumpable.holder.hold();
  ASSERT_FALSE(HasFailure());
  ASSERT_NO_FATAL_FAILURE(run_check(kTargetUid, [&] {
    EXPECT_THAT(fbl::unique_fd(open(fdinfo_file.c_str(), O_RDONLY)).get(),
                SyscallFailsWithErrno(EACCES));
  }));

  target_exit.poker.poke();
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcfsTest, PtraceCheckedNodesRejectChmod) {
  const pid_t pid = getpid();
  for (const char* entry : {"environ", "auxv", "maps", "smaps", "smaps_rollup", "mem", "pagemap"}) {
    const std::string path = fxl::StringPrintf("%s/%d/%s", proc_path().c_str(), pid, entry);
    SCOPED_TRACE(path);

    struct stat before{};
    ASSERT_THAT(stat(path.c_str(), &before), SyscallSucceeds());

    fbl::unique_fd fd(open(path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    for (mode_t mode : {static_cast<mode_t>(0555), static_cast<mode_t>(before.st_mode & 0777u)}) {
      SCOPED_TRACE(fxl::StringPrintf("mode=0%o", mode));

      EXPECT_THAT(chmod(path.c_str(), mode), SyscallFailsWithErrno(EPERM));
      struct stat after_chmod{};
      ASSERT_THAT(stat(path.c_str(), &after_chmod), SyscallSucceeds());
      EXPECT_EQ(after_chmod.st_mode, before.st_mode);

      EXPECT_THAT(fchmod(fd.get(), mode), SyscallFailsWithErrno(EPERM));
      struct stat after_fchmod{};
      ASSERT_THAT(fstat(fd.get(), &after_fchmod), SyscallSucceeds());
      EXPECT_EQ(after_fchmod.st_mode, before.st_mode);
    }

    // Non-mode updates (`chown`/`fchown` and `utimensat`/`futimens`) must remain permitted.
    EXPECT_THAT(chown(path.c_str(), before.st_uid, before.st_gid), SyscallSucceeds());
    EXPECT_THAT(fchown(fd.get(), before.st_uid, before.st_gid), SyscallSucceeds());

    const struct timespec utimens_times[2] = {
        {.tv_sec = 12345, .tv_nsec = 0},
        {.tv_sec = 67890, .tv_nsec = 0},
    };
    EXPECT_THAT(utimensat(AT_FDCWD, path.c_str(), utimens_times, 0), SyscallSucceeds());
    struct stat after_utimens{};
    ASSERT_THAT(stat(path.c_str(), &after_utimens), SyscallSucceeds());
    EXPECT_EQ(after_utimens.st_atim.tv_sec, 12345);
    EXPECT_EQ(after_utimens.st_mtim.tv_sec, 67890);

    const struct timespec futimens_times[2] = {
        {.tv_sec = 23456, .tv_nsec = 0},
        {.tv_sec = 78901, .tv_nsec = 0},
    };
    EXPECT_THAT(futimens(fd.get(), futimens_times), SyscallSucceeds());
    struct stat after_futimens{};
    ASSERT_THAT(fstat(fd.get(), &after_futimens), SyscallSucceeds());
    EXPECT_EQ(after_futimens.st_atim.tv_sec, 23456);
    EXPECT_EQ(after_futimens.st_mtim.tv_sec, 78901);

    const struct timespec restore_times[2] = {before.st_atim, before.st_mtim};
    EXPECT_THAT(futimens(fd.get(), restore_times), SyscallSucceeds());

    if (std::string_view(entry) == "mem") {
      fbl::unique_fd mem_fd(open(path.c_str(), O_RDWR | O_TRUNC));
      ASSERT_TRUE(mem_fd.is_valid()) << strerror(errno);
      EXPECT_THAT(ftruncate(mem_fd.get(), 0), SyscallSucceeds());
      EXPECT_THAT(truncate(path.c_str(), 0), SyscallSucceeds());
    }
  }
}

class GuardPageBuffer {
 public:
  static fit::result<int, GuardPageBuffer> Create() {
    const int64_t raw_page_size = sysconf(_SC_PAGESIZE);
    if (raw_page_size <= 0) {
      return fit::error(errno ? errno : EINVAL);
    }
    const size_t page_size = static_cast<size_t>(raw_page_size);
    auto mapping = test_helper::ScopedMMap::MMapAnon(2 * page_size);
    if (mapping.is_error()) {
      return mapping.take_error();
    }
    if (mprotect(mapping->at<char>(page_size), page_size, PROT_NONE) != 0) {
      return fit::error(errno);
    }
    return fit::ok(GuardPageBuffer(page_size, std::move(*mapping)));
  }

  size_t page_size() const { return page_size_; }
  size_t total_size() const { return 2 * page_size_; }
  char* data() const { return mapping_.as<char>(); }
  char* guard() const { return mapping_.at<char>(page_size_); }
  char* at(size_t offset) const { return mapping_.at<char>(offset); }

  void ClearPage0() const { std::memset(data(), 0, page_size_); }

 private:
  GuardPageBuffer(size_t page_size, test_helper::ScopedMMap mapping)
      : page_size_(page_size), mapping_(std::move(mapping)) {}

  size_t page_size_;
  test_helper::ScopedMMap mapping_;
};

TEST_F(ProcTaskDirTest, CommWriteRespectsGuardPage) {
  const std::string comm_path = proc_path() + "/self/comm";
  auto buf_or = GuardPageBuffer::Create();
  ASSERT_TRUE(buf_or.is_ok()) << strerror(buf_or.error_value());
  GuardPageBuffer buf = std::move(*buf_or);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    fbl::unique_fd fd(open(comm_path.c_str(), O_WRONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    // Control short write.
    constexpr std::string_view kShort = "shortcomm";
    ASSERT_THAT(write(fd.get(), kShort.data(), kShort.size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kShort.size())));
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(comm_path, &contents));
    EXPECT_EQ(contents, "shortcomm\n");

    // Oversized write starting at page 0 must not fault on the trailing PROT_NONE guard page.
    constexpr std::string_view kGuard = "guardcomm";
    buf.ClearPage0();
    std::memcpy(buf.data(), kGuard.data(), kGuard.size());
    ASSERT_THAT(write(fd.get(), buf.data(), buf.total_size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(buf.total_size())));
    ASSERT_TRUE(files::ReadFileToString(comm_path, &contents));
    EXPECT_EQ(contents, "guardcomm\n");

    // Exact 15-byte payload placed immediately before the PROT_NONE guard page, ending exactly at
    // the end of the 2-page mapping.
    constexpr std::string_view kExactMax = "0123456789abcde";
    static_assert(kExactMax.size() == 15);
    char* boundary = buf.at(buf.page_size() - kExactMax.size());
    const size_t boundary_len = buf.page_size() + kExactMax.size();
    std::memcpy(boundary, kExactMax.data(), kExactMax.size());
    ASSERT_THAT(write(fd.get(), boundary, boundary_len),
                SyscallSucceedsWithValue(static_cast<ssize_t>(boundary_len)));
    ASSERT_TRUE(files::ReadFileToString(comm_path, &contents));
    EXPECT_EQ(contents, "0123456789abcde\n");

    // Starting 14 bytes before the guard page forces the 15-byte copy onto `PROT_NONE`.
    constexpr size_t kCommShort = kExactMax.size() - 1;
    EXPECT_THAT(write(fd.get(), buf.at(buf.page_size() - kCommShort), buf.page_size() + kCommShort),
                SyscallFailsWithErrno(EFAULT));

    // Zero-length write against the PROT_NONE page does not fault and clears comm.
    ASSERT_THAT(write(fd.get(), buf.guard(), 0), SyscallSucceedsWithValue(0));
    ASSERT_TRUE(files::ReadFileToString(comm_path, &contents));
    EXPECT_EQ(contents, "\n");
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, TimerslackNsWriteRespectsGuardPage) {
  const std::string timerslack_path = proc_path() + "/self/timerslack_ns";
  fbl::unique_fd probe_fd(open(timerslack_path.c_str(), O_RDWR));
  if (!probe_fd.is_valid()) {
    if (errno == EROFS && !test_helper::IsStarnix()) {
      GTEST_SKIP() << "/proc is not writable, skipping";
    }
    FAIL() << "Failed to open " << timerslack_path << ": " << strerror(errno);
  }
  probe_fd.reset();

  std::string initial;
  ASSERT_TRUE(files::ReadFileToString(timerslack_path, &initial));
  const std::string target = (initial == "123456\n") ? "654321\n" : "123456\n";
  const std::string boundary_target = (target == "123456\n") ? "234567\n" : "123456\n";

  auto buf_or = GuardPageBuffer::Create();
  ASSERT_TRUE(buf_or.is_ok()) << strerror(buf_or.error_value());
  GuardPageBuffer buf = std::move(*buf_or);
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    constexpr size_t kMaxTimerslackWriteBytes = 66;
    fbl::unique_fd fd(open(timerslack_path.c_str(), O_WRONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    buf.ClearPage0();
    std::memcpy(buf.data(), target.data(), target.size());
    ASSERT_THAT(write(fd.get(), buf.data(), buf.total_size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(buf.total_size())));
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(timerslack_path, &contents));
    EXPECT_EQ(contents, target);

    // Exact 66-byte window placed immediately before the guard page, ending at the mapping end.
    buf.ClearPage0();
    char* boundary = buf.at(buf.page_size() - kMaxTimerslackWriteBytes);
    const size_t boundary_len = buf.page_size() + kMaxTimerslackWriteBytes;
    strcpy(boundary, boundary_target.data());
    ASSERT_THAT(write(fd.get(), boundary, boundary_len),
                SyscallSucceedsWithValue(static_cast<ssize_t>(boundary_len)));
    ASSERT_TRUE(files::ReadFileToString(timerslack_path, &contents));
    EXPECT_EQ(contents, boundary_target);

    // Starting 65 bytes before the guard page forces the 66-byte copy onto `PROT_NONE`.
    constexpr size_t kTimerslackShort = kMaxTimerslackWriteBytes - 1;
    EXPECT_THAT(write(fd.get(), buf.at(buf.page_size() - kTimerslackShort),
                      buf.page_size() + kTimerslackShort),
                SyscallFailsWithErrno(EFAULT));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, OomAdjWritesRespectGuardPage) {
  const std::string score_adj_path = proc_path() + "/self/oom_score_adj";
  const std::string adj_path = proc_path() + "/self/oom_adj";
  fbl::unique_fd probe_fd(open(score_adj_path.c_str(), O_WRONLY));
  if (!probe_fd.is_valid()) {
    if (errno == EROFS && !test_helper::IsStarnix()) {
      GTEST_SKIP() << "/proc is not writable, skipping";
    }
    FAIL() << "Failed to open " << score_adj_path << ": " << strerror(errno);
  }
  probe_fd.reset();

  std::string initial_score_str;
  ASSERT_TRUE(files::ReadFileToString(score_adj_path, &initial_score_str));
  char* score_end = nullptr;
  errno = 0;
  const int64_t parsed_score = std::strtol(initial_score_str.c_str(), &score_end, 10);
  ASSERT_EQ(errno, 0);
  ASSERT_NE(score_end, initial_score_str.c_str());
  const int initial_score = static_cast<int>(parsed_score);
  const int target_score = std::min(initial_score + 1, 1000);
  const std::string target_score_str = fxl::StringPrintf("%d\n", target_score);
  const int boundary_score = std::min(target_score + 1, 1000);
  const std::string boundary_score_str = fxl::StringPrintf("%d\n", boundary_score);

  // Use the maximum legacy `oom_adj` value (15 -> `oom_score_adj` 1000), which never requires
  // `CAP_SYS_RESOURCE` and round-trips cleanly without integer truncation.
  constexpr std::string_view kTargetAdj = "15\n";

  auto buf_or = GuardPageBuffer::Create();
  ASSERT_TRUE(buf_or.is_ok()) << strerror(buf_or.error_value());
  GuardPageBuffer buf = std::move(*buf_or);
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    constexpr size_t kMaxOomAdjWriteBytes = 12;
    constexpr size_t kOomAdjShort = kMaxOomAdjWriteBytes - 1;
    char* boundary = buf.at(buf.page_size() - kMaxOomAdjWriteBytes);
    const size_t boundary_len = buf.page_size() + kMaxOomAdjWriteBytes;
    char* short_boundary = buf.at(buf.page_size() - kOomAdjShort);
    const size_t short_len = buf.page_size() + kOomAdjShort;

    fbl::unique_fd score_fd(open(score_adj_path.c_str(), O_WRONLY));
    ASSERT_TRUE(score_fd.is_valid()) << strerror(errno);
    buf.ClearPage0();
    std::memcpy(buf.data(), target_score_str.data(), target_score_str.size());
    ASSERT_THAT(write(score_fd.get(), buf.data(), buf.total_size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kMaxOomAdjWriteBytes)));
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(score_adj_path, &contents));
    EXPECT_EQ(contents, target_score_str);

    // Exact 12-byte window before the guard page succeeds; 11 bytes before faults with `EFAULT`.
    buf.ClearPage0();
    strcpy(boundary, boundary_score_str.data());
    ASSERT_THAT(write(score_fd.get(), boundary, boundary_len),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kMaxOomAdjWriteBytes)));
    ASSERT_TRUE(files::ReadFileToString(score_adj_path, &contents));
    EXPECT_EQ(contents, boundary_score_str);
    EXPECT_THAT(write(score_fd.get(), short_boundary, short_len), SyscallFailsWithErrno(EFAULT));

    fbl::unique_fd adj_fd(open(adj_path.c_str(), O_WRONLY));
    ASSERT_TRUE(adj_fd.is_valid()) << strerror(errno);
    buf.ClearPage0();
    std::memcpy(buf.data(), kTargetAdj.data(), kTargetAdj.size());
    ASSERT_THAT(write(adj_fd.get(), buf.data(), buf.total_size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kMaxOomAdjWriteBytes)));
    ASSERT_TRUE(files::ReadFileToString(adj_path, &contents));
    EXPECT_EQ(contents, kTargetAdj);

    buf.ClearPage0();
    std::memcpy(boundary, kTargetAdj.data(), kTargetAdj.size());
    ASSERT_THAT(write(adj_fd.get(), boundary, boundary_len),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kMaxOomAdjWriteBytes)));
    ASSERT_TRUE(files::ReadFileToString(adj_path, &contents));
    EXPECT_EQ(contents, kTargetAdj);
    EXPECT_THAT(write(adj_fd.get(), short_boundary, short_len), SyscallFailsWithErrno(EFAULT));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ProcTaskDirTest, AttrCurrentWriteRespectsGuardPage) {
  const std::string attr_path = proc_path() + "/self/attr/current";
  fbl::unique_fd fd(open(attr_path.c_str(), O_WRONLY));
  if (!fd.is_valid()) {
    if (!test_helper::IsStarnix()) {
      GTEST_SKIP() << attr_path << " is not openable for write: " << strerror(errno);
    }
    FAIL() << "Failed to open " << attr_path << ": " << strerror(errno);
  }
  auto buf_or = GuardPageBuffer::Create();
  ASSERT_TRUE(buf_or.is_ok()) << strerror(buf_or.error_value());
  GuardPageBuffer buf = std::move(*buf_or);
  buf.ClearPage0();

  // Writes larger than one page clamp to `PAGE_SIZE`, so a mapped first page followed by a
  // `PROT_NONE` guard page must never fail with `EFAULT`.
  const ssize_t rc = write(fd.get(), buf.data(), buf.total_size());
  if (rc >= 0) {
    EXPECT_LE(rc, static_cast<ssize_t>(buf.page_size()));
  } else {
    EXPECT_THAT(errno, AnyOf(Eq(EINVAL), Eq(EACCES))) << strerror(errno);
  }

  // Starting one byte into page 0 forces the one-page copy to touch the guard page (`EFAULT`).
  EXPECT_THAT(write(fd.get(), buf.at(1), buf.page_size()), SyscallFailsWithErrno(EFAULT));
}

template <typename Predicate>
std::string PollSelfStatusUntil(Predicate&& pred,
                                std::chrono::milliseconds timeout = std::chrono::seconds(5)) {
  const auto deadline = std::chrono::steady_clock::now() + timeout;
  std::string status;
  while (true) {
    EXPECT_TRUE(files::ReadFileToString("/proc/self/status", &status));
    if (status.empty() || pred(status) || std::chrono::steady_clock::now() >= deadline) {
      return status;
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(50));
  }
}

TEST(ProcfsMemoryStatsTest, TracedProbesStatusReflectsMappedMemory) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    constexpr size_t kMappingPages = 256;
    const size_t mapping_size = kMappingPages * page_size;
    const uint64_t mapping_kb = mapping_size / 1024;

    // Capture the exact pre-mmap baseline as a Default reader; the subsequent `MAP_POPULATE`
    // mapping expires `cached_stats` so `traced_probes` refreshes live stats via a VMAR walk.
    std::string status_before;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/status", &status_before));
    const std::optional<uint64_t> vm_size_before = StatusFieldKb(status_before, "VmSize");
    const std::optional<uint64_t> vm_rss_before = StatusFieldKb(status_before, "VmRSS");
    const std::optional<uint64_t> rss_anon_before = StatusFieldKb(status_before, "RssAnon");
    const std::optional<uint64_t> rss_file_before = StatusFieldKb(status_before, "RssFile");
    const std::optional<uint64_t> rss_shmem_before = StatusFieldKb(status_before, "RssShmem");
    ASSERT_TRUE(vm_size_before.has_value() && vm_rss_before.has_value() &&
                rss_anon_before.has_value() && rss_file_before.has_value() &&
                rss_shmem_before.has_value())
        << status_before;
    const uint64_t baseline_size_kb = *vm_size_before;

    ASSERT_THAT(prctl(PR_SET_NAME, "traced_probes", 0, 0, 0), SyscallSucceeds());

    auto mapping = test_helper::ScopedMMap::MMapAnon(mapping_size, PROT_READ | PROT_WRITE,
                                                     MAP_PRIVATE | MAP_POPULATE);
    ASSERT_TRUE(mapping.is_ok()) << strerror(mapping.error_value());
    memset(mapping->mapping(), 1, mapping_size);

    constexpr size_t kFilePages = 16;
    const size_t file_size = kFilePages * page_size;
    const uint64_t file_kb = file_size / 1024;
    test_helper::ScopedTempFD temp_file;
    ASSERT_TRUE(temp_file.is_valid());
    std::string zeros(file_size, 'f');
    ASSERT_EQ(write(temp_file.fd(), zeros.data(), file_size), static_cast<ssize_t>(file_size));
    auto file_mapping = test_helper::ScopedMMap::MMap(nullptr, file_size, PROT_READ, MAP_PRIVATE,
                                                      temp_file.fd(), 0);
    ASSERT_TRUE(file_mapping.is_ok()) << strerror(file_mapping.error_value());
    volatile const char* file_bytes = file_mapping->as<volatile const char>();
    for (size_t offset = 0; offset < file_size; offset += page_size) {
      (void)file_bytes[offset];
    }

    // The kernel rate-limits traced_probes VMAR walks across tests in the same kernel, so retry
    // until a budget permit refills rather than flaking on back-to-back runs.
    std::optional<uint64_t> vm_size;
    std::optional<uint64_t> vm_rss;
    std::optional<uint64_t> rss_anon;
    std::optional<uint64_t> rss_file;
    std::optional<uint64_t> rss_shmem;
    const std::string status = PollSelfStatusUntil([&](const std::string& sample) {
      vm_size = StatusFieldKb(sample, "VmSize");
      vm_rss = StatusFieldKb(sample, "VmRSS");
      rss_anon = StatusFieldKb(sample, "RssAnon");
      rss_file = StatusFieldKb(sample, "RssFile");
      rss_shmem = StatusFieldKb(sample, "RssShmem");
      return vm_size.has_value() && vm_rss.has_value() && rss_anon.has_value() &&
             rss_file.has_value() && rss_shmem.has_value() &&
             *vm_rss >= *vm_rss_before + mapping_kb + file_kb &&
             *rss_anon >= *rss_anon_before + mapping_kb &&
             *rss_file + *rss_shmem >= *rss_file_before + *rss_shmem_before + file_kb;
    });
    ASSERT_TRUE(vm_size.has_value() && vm_rss.has_value() && rss_anon.has_value() &&
                rss_file.has_value() && rss_shmem.has_value())
        << status;
    EXPECT_GE(*vm_size, baseline_size_kb + mapping_kb + file_kb) << status;
    EXPECT_GE(*vm_rss, *vm_rss_before + mapping_kb + file_kb) << "before=" << *vm_rss_before << "\n"
                                                              << status;
    EXPECT_GE(*rss_anon, *rss_anon_before + mapping_kb) << "before=" << *rss_anon_before << "\n"
                                                        << status;
    EXPECT_GE(*rss_file + *rss_shmem, *rss_file_before + *rss_shmem_before + file_kb) << status;
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(ProcfsMemoryStatsTest, TracedProbesStatusReflectsMlockOnFaultVmLck) {
#ifndef MLOCK_ONFAULT
  constexpr int kMlockOnFault = 0x01;
#else
  constexpr int kMlockOnFault = MLOCK_ONFAULT;
#endif

  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const size_t lock_size = 4 * page_size;

  // Probe `mlock2(MLOCK_ONFAULT)` in the parent process before `ForkHelper` so `GTEST_SKIP()` is
  // reported directly to GTest instead of exiting `0` (`PASSED`) inside a forked child.
  {
    auto probe = test_helper::ScopedMMap::MMapAnon(lock_size);
    ASSERT_TRUE(probe.is_ok()) << strerror(probe.error_value());
    const int probe_rc =
        static_cast<int>(syscall(SYS_mlock2, probe->mapping(), lock_size, kMlockOnFault));
    const int probe_errno = errno;
    if (probe_rc == 0) {
      ASSERT_THAT(munlock(probe->mapping(), lock_size), SyscallSucceeds());
    }
    probe->Unmap();
    if (probe_rc != 0) {
      if (!test_helper::IsStarnix() && (probe_errno == EPERM || probe_errno == ENOMEM)) {
        GTEST_SKIP() << "mlock2(MLOCK_ONFAULT) failed (RLIMIT_MEMLOCK / privilege): "
                     << strerror(probe_errno);
      }
      FAIL() << "mlock2(MLOCK_ONFAULT) failed: " << strerror(probe_errno);
    }
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([page_size, lock_size] {
    constexpr size_t kMappingPages = 256;
    const size_t mapping_size = kMappingPages * page_size;
    const uint64_t mapping_kb = mapping_size / 1024;
    const uint64_t lock_kb = lock_size / 1024;

    std::string status_before;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/status", &status_before));
    const std::optional<uint64_t> vmlck_before = StatusFieldKb(status_before, "VmLck");
    const std::optional<uint64_t> vm_rss_before = StatusFieldKb(status_before, "VmRSS");
    ASSERT_TRUE(vmlck_before.has_value() && vm_rss_before.has_value()) << status_before;

    ASSERT_THAT(prctl(PR_SET_NAME, "traced_probes", 0, 0, 0), SyscallSucceeds());

    auto anon = test_helper::ScopedMMap::MMapAnon(mapping_size);
    ASSERT_TRUE(anon.is_ok()) << strerror(anon.error_value());
    memset(anon->mapping(), 1, mapping_size);

    auto locked = test_helper::ScopedMMap::MMapAnon(lock_size);
    ASSERT_TRUE(locked.is_ok()) << strerror(locked.error_value());

    ASSERT_THAT(syscall(SYS_mlock2, locked->mapping(), lock_size, kMlockOnFault),
                SyscallSucceeds());
    auto unlock = fit::defer([&] { munlock(locked->mapping(), lock_size); });

    std::optional<uint64_t> vmlck_locked;
    std::optional<uint64_t> vm_rss;
    const std::string status_locked = PollSelfStatusUntil([&](const std::string& sample) {
      vmlck_locked = StatusFieldKb(sample, "VmLck");
      vm_rss = StatusFieldKb(sample, "VmRSS");
      return vmlck_locked.has_value() && vm_rss.has_value() &&
             *vm_rss >= *vm_rss_before + mapping_kb && *vmlck_locked == *vmlck_before + lock_kb;
    });
    ASSERT_TRUE(vmlck_locked.has_value() && vm_rss.has_value()) << status_locked;
    EXPECT_GE(*vm_rss, *vm_rss_before + mapping_kb) << "before=" << *vm_rss_before << "\n"
                                                    << status_locked;
    EXPECT_EQ(*vmlck_locked - *vmlck_before, lock_kb) << status_locked;

    unlock.call();
    std::optional<uint64_t> vmlck_unlocked;
    std::optional<uint64_t> vm_rss_unlocked;
    const std::string status_unlocked = PollSelfStatusUntil([&](const std::string& sample) {
      vmlck_unlocked = StatusFieldKb(sample, "VmLck");
      vm_rss_unlocked = StatusFieldKb(sample, "VmRSS");
      return vmlck_unlocked.has_value() && vm_rss_unlocked.has_value() &&
             *vmlck_unlocked == *vmlck_before && *vm_rss_unlocked >= *vm_rss_before + mapping_kb;
    });
    ASSERT_TRUE(vmlck_unlocked.has_value() && vm_rss_unlocked.has_value()) << status_unlocked;
    EXPECT_EQ(*vmlck_unlocked, *vmlck_before) << status_unlocked;
    EXPECT_GE(*vm_rss_unlocked, *vm_rss_before + mapping_kb) << "before=" << *vm_rss_before << "\n"
                                                             << status_unlocked;
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
}  // namespace
