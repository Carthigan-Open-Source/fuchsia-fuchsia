// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/syslog/cpp/macros.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include <string>
#include <vector>

#include <perftest/perftest.h>

namespace {

// Creates a contiguous region of `num_mappings` distinct page-sized VMAs by
// alternating PROT_READ | PROT_WRITE and PROT_READ permissions on odd pages so
// adjacent mappings are not merged into one mapping.
uint8_t* CreateSplitMappings(int num_mappings, int map_flags, size_t page_size) {
  const size_t total_size = static_cast<size_t>(num_mappings) * page_size;
  void* addr = mmap(nullptr, total_size, PROT_READ | PROT_WRITE, map_flags | MAP_ANONYMOUS, -1, 0);
  FX_CHECK(addr != MAP_FAILED);
  uint8_t* base = static_cast<uint8_t*>(addr);
  for (int i = 1; i < num_mappings; i += 2) {
    FX_CHECK(mprotect(base + static_cast<size_t>(i) * page_size, page_size, PROT_READ) == 0);
  }
  return base;
}

// Measure the time taken by madvise(MADV_DONTNEED) across `num_mappings` VMAs.
bool MadviseDontNeedTest(perftest::RepeatState* state, int num_mappings) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const size_t total_size = static_cast<size_t>(num_mappings) * page_size;
  uint8_t* base = CreateSplitMappings(num_mappings, MAP_SHARED, page_size);

  while (state->KeepRunning()) {
    FX_CHECK(madvise(base, total_size, MADV_DONTNEED) == 0);
  }

  FX_CHECK(munmap(base, total_size) == 0);
  return true;
}

// Measure the time taken by msync(MS_ASYNC) across `num_mappings` VMAs.
bool MsyncAsyncTest(perftest::RepeatState* state, int num_mappings) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const size_t total_size = static_cast<size_t>(num_mappings) * page_size;
  uint8_t* base = CreateSplitMappings(num_mappings, MAP_PRIVATE, page_size);

  while (state->KeepRunning()) {
    FX_CHECK(msync(base, total_size, MS_ASYNC) == 0);
  }

  FX_CHECK(munmap(base, total_size) == 0);
  return true;
}

void ReadProcFile(const char* path) {
  char buf[4096];
  int fd = open(path, O_RDONLY);
  FX_CHECK(fd >= 0);
  ssize_t n = read(fd, buf, sizeof(buf));
  FX_CHECK(n > 0);
  FX_CHECK(close(fd) == 0);
}

void WaitForChild(pid_t pid) {
  int status = 0;
  FX_CHECK(waitpid(pid, &status, 0) == pid);
  FX_CHECK(WIFEXITED(status));
  FX_CHECK(WEXITSTATUS(status) == 0);
}

void RunForkedChild(int child_ready[2], int parent_done[2]) {
  char byte = 1;
  if (write(child_ready[1], &byte, 1) != 1) {
    _exit(1);
  }
  // Close unused pipe ends after signaling ready so the syscalls stay outside
  // the timed `fork` step while allowing `read()` to observe EOF if the parent
  // aborts.
  if (close(child_ready[0]) != 0 || close(parent_done[1]) != 0) {
    _exit(1);
  }
  if (read(parent_done[0], &byte, 1) != 1) {
    _exit(1);
  }
}

// Measure /proc/self/statm reads in a process with more mappings than fit in Starnix's pinned
// MapInfoCache buffer (~3,400 entries at the default 512 KiB of cached_zx_map_info_bytes).
// In the current Starnix implementation, statm self-reads skip the memory stats cache, so each
// read walks the Zircon VMAR (ZX_INFO_VMAR_MAPS) and, once the buffer overflows, falls back to a
// heap buffer that takes extra walks.
bool ProcSelfStatmTest(perftest::RepeatState* state, int num_mappings) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const size_t total_size = static_cast<size_t>(num_mappings) * page_size;
  uint8_t* base = CreateSplitMappings(num_mappings, MAP_PRIVATE, page_size);

  while (state->KeepRunning()) {
    ReadProcFile("/proc/self/statm");
  }

  FX_CHECK(munmap(base, total_size) == 0);
  return true;
}

// Measure reading /proc/<child>/status right after fork() for a large (>= 1 GiB) address space
// with `num_mappings` VMAs, after the parent has read its own /proc/self/status.
bool ProcChildStatusAfterForkTest(perftest::RepeatState* state, int num_mappings) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  const size_t total_size = static_cast<size_t>(num_mappings) * page_size;
  uint8_t* base = CreateSplitMappings(num_mappings, MAP_PRIVATE, page_size);

  constexpr size_t kOneGiB = 1ULL << 30;
  void* reserve = mmap(nullptr, kOneGiB, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  FX_CHECK(reserve != MAP_FAILED);

  int child_ready[2];
  int parent_done[2];
  FX_CHECK(pipe(child_ready) == 0);
  FX_CHECK(pipe(parent_done) == 0);

  state->DeclareStep("setup_ignore");
  state->DeclareStep("fork");
  state->DeclareStep("read_child_status");
  state->DeclareStep("wait");

  while (state->KeepRunning()) {
    // In the current Starnix implementation, this keeps the parent's memory stats cache warm
    // across long runs. It is outside the timed steps.
    ReadProcFile("/proc/self/status");

    state->NextStep();
    pid_t pid = fork();
    FX_CHECK(pid >= 0);
    if (pid == 0) {
      RunForkedChild(child_ready, parent_done);
      _exit(0);
    }

    char byte = 0;
    FX_CHECK(read(child_ready[0], &byte, 1) == 1);

    state->NextStep();
    std::string path = "/proc/" + std::to_string(pid) + "/status";
    ReadProcFile(path.c_str());

    state->NextStep();
    FX_CHECK(write(parent_done[1], &byte, 1) == 1);
    WaitForChild(pid);
  }

  FX_CHECK(close(child_ready[0]) == 0);
  FX_CHECK(close(child_ready[1]) == 0);
  FX_CHECK(close(parent_done[0]) == 0);
  FX_CHECK(close(parent_done[1]) == 0);
  FX_CHECK(munmap(reserve, kOneGiB) == 0);
  FX_CHECK(munmap(base, total_size) == 0);
  return true;
}

// Measure fork() with `num_files` distinct memfd VMOs, each mapped once read-only and once
// private-writable but never written. The fds are closed after mmap(). In the current Starnix
// implementation this keeps FdTable::fork() cheap, so MemoryManager::snapshot_of() dominates.
bool CloneWithDistinctFileMappingsTest(perftest::RepeatState* state, int num_files) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  std::vector<void*> file_maps;
  file_maps.reserve(static_cast<size_t>(num_files) * 2);

  for (int i = 0; i < num_files; ++i) {
    int fd = static_cast<int>(syscall(SYS_memfd_create, "bench_file", MFD_CLOEXEC));
    FX_CHECK(fd >= 0);
    FX_CHECK(ftruncate(fd, static_cast<off_t>(page_size * 2)) == 0);

    void* ro = mmap(nullptr, page_size, PROT_READ, MAP_PRIVATE, fd, 0);
    FX_CHECK(ro != MAP_FAILED);
    file_maps.push_back(ro);

    void* rw_lazy = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, page_size);
    FX_CHECK(rw_lazy != MAP_FAILED);
    file_maps.push_back(rw_lazy);

    FX_CHECK(close(fd) == 0);
  }

  constexpr int kAnonMappings = 64;
  uint8_t* anon_base = CreateSplitMappings(kAnonMappings, MAP_PRIVATE, page_size);

  int child_ready[2];
  int parent_done[2];
  FX_CHECK(pipe(child_ready) == 0);
  FX_CHECK(pipe(parent_done) == 0);

  state->DeclareStep("fork");
  state->DeclareStep("wait");

  while (state->KeepRunning()) {
    pid_t pid = fork();
    FX_CHECK(pid >= 0);
    if (pid == 0) {
      RunForkedChild(child_ready, parent_done);
      _exit(0);
    }

    char byte = 0;
    FX_CHECK(read(child_ready[0], &byte, 1) == 1);

    state->NextStep();
    FX_CHECK(write(parent_done[1], &byte, 1) == 1);
    WaitForChild(pid);
  }

  FX_CHECK(close(child_ready[0]) == 0);
  FX_CHECK(close(child_ready[1]) == 0);
  FX_CHECK(close(parent_done[0]) == 0);
  FX_CHECK(close(parent_done[1]) == 0);
  FX_CHECK(munmap(anon_base, static_cast<size_t>(kAnonMappings) * page_size) == 0);
  for (void* p : file_maps) {
    FX_CHECK(munmap(p, page_size) == 0);
  }
  return true;
}

void RegisterTests() {
  for (int num_mappings : {64, 512, 4096}) {
    std::string madvise_name = "MadviseDontNeed/" + std::to_string(num_mappings) + "mappings";
    perftest::RegisterTest(madvise_name.c_str(), MadviseDontNeedTest, num_mappings);

    std::string msync_name = "MsyncAsync/" + std::to_string(num_mappings) + "mappings";
    perftest::RegisterTest(msync_name.c_str(), MsyncAsyncTest, num_mappings);
  }

  perftest::RegisterTest("ProcSelfStatm/5000mappings", ProcSelfStatmTest, 5000);
  perftest::RegisterTest("ProcChildStatusAfterFork/5000mappings", ProcChildStatusAfterForkTest,
                         5000);
  perftest::RegisterTest("CloneWithDistinctFileMappings/256", CloneWithDistinctFileMappingsTest,
                         256);
}
PERFTEST_CTOR(RegisterTests)

}  // namespace
