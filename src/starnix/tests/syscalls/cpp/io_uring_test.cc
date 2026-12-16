// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <grp.h>
#include <lib/fit/defer.h>
#include <sys/fsuid.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cstring>
#include <latch>
#include <limits>
#include <string>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/io_uring.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/io_uring_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

using io_uring_helper::io_uring_enter;
using io_uring_helper::io_uring_register;
using io_uring_helper::io_uring_setup;

// TODO(b/444216805): Re-enable once debian 12 fix is implemented.
TEST(IoUringTest, IoUringReadWrite) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "Test fails on debian 12 Linux, skipping.";
  }
  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd.fd() >= 0);

  auto io_uring_res = io_uring_helper::IoUring::Create(2);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());
  const auto& params = ring->params();

  // Write to the file
  char write_data[] = "hello";
  struct iovec write_iov = {.iov_base = write_data, .iov_len = sizeof(write_data)};
  ring->SubmitSqe([&temp_fd, &write_iov](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_WRITEV;
    sqe->fd = temp_fd.fd();
    sqe->addr = (uint64_t)&write_iov;
    sqe->len = 1;
    sqe->off = 0;
    sqe->user_data = 1;
  });

  // Read from the file
  char read_data[sizeof(write_data)];
  struct iovec read_iov = {.iov_base = read_data, .iov_len = sizeof(read_data)};
  ring->SubmitSqe([&temp_fd, &read_iov](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_READV;
    sqe->fd = temp_fd.fd();
    sqe->addr = (uint64_t)&read_iov;
    sqe->len = 1;
    sqe->off = 0;
    sqe->user_data = 2;
  });

  // Submit and wait for both operations
  ASSERT_EQ(io_uring_enter(ring->fd(), 2, 2, IORING_ENTER_GETEVENTS, nullptr), 2);

  // Process completions
  uint32_t head = ring->cq_head_ptr()->load(std::memory_order_acquire);
  ASSERT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire) - head, 2U);

  bool write_done = false;
  bool read_done = false;
  for (int i = 0; i < 2; i++) {
    io_uring_cqe* cqe = &ring->cqes()[head & (params.cq_entries - 1)];
    if (cqe->user_data == 1) {
      ASSERT_EQ(cqe->res, static_cast<ssize_t>(sizeof(write_data)));
      write_done = true;
    } else if (cqe->user_data == 2) {
      ASSERT_EQ(cqe->res, static_cast<ssize_t>(sizeof(read_data)));
      read_done = true;
    }
    head++;
  }
  ASSERT_TRUE(write_done);
  ASSERT_TRUE(read_done);
  ring->cq_head_ptr()->store(head, std::memory_order_release);

  // Verify
  ASSERT_STREQ(write_data, read_data);
}

TEST(IoUringTest, IoUringSetupCoopTaskrun) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 19)) {
    GTEST_SKIP() << "Skip test for unsupported feature";
  }
  struct io_uring_params params = {};
  params.flags = IORING_SETUP_COOP_TASKRUN;
  fbl::unique_fd fd(io_uring_setup(1, &params));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
}

TEST(IoUringTest, IoUringSetupSingleIssuer) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 0)) {
    GTEST_SKIP() << "Skip test for unsupported feature";
  }
  struct io_uring_params params = {};
  params.flags = IORING_SETUP_SINGLE_ISSUER;
  fbl::unique_fd fd(io_uring_setup(1, &params));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
}

TEST(IoUringTest, IoUringSetupDeferTaskrun) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 1)) {
    GTEST_SKIP() << "Skip test for unsupported feature";
  }
  struct io_uring_params params = {};
  params.flags = IORING_SETUP_DEFER_TASKRUN;
  fbl::unique_fd fd(io_uring_setup(1, &params));
  ASSERT_FALSE(fd.is_valid());
  ASSERT_EQ(EINVAL, errno);

  params.flags = IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN;
  fd = fbl::unique_fd(io_uring_setup(1, &params));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
}

TEST(IoUringTest, RegisterBuffersEmptyError) {
  struct io_uring_params params = {};
  fbl::unique_fd ring_fd(io_uring_setup(1, &params));
  ASSERT_TRUE(ring_fd.is_valid()) << "io_uring_setup failed: " << strerror(errno);

  int ret = io_uring_register(ring_fd.get(), IORING_REGISTER_BUFFERS, nullptr, 0);
  EXPECT_EQ(ret, -1);
  EXPECT_EQ(errno, EFAULT);

  struct iovec iov = {};
  ret = io_uring_register(ring_fd.get(), IORING_REGISTER_BUFFERS, &iov, 0);
  EXPECT_EQ(ret, -1);
  EXPECT_EQ(errno, EINVAL);
}

TEST(IoUringTest, RingMappingOmitsMayExec) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 16)) {
    // Prior to Linux 6.16, anonymous-inode mappings such as `io_uring` rings reported `me` in
    // `proc_pid_smaps(5)`. Starnix never maps ring memory executable and matches Linux 6.16+.
    GTEST_SKIP() << "io_uring ring mappings report `me` prior to Linux 6.16.";
  }
  struct io_uring_params params = {};
  fbl::unique_fd ring_fd(io_uring_setup(1, &params));
  if (!ring_fd.is_valid() && (errno == EPERM || errno == ENOSYS)) {
    GTEST_SKIP() << "io_uring_setup unavailable: " << strerror(errno);
  }
  ASSERT_TRUE(ring_fd.is_valid()) << "io_uring_setup failed: " << strerror(errno);

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto ring_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, ring_fd.get(), IORING_OFF_SQ_RING));

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
  auto mapping =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(ring_map.mapping()), smaps);
  ASSERT_NE(mapping, std::nullopt);
  EXPECT_FALSE(mapping->ContainsFlag("me"));

  EXPECT_THAT(mprotect(ring_map.mapping(), page_size, PROT_READ | PROT_EXEC),
              SyscallFailsWithErrno(EACCES));
}

// With io_uring_disabled set to 1, only members of io_uring_group (or tasks with CAP_SYS_ADMIN)
// can create io_uring instances. Membership is determined by the filesystem GID and the
// supplementary groups, not by the effective GID.
TEST(IoUringTest, IoUringGroupChecksFsGid) {
  if (getuid() != 0 || !test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running as root, skipping.";
  }
  constexpr char kDisabledPath[] = "/proc/sys/kernel/io_uring_disabled";
  constexpr char kGroupPath[] = "/proc/sys/kernel/io_uring_group";
  std::string old_disabled;
  std::string old_group;
  if (!files::ReadFileToString(kDisabledPath, &old_disabled) ||
      !files::ReadFileToString(kGroupPath, &old_group)) {
    GTEST_SKIP() << "io_uring_disabled and io_uring_group are not supported, skipping.";
  }
  auto restore = fit::defer([&] {
    EXPECT_TRUE(files::WriteFile(kDisabledPath, old_disabled));
    EXPECT_TRUE(files::WriteFile(kGroupPath, old_group));
  });

  constexpr uid_t kUid = 65532;
  constexpr gid_t kIoUringGid = 65532;
  constexpr gid_t kOtherGid = 65531;
  if (!files::WriteFile(kGroupPath, std::to_string(kIoUringGid))) {
    GTEST_SKIP() << "Cannot write io_uring_group, skipping.";
  }
  ASSERT_TRUE(files::WriteFile(kDisabledPath, "1"));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kIoUringGid, kOtherGid, kOtherGid), SyscallSucceeds());
    ASSERT_EQ(setfsgid(kIoUringGid), static_cast<int>(kOtherGid));
    ASSERT_THAT(setresuid(kUid, kUid, kUid), SyscallSucceeds());
    ASSERT_FALSE(test_helper::HasSysAdmin());

    struct io_uring_params params = {};
    fbl::unique_fd fd(io_uring_setup(1, &params));
    EXPECT_TRUE(fd.is_valid()) << strerror(errno);
  });
  ASSERT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kOtherGid, kIoUringGid, kIoUringGid), SyscallSucceeds());
    ASSERT_EQ(setfsgid(kOtherGid), static_cast<int>(kIoUringGid));
    ASSERT_THAT(setresuid(kUid, kUid, kUid), SyscallSucceeds());
    ASSERT_FALSE(test_helper::HasSysAdmin());

    struct io_uring_params params = {};
    EXPECT_THAT(io_uring_setup(1, &params), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

struct RingRegionSizes {
  size_t ring_pages_len;
  size_t sqes_pages_len;
};

RingRegionSizes GetRingRegionSizes(const io_uring_params& params, size_t page_size) {
  const size_t sq_len = params.sq_off.array + params.sq_entries * sizeof(__u32);
  const size_t cq_len = params.cq_off.cqes + params.cq_entries * sizeof(io_uring_cqe);
  return {
      .ring_pages_len = ((std::max(sq_len, cq_len) + page_size - 1) / page_size) * page_size,
      .sqes_pages_len =
          ((params.sq_entries * sizeof(io_uring_sqe) + page_size - 1) / page_size) * page_size,
  };
}

TEST(IoUringTest, MmapOversizedLengthFails) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  struct io_uring_params params = {};
  fbl::unique_fd ring_fd(io_uring_setup(1, &params));
  ASSERT_TRUE(ring_fd.is_valid()) << strerror(errno);

  const auto sizes = GetRingRegionSizes(params, page_size);

  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, sizes.ring_pages_len + page_size,
                                            PROT_READ | PROT_WRITE, MAP_SHARED, ring_fd.get(),
                                            IORING_OFF_SQ_RING),
              SyscallResultIsErrno(ENOMEM));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, sizes.ring_pages_len + page_size,
                                            PROT_READ | PROT_WRITE, MAP_SHARED, ring_fd.get(),
                                            IORING_OFF_CQ_RING),
              SyscallResultIsErrno(ENOMEM));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, sizes.sqes_pages_len + page_size,
                                            PROT_READ | PROT_WRITE, MAP_SHARED, ring_fd.get(),
                                            IORING_OFF_SQES),
              SyscallResultIsErrno(ENOMEM));
}

TEST(IoUringTest, MremapCannotExpandRingMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  struct io_uring_params params = {};
  fbl::unique_fd ring_fd(io_uring_setup(1, &params));
  ASSERT_TRUE(ring_fd.is_valid()) << strerror(errno);

  const auto sizes = GetRingRegionSizes(params, page_size);

  auto ring_map =
      test_helper::ScopedMMap::MMap(nullptr, sizes.ring_pages_len, PROT_READ | PROT_WRITE,
                                    MAP_SHARED, ring_fd.get(), IORING_OFF_SQ_RING);
  ASSERT_THAT(ring_map, SyscallResultIsOk());
  EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(ring_map->mapping(), sizes.ring_pages_len,
                                                sizes.ring_pages_len + page_size, MREMAP_MAYMOVE)),
              SyscallFailsWithErrno(EFAULT));

  auto sqes_map =
      test_helper::ScopedMMap::MMap(nullptr, sizes.sqes_pages_len, PROT_READ | PROT_WRITE,
                                    MAP_SHARED, ring_fd.get(), IORING_OFF_SQES);
  ASSERT_THAT(sqes_map, SyscallResultIsOk());
  EXPECT_THAT(reinterpret_cast<intptr_t>(mremap(sqes_map->mapping(), sizes.sqes_pages_len,
                                                sizes.sqes_pages_len + page_size, MREMAP_MAYMOVE)),
              SyscallFailsWithErrno(EFAULT));
}

TEST(IoUringTest, EnterZeroToSubmitDoesNotConsumeSqe) {
  auto io_uring_res = io_uring_helper::IoUring::Create(4);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());

  ring->SubmitSqe([](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_NOP;
    sqe->user_data = 42;
  });

  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/0, 0, 0, nullptr),
              SyscallSucceedsWithValue(0));
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 0U);

  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/1, 1, IORING_ENTER_GETEVENTS, nullptr),
              SyscallSucceedsWithValue(1));
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 1U);
  EXPECT_EQ(ring->cqes()[0].user_data, 42U);
}

void RunConcurrentEnters(int ring_fd, uint32_t num_threads, int per_thread_submit, int min_complete,
                         int flags, uint32_t wait_cqes = 0) {
  std::latch start_latch(num_threads);
  std::latch entered_latch(num_threads + 1);
  std::latch finish_latch(1);
  std::atomic<uint32_t> total_submitted{0};
  std::atomic<int> enter_errno{0};
  std::vector<std::thread> threads;
  threads.reserve(num_threads);
  auto cleanup_threads = fit::defer([&] {
    finish_latch.count_down();
    for (auto& thread : threads) {
      if (thread.joinable()) {
        thread.join();
      }
    }
  });
  for (uint32_t t = 0; t < num_threads; ++t) {
    threads.emplace_back([&] {
      start_latch.arrive_and_wait();
      int ret = io_uring_enter(ring_fd, per_thread_submit, min_complete, flags, nullptr);
      if (ret < 0) {
        int expected = 0;
        enter_errno.compare_exchange_strong(expected, errno, std::memory_order_relaxed);
      } else {
        EXPECT_EQ(ret, per_thread_submit);
        total_submitted.fetch_add(static_cast<uint32_t>(ret), std::memory_order_relaxed);
      }
      entered_latch.arrive_and_wait();
      finish_latch.wait();
    });
  }
  entered_latch.arrive_and_wait();

  int err = enter_errno.load(std::memory_order_relaxed);
  if (err == 0 && wait_cqes > 0) {
    // Keep submitting worker threads alive until all in-flight operations complete so Linux
    // does not cancel queued `io-wq` requests with `-ECANCELED` on thread exit.
    EXPECT_THAT(io_uring_enter(ring_fd, 0, wait_cqes, IORING_ENTER_GETEVENTS, nullptr),
                SyscallSucceeds());
  }
  cleanup_threads.call();

  ASSERT_EQ(err, 0) << "io_uring_enter failed: " << strerror(err);
  EXPECT_EQ(total_submitted.load(std::memory_order_relaxed),
            num_threads * static_cast<uint32_t>(per_thread_submit));
}

TEST(IoUringTest, ConcurrentIoUringEnter) {
  constexpr uint32_t kNumEntries = 64;
  constexpr uint32_t kNumThreads = 8;
  constexpr uint32_t kPerThreadSubmit = kNumEntries / kNumThreads;
  constexpr uint32_t kNumRounds = 4;

  auto io_uring_res = io_uring_helper::IoUring::Create(kNumEntries);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());
  const auto& params = ring->params();

  for (uint32_t round = 0; round < kNumRounds; ++round) {
    const uint64_t base_id = static_cast<uint64_t>(round) * kNumEntries + 1;
    for (uint32_t i = 0; i < kNumEntries; ++i) {
      ring->SubmitSqe([id = base_id + i](io_uring_helper::Sqe* sqe) {
        sqe->opcode = IORING_OP_NOP;
        sqe->user_data = id;
      });
    }

    ASSERT_NO_FATAL_FAILURE(RunConcurrentEnters(ring->fd(), kNumThreads, kPerThreadSubmit, 0, 0));

    uint32_t cq_head = ring->cq_head_ptr()->load(std::memory_order_relaxed);
    uint32_t cq_tail = ring->cq_tail_ptr()->load(std::memory_order_acquire);
    ASSERT_EQ(cq_tail - cq_head, kNumEntries);

    std::vector<uint32_t> seen(kNumEntries, 0);
    for (uint32_t i = 0; i < kNumEntries; ++i) {
      const io_uring_cqe& cqe = ring->cqes()[(cq_head + i) & (params.cq_entries - 1)];
      ASSERT_GE(cqe.user_data, base_id);
      ASSERT_LT(cqe.user_data, base_id + kNumEntries);
      EXPECT_EQ(cqe.res, 0);
      seen[static_cast<size_t>(cqe.user_data - base_id)]++;
    }
    for (uint32_t i = 0; i < kNumEntries; ++i) {
      EXPECT_EQ(seen[i], 1U) << "missing or duplicate CQE for user_data=" << (base_id + i);
    }
    ring->cq_head_ptr()->store(cq_tail, std::memory_order_release);
  }
}

TEST(IoUringTest, ConcurrentIoUringEnterOverflow) {
  constexpr uint32_t kNumEntries = 32;
  constexpr uint32_t kNumThreads = 8;
  constexpr uint32_t kPerThreadSubmit = kNumEntries / kNumThreads;

  io_uring_params setup_params = {};
  setup_params.flags = IORING_SETUP_CQSIZE;
  setup_params.cq_entries = kNumEntries;
  auto io_uring_res = io_uring_helper::IoUring::Create(kNumEntries, setup_params);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());
  const auto& params = ring->params();
  ASSERT_EQ(params.sq_entries, kNumEntries);
  ASSERT_EQ(params.cq_entries, kNumEntries);

  auto run_concurrent_wave = [&](uint64_t base_id) {
    for (uint32_t i = 0; i < kNumEntries; ++i) {
      ring->SubmitSqe([id = base_id + i](io_uring_helper::Sqe* sqe) {
        sqe->opcode = IORING_OP_NOP;
        sqe->user_data = id;
      });
    }
    ASSERT_NO_FATAL_FAILURE(RunConcurrentEnters(ring->fd(), kNumThreads, kPerThreadSubmit, 0, 0));
  };

  // Wave 1 fills the CQ exactly to capacity without draining `cq_head`.
  ASSERT_NO_FATAL_FAILURE(run_concurrent_wave(1));
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire) -
                ring->cq_head_ptr()->load(std::memory_order_relaxed),
            kNumEntries);
  EXPECT_EQ(ring->cq_overflow_ptr()->load(std::memory_order_acquire), 0U);

  // Wave 2 submits another concurrent batch while the CQ remains full, racing on overflow updates.
  ASSERT_NO_FATAL_FAILURE(run_concurrent_wave(kNumEntries + 1));
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), kNumEntries);

  std::vector<uint32_t> seen_wave1(kNumEntries, 0);
  for (uint32_t i = 0; i < kNumEntries; ++i) {
    const io_uring_cqe& cqe = ring->cqes()[i];
    ASSERT_GE(cqe.user_data, 1U);
    ASSERT_LE(cqe.user_data, kNumEntries);
    EXPECT_EQ(cqe.res, 0);
    seen_wave1[static_cast<size_t>(cqe.user_data - 1)]++;
  }
  for (uint32_t i = 0; i < kNumEntries; ++i) {
    EXPECT_EQ(seen_wave1[i], 1U) << "missing or corrupted wave 1 CQE for user_data=" << (i + 1);
  }

  if ((params.features & static_cast<uint32_t>(IORING_FEAT_NODROP)) == 0) {
    EXPECT_EQ(ring->cq_overflow_ptr()->load(std::memory_order_acquire), kNumEntries);
  } else {
    ring->cq_head_ptr()->store(kNumEntries, std::memory_order_release);
    ASSERT_THAT(io_uring_enter(ring->fd(), 0, kNumEntries, IORING_ENTER_GETEVENTS, nullptr),
                SyscallSucceeds());
    EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 2 * kNumEntries);
  }
}

TEST(IoUringTest, ConcurrentIoUringEnterRealIo) {
  // Part A: Submit a blocking `IORING_OP_READ` and an unblocking `IORING_OP_WRITE` on a pipe
  // from two concurrent `io_uring_enter(2)` threads. Holding `IoUringStateLock` across
  // `execute()` would deadlock when the reader blocks on the empty pipe.
  {
    int pipe_fds[2] = {-1, -1};
    ASSERT_THAT(pipe(pipe_fds), SyscallSucceeds());
    auto close_pipe = fit::defer([&] {
      close(pipe_fds[0]);
      close(pipe_fds[1]);
    });

    auto io_uring_res = io_uring_helper::IoUring::Create(4);
    ASSERT_THAT(io_uring_res, SyscallResultIsOk());
    auto ring = std::move(io_uring_res.value());

    constexpr char kPayload[] = "concurrent_pipe_io";
    char read_buf[sizeof(kPayload)] = {};

    ring->SubmitSqe([&](io_uring_helper::Sqe* sqe) {
      sqe->opcode = io_uring_helper::kOpRead;
      sqe->fd = pipe_fds[0];
      sqe->addr = reinterpret_cast<uint64_t>(read_buf);
      sqe->len = sizeof(read_buf);
      sqe->off = static_cast<uint64_t>(-1);
      sqe->user_data = 1;
    });
    ring->SubmitSqe([&](io_uring_helper::Sqe* sqe) {
      sqe->opcode = io_uring_helper::kOpWrite;
      sqe->fd = pipe_fds[1];
      sqe->addr = reinterpret_cast<uint64_t>(kPayload);
      sqe->len = sizeof(kPayload);
      sqe->off = static_cast<uint64_t>(-1);
      sqe->user_data = 2;
    });

    ASSERT_NO_FATAL_FAILURE(RunConcurrentEnters(ring->fd(), /*num_threads=*/2,
                                                /*per_thread_submit=*/1, /*min_complete=*/1,
                                                IORING_ENTER_GETEVENTS, /*wait_cqes=*/2));

    uint32_t cq_head = ring->cq_head_ptr()->load(std::memory_order_relaxed);
    uint32_t cq_tail = ring->cq_tail_ptr()->load(std::memory_order_acquire);
    ASSERT_EQ(cq_tail - cq_head, 2U);
    uint32_t mask = ring->params().cq_entries - 1;
    bool saw_read = false;
    bool saw_write = false;
    for (uint32_t i = 0; i < 2; ++i) {
      const io_uring_cqe& cqe = ring->cqes()[(cq_head + i) & mask];
      EXPECT_EQ(cqe.res, static_cast<int32_t>(sizeof(kPayload)));
      if (cqe.user_data == 1) {
        saw_read = true;
      } else if (cqe.user_data == 2) {
        saw_write = true;
      }
    }
    EXPECT_TRUE(saw_read);
    EXPECT_TRUE(saw_write);
    ring->cq_head_ptr()->store(cq_tail, std::memory_order_release);
    EXPECT_EQ(memcmp(read_buf, kPayload, sizeof(kPayload)), 0);
  }

  // Part B: Exercise concurrent `IORING_OP_READ_FIXED` / `IORING_OP_WRITE_FIXED` operations with
  // registered buffers so worker threads re-acquire `IoUringStateLock` inside `execute()`.
  {
    constexpr uint32_t kNumThreads = 4;
    constexpr size_t kChunkSize = 16;
    test_helper::ScopedTempFD temp_fd;
    ASSERT_TRUE(temp_fd.fd() >= 0);

    auto io_uring_res = io_uring_helper::IoUring::Create(16);
    ASSERT_THAT(io_uring_res, SyscallResultIsOk());
    auto ring = std::move(io_uring_res.value());

    char write_bufs[kNumThreads][kChunkSize] = {};
    char read_bufs[kNumThreads][kChunkSize] = {};
    struct iovec reg_iovs[2 * kNumThreads];
    for (uint32_t i = 0; i < kNumThreads; ++i) {
      snprintf(write_bufs[i], kChunkSize, "slot_%u_data", i);
      reg_iovs[i] = {.iov_base = write_bufs[i], .iov_len = kChunkSize};
      reg_iovs[kNumThreads + i] = {.iov_base = read_bufs[i], .iov_len = kChunkSize};
    }
    ASSERT_THAT(io_uring_register(ring->fd(), IORING_REGISTER_BUFFERS, reg_iovs, 2 * kNumThreads),
                SyscallSucceeds());

    for (uint32_t i = 0; i < kNumThreads; ++i) {
      ring->SubmitSqe([&, i](io_uring_helper::Sqe* sqe) {
        sqe->opcode = IORING_OP_WRITE_FIXED;
        sqe->fd = temp_fd.fd();
        sqe->addr = reinterpret_cast<uint64_t>(write_bufs[i]);
        sqe->len = kChunkSize;
        sqe->off = static_cast<uint64_t>(i) * kChunkSize;
        sqe->buf_index = static_cast<uint16_t>(i);
        sqe->user_data = i + 1;
      });
    }

    auto verify_wave_cqes = [&]() {
      uint32_t cq_head = ring->cq_head_ptr()->load(std::memory_order_relaxed);
      uint32_t cq_tail = ring->cq_tail_ptr()->load(std::memory_order_acquire);
      ASSERT_EQ(cq_tail - cq_head, kNumThreads);
      uint32_t mask = ring->params().cq_entries - 1;
      for (uint32_t i = 0; i < kNumThreads; ++i) {
        const io_uring_cqe& cqe = ring->cqes()[(cq_head + i) & mask];
        EXPECT_EQ(cqe.res, static_cast<int32_t>(kChunkSize));
      }
      ring->cq_head_ptr()->store(cq_tail, std::memory_order_release);
    };

    ASSERT_NO_FATAL_FAILURE(RunConcurrentEnters(ring->fd(), kNumThreads, /*per_thread_submit=*/1,
                                                /*min_complete=*/1, IORING_ENTER_GETEVENTS,
                                                /*wait_cqes=*/kNumThreads));
    ASSERT_NO_FATAL_FAILURE(verify_wave_cqes());

    for (uint32_t i = 0; i < kNumThreads; ++i) {
      ring->SubmitSqe([&, i](io_uring_helper::Sqe* sqe) {
        sqe->opcode = IORING_OP_READ_FIXED;
        sqe->fd = temp_fd.fd();
        sqe->addr = reinterpret_cast<uint64_t>(read_bufs[i]);
        sqe->len = kChunkSize;
        sqe->off = static_cast<uint64_t>(i) * kChunkSize;
        sqe->buf_index = static_cast<uint16_t>(kNumThreads + i);
        sqe->user_data = kNumThreads + i + 1;
      });
    }
    ASSERT_NO_FATAL_FAILURE(RunConcurrentEnters(ring->fd(), kNumThreads, /*per_thread_submit=*/1,
                                                /*min_complete=*/1, IORING_ENTER_GETEVENTS,
                                                /*wait_cqes=*/kNumThreads));
    ASSERT_NO_FATAL_FAILURE(verify_wave_cqes());

    for (uint32_t i = 0; i < kNumThreads; ++i) {
      EXPECT_EQ(memcmp(read_bufs[i], write_bufs[i], kChunkSize), 0);
    }
  }
}

TEST(IoUringTest, ScribbledKernelRingIndicesIgnored) {
  auto io_uring_res = io_uring_helper::IoUring::Create(4);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());

  // Scribble `sq_head` and `cq_tail` on an empty ring; kernel-owned tracking must treat it as
  // empty instead of submitting bogus entries.
  ring->sq_head_ptr()->store(0xdeadbeefU, std::memory_order_release);
  ring->cq_tail_ptr()->store(0xdeadbeefU, std::memory_order_release);
  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/2, 0, 0, nullptr),
              SyscallSucceedsWithValue(0));

  // Queueing a single NOP at slot 0 must still consume slot 0 and publish `sq_head = 1`,
  // `cq_tail = 1`.
  ring->SubmitSqe([](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_NOP;
    sqe->user_data = 10;
  });
  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/1, 1, IORING_ENTER_GETEVENTS, nullptr),
              SyscallSucceedsWithValue(1));
  EXPECT_EQ(ring->sq_head_ptr()->load(std::memory_order_acquire), 1U);
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 1U);
  EXPECT_EQ(ring->cqes()[0].user_data, 10U);
  ring->cq_head_ptr()->store(1U, std::memory_order_release);

  // Queue 2 entries (at slots 1 and 2) and scribble `sq_head = 2` (plus `cq_tail`) to skip slot
  // 1; if kernel read shared `sq_head`, it would submit only 1 entry instead of 2.
  ring->SubmitSqe([](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_NOP;
    sqe->user_data = 11;
  });
  ring->SubmitSqe([](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_NOP;
    sqe->user_data = 12;
  });
  ring->sq_head_ptr()->store(2U, std::memory_order_release);
  ring->cq_tail_ptr()->store(0xdeadbeefU, std::memory_order_release);

  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/2, 2, IORING_ENTER_GETEVENTS, nullptr),
              SyscallSucceedsWithValue(2));
  EXPECT_EQ(ring->sq_head_ptr()->load(std::memory_order_acquire), 3U);
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 3U);
  EXPECT_EQ(ring->cqes()[1].user_data, 11U);
  EXPECT_EQ(ring->cqes()[2].user_data, 12U);
  ring->cq_head_ptr()->store(3U, std::memory_order_release);
}

struct RingWraparoundParam {
  const char* name;
  uint32_t entries;
  uint32_t batch_size;
  int batches;
};

class IoUringWraparoundTest : public testing::TestWithParam<RingWraparoundParam> {};

TEST_P(IoUringWraparoundTest, RingWraparoundAndIndirection) {
  const auto& [name, entries, batch_size, batches] = GetParam();
  auto io_uring_res = io_uring_helper::IoUring::Create(entries);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());
  const auto& params = ring->params();
  ASSERT_EQ(params.sq_entries, entries);
  ASSERT_GE(params.cq_entries, entries * 2);

  uint64_t next_id = 0x1000'0000'0000ULL;
  const uint32_t sqe_stride = entries / 2;
  for (int batch = 0; batch < batches; ++batch) {
    SCOPED_TRACE(testing::Message() << "batch=" << batch);
    uint32_t tail = ring->sq_tail_ptr()->load(std::memory_order_relaxed);
    for (uint32_t i = 0; i < batch_size; ++i) {
      uint32_t ring_slot = (tail + i) & (params.sq_entries - 1);
      // Use a rotated SQE index so `sq_array` indirection is non-identity.
      uint32_t sqe_index = (ring_slot + sqe_stride) & (params.sq_entries - 1);
      io_uring_sqe* sqe = &ring->sqes()[sqe_index];
      memset(sqe, 0, sizeof(*sqe));
      sqe->opcode = IORING_OP_NOP;
      sqe->user_data = next_id + i;
      ring->sq_array()[ring_slot] = sqe_index;
    }
    ring->sq_tail_ptr()->store(tail + batch_size, std::memory_order_release);

    ASSERT_THAT(io_uring_enter(ring->fd(), batch_size, batch_size, IORING_ENTER_GETEVENTS, nullptr),
                SyscallSucceedsWithValue(static_cast<int>(batch_size)));
    EXPECT_EQ(ring->sq_head_ptr()->load(std::memory_order_acquire), tail + batch_size);

    uint32_t cq_head = ring->cq_head_ptr()->load(std::memory_order_relaxed);
    uint32_t cq_tail = ring->cq_tail_ptr()->load(std::memory_order_acquire);
    ASSERT_EQ(cq_tail - cq_head, batch_size);
    for (uint32_t i = 0; i < batch_size; ++i) {
      SCOPED_TRACE(testing::Message() << "cqe=" << i);
      const io_uring_cqe& cqe = ring->cqes()[(cq_head + i) & (params.cq_entries - 1)];
      EXPECT_EQ(cqe.user_data, next_id + i);
      EXPECT_EQ(cqe.res, 0);
    }
    ring->cq_head_ptr()->store(cq_head + batch_size, std::memory_order_release);
    next_id += batch_size;
  }
}

INSTANTIATE_TEST_SUITE_P(
    IoUringTest, IoUringWraparoundTest,
    testing::Values(
        RingWraparoundParam{.name = "SinglePage", .entries = 4, .batch_size = 3, .batches = 16},
        RingWraparoundParam{.name = "MultiPage", .entries = 1024, .batch_size = 700, .batches = 4}),
    [](const testing::TestParamInfo<RingWraparoundParam>& info) { return info.param.name; });

TEST(IoUringTest, CompletionQueueOverflow) {
  auto io_uring_res = io_uring_helper::IoUring::Create(2);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());
  const auto& params = ring->params();
  ASSERT_EQ(params.sq_entries, 2U);
  ASSERT_EQ(params.cq_entries, 4U);

  auto submit_two_nops = [&](uint64_t base_user_data) {
    for (uint64_t i = 0; i < 2; ++i) {
      ring->SubmitSqe([user_data = base_user_data + i](io_uring_helper::Sqe* sqe) {
        sqe->opcode = IORING_OP_NOP;
        sqe->user_data = user_data;
      });
    }
    ASSERT_THAT(io_uring_enter(ring->fd(), 2, 0, 0, nullptr), SyscallSucceedsWithValue(2));
  };

  // Fill all 4 CQ slots without advancing `cq_head`, then submit 2 more SQEs to trigger overflow.
  ASSERT_NO_FATAL_FAILURE(submit_two_nops(10));
  ASSERT_NO_FATAL_FAILURE(submit_two_nops(20));
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire) -
                ring->cq_head_ptr()->load(std::memory_order_relaxed),
            4U);
  EXPECT_EQ(ring->cq_overflow_ptr()->load(std::memory_order_acquire), 0U);

  ASSERT_NO_FATAL_FAILURE(submit_two_nops(30));
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 4U);

  // Verify the original 4 CQEs were not overwritten.
  EXPECT_EQ(ring->cqes()[0].user_data, 10U);
  EXPECT_EQ(ring->cqes()[1].user_data, 11U);
  EXPECT_EQ(ring->cqes()[2].user_data, 20U);
  EXPECT_EQ(ring->cqes()[3].user_data, 21U);

  if ((params.features & static_cast<uint32_t>(IORING_FEAT_NODROP)) == 0) {
    EXPECT_EQ(ring->cq_overflow_ptr()->load(std::memory_order_acquire), 2U);
  } else {
    // Under `IORING_FEAT_NODROP`, overflowed completions are buffered internally until CQ space
    // frees up and `IORING_ENTER_GETEVENTS` flushes them.
    ring->cq_head_ptr()->store(4U, std::memory_order_release);
    ASSERT_THAT(io_uring_enter(ring->fd(), 0, 2, IORING_ENTER_GETEVENTS, nullptr),
                SyscallSucceeds());
    EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 6U);
    EXPECT_EQ(ring->cqes()[0].user_data, 30U);
    EXPECT_EQ(ring->cqes()[1].user_data, 31U);
  }
}

TEST(IoUringTest, EnterClampsToSubmitAndTailToSqEntries) {
  auto io_uring_res = io_uring_helper::IoUring::Create(4);
  ASSERT_THAT(io_uring_res, SyscallResultIsOk());
  auto ring = std::move(io_uring_res.value());
  const auto& params = ring->params();
  ASSERT_EQ(params.sq_entries, 4U);

  for (uint32_t i = 0; i < params.sq_entries; ++i) {
    io_uring_sqe* sqe = &ring->sqes()[i];
    memset(sqe, 0, sizeof(*sqe));
    sqe->opcode = IORING_OP_NOP;
    sqe->user_data = 100U + i;
    ring->sq_array()[i] = i;
  }

  // `sq_tail = 6` exceeds `sq_entries = 4`; `io_uring_enter` clamps submissions to 4.
  ASSERT_GE(params.cq_entries, 4U);
  auto verify_cqes = [&](uint32_t cq_start, uint32_t count) {
    for (uint32_t i = 0; i < count; ++i) {
      SCOPED_TRACE(testing::Message() << "cq_start=" << cq_start << ", i=" << i);
      const io_uring_cqe& cqe = ring->cqes()[(cq_start + i) % params.cq_entries];
      EXPECT_EQ(cqe.res, 0);
      EXPECT_EQ(cqe.user_data, 100U + i);
    }
  };

  ring->sq_tail_ptr()->store(6U, std::memory_order_release);
  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/6, /*min_complete=*/0, /*flags=*/0, nullptr),
              SyscallSucceedsWithValue(4));
  EXPECT_EQ(ring->sq_head_ptr()->load(std::memory_order_acquire), 4U);
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 4U);
  ASSERT_NO_FATAL_FAILURE(verify_cqes(/*cq_start=*/0, /*count=*/4));
  ring->cq_head_ptr()->store(4U, std::memory_order_release);

  // Forged backward `sq_tail = 3` (`sq_head - 1`, wrapping delta `UINT32_MAX`) with
  // `to_submit = UINT32_MAX` also clamps to `sq_entries`.
  constexpr uint32_t kMaxU32 = std::numeric_limits<uint32_t>::max();
  ring->sq_tail_ptr()->store(3U, std::memory_order_release);
  ASSERT_THAT(
      io_uring_enter(ring->fd(), /*to_submit=*/kMaxU32, /*min_complete=*/0, /*flags=*/0, nullptr),
      SyscallSucceedsWithValue(4));
  EXPECT_EQ(ring->sq_head_ptr()->load(std::memory_order_acquire), 8U);
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 8U);
  ASSERT_NO_FATAL_FAILURE(verify_cqes(/*cq_start=*/4, /*count=*/4));
  ring->cq_head_ptr()->store(8U, std::memory_order_release);

  // Fewer than `sq_entries` queued (`sq_tail` advances by 2 while `to_submit = 6`): submits 2.
  ring->sq_tail_ptr()->store(10U, std::memory_order_release);
  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/6, /*min_complete=*/0, /*flags=*/0, nullptr),
              SyscallSucceedsWithValue(2));
  EXPECT_EQ(ring->sq_head_ptr()->load(std::memory_order_acquire), 10U);
  EXPECT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 10U);
  ASSERT_NO_FATAL_FAILURE(verify_cqes(/*cq_start=*/8, /*count=*/2));
}

TEST(IoUringTest, EnterRespondsToSigkill) {
  test_helper::ScopedPipe ready_pipe;
  ASSERT_TRUE(ready_pipe.ReadSide().is_valid()) << strerror(errno);
  ASSERT_TRUE(ready_pipe.WriteSide().is_valid()) << strerror(errno);

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess([&] {
    ready_pipe.ReadSide().reset();
    auto io_uring_res = io_uring_helper::IoUring::Create(4096);
    ASSERT_THAT(io_uring_res, SyscallResultIsOk());
    auto ring = std::move(io_uring_res.value());
    const uint32_t sq_entries = ring->params().sq_entries;

    char ready_byte = 'R';
    struct iovec ready_iov = {.iov_base = &ready_byte, .iov_len = 1};
    for (uint32_t i = 0; i < sq_entries; ++i) {
      io_uring_sqe* sqe = &ring->sqes()[i];
      memset(sqe, 0, sizeof(*sqe));
      sqe->opcode = IORING_OP_NOP;
      sqe->user_data = i;
      ring->sq_array()[i] = i;
    }

    // Emit the readiness byte from inside the first `io_uring_enter` call so `SIGKILL` is
    // delivered only once `io_uring_enter` has begun executing the batch.
    io_uring_sqe* sqe0 = &ring->sqes()[0];
    sqe0->opcode = IORING_OP_WRITEV;
    sqe0->fd = ready_pipe.WriteSide().get();
    sqe0->addr = reinterpret_cast<uint64_t>(&ready_iov);
    sqe0->len = 1;
    sqe0->off = static_cast<uint64_t>(-1);

    constexpr uint32_t kMaxU32 = std::numeric_limits<uint32_t>::max();
    ring->sq_tail_ptr()->store(sq_entries, std::memory_order_release);
    ASSERT_THAT(
        io_uring_enter(ring->fd(), /*to_submit=*/kMaxU32, /*min_complete=*/0, /*flags=*/0, nullptr),
        SyscallSucceedsWithValue(static_cast<int>(sq_entries)));
    ready_pipe.WriteSide().reset();
    uint32_t cq_tail = ring->cq_tail_ptr()->load(std::memory_order_acquire);
    ring->cq_head_ptr()->store(cq_tail, std::memory_order_release);

    // Reset SQE 0 to `IORING_OP_NOP` and keep submitting full batches until `SIGKILL`.
    memset(sqe0, 0, sizeof(*sqe0));
    sqe0->opcode = IORING_OP_NOP;
    while (true) {
      uint32_t head = ring->sq_head_ptr()->load(std::memory_order_relaxed);
      ring->sq_tail_ptr()->store(head - 1U, std::memory_order_release);
      ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/kMaxU32, /*min_complete=*/0,
                                 /*flags=*/0, nullptr),
                  SyscallSucceedsWithValue(static_cast<int>(sq_entries)));
      cq_tail = ring->cq_tail_ptr()->load(std::memory_order_acquire);
      ring->cq_head_ptr()->store(cq_tail, std::memory_order_release);
    }
  });

  ready_pipe.WriteSide().reset();
  char ready = 0;
  ASSERT_EQ(HANDLE_EINTR(read(ready_pipe.ReadSide().get(), &ready, 1)), 1);
  ASSERT_EQ(ready, 'R');

  ASSERT_TRUE(helper.KillChildren());
}

}  // namespace
