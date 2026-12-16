// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <grp.h>
#include <lib/fit/defer.h>
#include <sys/fsuid.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cstring>
#include <latch>
#include <limits>
#include <string>
#include <string_view>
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

TEST(IoUringTest, RegisterPbufRingValidation) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 19)) {
    GTEST_SKIP() << "IORING_REGISTER_PBUF_RING requires Linux 5.19+";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto ring_res = io_uring_helper::IoUring::Create(4);
  ASSERT_THAT(ring_res, SyscallResultIsOk());
  auto ring = std::move(ring_res.value());

  auto pbuf_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
  const uint64_t valid_addr = pbuf_map.address();

  io_uring_helper::BufReg reg = {};
  reg.ring_addr = valid_addr;
  reg.ring_entries = 16;
  reg.bgid = 1;

  // Reserved fields and unknown flags are rejected.
  {
    auto bad = reg;
    bad.resv[0] = 1;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }
  {
    auto bad = reg;
    bad.flags = 0x8000;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }
  // `IOU_PBUF_RING_MMAP` is rejected on Starnix (unsupported) and on Linux 6.4+ when
  // `ring_addr != 0`.
  {
    auto bad = reg;
    bad.flags = io_uring_helper::kPbufRingMmap;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }

  // Invalid `ring_entries` (0, non-power-of-two, above `IORING_MAX_ENTRIES`).
  for (uint32_t bad_entries : {0U, 3U, 65536U}) {
    SCOPED_TRACE(testing::Message() << "bad_entries=" << bad_entries);
    auto bad = reg;
    bad.ring_entries = bad_entries;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }

  // Null, unaligned, and unmapped `ring_addr` are rejected.
  {
    auto bad = reg;
    bad.ring_addr = 0;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EFAULT));
  }
  {
    auto bad = reg;
    bad.ring_addr = valid_addr + 16;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }
  {
    auto unmapped = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    const uint64_t unmapped_addr = unmapped.address();
    unmapped.Unmap();

    auto bad = reg;
    bad.ring_addr = unmapped_addr;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EFAULT));
  }
  for (int prot : {PROT_NONE, PROT_READ}) {
    SCOPED_TRACE(testing::Message() << "prot=" << prot);
    auto non_writable_map =
        ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(page_size, prot));
    auto bad = reg;
    bad.ring_addr = non_writable_map.address();
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EFAULT));
  }
  {
    const uint32_t two_page_entries =
        static_cast<uint32_t>((page_size / sizeof(io_uring_helper::BufEntry)) * 2);
    auto two_page_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_READ | PROT_WRITE));
    void* second_page = two_page_map.at(page_size);
    ASSERT_THAT(mprotect(second_page, page_size, PROT_READ), SyscallSucceeds());

    auto bad = reg;
    bad.ring_addr = two_page_map.address();
    bad.ring_entries = two_page_entries;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EFAULT));

    ASSERT_THAT(two_page_map.UnmapTail(page_size), SyscallResultIsOk());
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EFAULT));
  }
  {
    auto bad = reg;
    bad.ring_addr = std::numeric_limits<uint64_t>::max() - page_size + 1;
    if (test_helper::IsStarnix()) {
      EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
                  SyscallFailsWithErrno(EOVERFLOW));
    } else {
      // Older Linux kernels wrap `ring_addr + size + PAGE_SIZE - 1` before checking overflow and
      // return `ENOMEM` when page-array allocation fails rather than `EOVERFLOW`.
      EXPECT_THAT(
          io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &bad, 1),
          ::testing::AnyOf(SyscallFailsWithErrno(EOVERFLOW), SyscallFailsWithErrno(ENOMEM)));
    }
  }

  // Valid registration succeeds; duplicate `bgid` fails with `EEXIST` before validating pages.
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &reg, 1),
              SyscallSucceedsWithValue(0));
  EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &reg, 1),
              SyscallFailsWithErrno(EEXIST));
  {
    auto prot_none_map =
        ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(page_size, PROT_NONE));
    auto dup_bad_pages = reg;
    dup_bad_pages.ring_addr = prot_none_map.address();
    EXPECT_THAT(
        io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &dup_bad_pages, 1),
        SyscallFailsWithErrno(EEXIST));
  }

  // Unregister validates `resv` and `flags`, then removes the group and rejects repeats.
  {
    io_uring_helper::BufReg bad = {};
    bad.bgid = 1;
    bad.resv[2] = 1;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }
  {
    io_uring_helper::BufReg bad = {};
    bad.bgid = 1;
    bad.flags = 1;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }
  // Unregistering a never-registered `bgid` fails with `ENOENT`.
  {
    io_uring_helper::BufReg missing = {};
    missing.bgid = 99;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &missing, 1),
                SyscallFailsWithErrno(ENOENT));
  }
  io_uring_helper::BufReg unreg = {};
  unreg.bgid = 1;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &unreg, 1),
              SyscallSucceedsWithValue(0));
  if (test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 8)) {
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &unreg, 1),
                SyscallFailsWithErrno(ENOENT));
  } else {
    // Older Linux kernels left an unmapped entry in the group table after unregistering a buffer
    // ring, causing a repeated unregister to return `EINVAL` instead of `ENOENT`.
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &unreg, 1),
                ::testing::AnyOf(SyscallFailsWithErrno(ENOENT), SyscallFailsWithErrno(EINVAL)));
  }

  // Re-registering the same `bgid` after unregister succeeds.
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &reg, 1),
              SyscallSucceedsWithValue(0));
}

TEST(IoUringTest, PbufRingMultipleDistinctBgids) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 19)) {
    GTEST_SKIP() << "IORING_REGISTER_PBUF_RING requires Linux 5.19+";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto ring_res = io_uring_helper::IoUring::Create(4);
  ASSERT_THAT(ring_res, SyscallResultIsOk());
  auto ring = std::move(ring_res.value());

  auto map_a = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
  auto map_b = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));

  io_uring_helper::BufReg reg_a = {};
  reg_a.ring_addr = map_a.address();
  reg_a.ring_entries = 4;
  reg_a.bgid = 0;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &reg_a, 1),
              SyscallSucceedsWithValue(0));

  io_uring_helper::BufReg reg_b = {};
  reg_b.ring_addr = map_b.address();
  reg_b.ring_entries = 4;
  reg_b.bgid = UINT16_MAX;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &reg_b, 1),
              SyscallSucceedsWithValue(0));

  // Claim a buffer from `bgid = UINT16_MAX` using a recvmsg and verify `bgid = 0` is untouched.
  test_helper::ScopedSocketPair sockets(SOCK_DGRAM);
  ASSERT_TRUE(sockets.is_valid()) << strerror(errno);
  constexpr char kMsg[] = "hi";
  ASSERT_THAT(send(sockets[1].get(), kMsg, sizeof(kMsg), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kMsg))));
  char buf[32] = {};
  auto* entries_b = map_b.as<io_uring_helper::BufEntry>();
  entries_b[0].addr = reinterpret_cast<uintptr_t>(buf);
  entries_b[0].len = sizeof(buf);
  entries_b[0].bid = 55;
  std::atomic_ref<__u16>(entries_b[0].resv).store(1, std::memory_order_release);

  struct msghdr msg = {};
  ring->SubmitSqe([&](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_RECVMSG;
    sqe->flags = IOSQE_BUFFER_SELECT;
    sqe->fd = sockets[0].get();
    sqe->addr = reinterpret_cast<uintptr_t>(&msg);
    sqe->buf_group = UINT16_MAX;
    sqe->user_data = 1;
  });
  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/1, /*min_complete=*/1,
                             IORING_ENTER_GETEVENTS, nullptr),
              SyscallSucceedsWithValue(1));
  ASSERT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 1U);
  EXPECT_GT(ring->cqes()[0].res, 0);
  EXPECT_EQ(ring->cqes()[0].flags & IORING_CQE_F_BUFFER, IORING_CQE_F_BUFFER);
  EXPECT_EQ(ring->cqes()[0].flags >> IORING_CQE_BUFFER_SHIFT, 55U);

  // Verify `bgid = 0` is untouched before unregistering it.
  if (test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 8)) {
    io_uring_helper::BufStatus status_a = {};
    status_a.buf_group = 0;
    ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &status_a, 1),
                SyscallSucceedsWithValue(0));
    EXPECT_EQ(status_a.head, 0U);
  }

  // Unregistering `bgid = 0` must leave `bgid = UINT16_MAX` intact.
  io_uring_helper::BufReg unreg_a = {};
  unreg_a.bgid = 0;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &unreg_a, 1),
              SyscallSucceedsWithValue(0));

  if (test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 8)) {
    io_uring_helper::BufStatus status_a = {};
    status_a.buf_group = 0;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &status_a, 1),
                SyscallFailsWithErrno(ENOENT));

    io_uring_helper::BufStatus status_b = {};
    status_b.buf_group = UINT16_MAX;
    ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &status_b, 1),
                SyscallSucceedsWithValue(0));
    EXPECT_EQ(status_b.head, 1U);
  }

  // Unregistering `bgid = UINT16_MAX` succeeds on all supported kernels (confirming it survived
  // unregistering `bgid = 0` even when `IORING_REGISTER_PBUF_STATUS` is unavailable).
  io_uring_helper::BufReg unreg_b = {};
  unreg_b.bgid = UINT16_MAX;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kUnregisterPbufRing, &unreg_b, 1),
              SyscallSucceedsWithValue(0));
}

TEST(IoUringTest, PbufRingStatusValidation) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 8)) {
    GTEST_SKIP() << "IORING_REGISTER_PBUF_STATUS requires Linux 6.8+";
  }

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto ring_res = io_uring_helper::IoUring::Create(4);
  ASSERT_THAT(ring_res, SyscallResultIsOk());
  auto ring = std::move(ring_res.value());

  auto pbuf_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));

  io_uring_helper::BufReg reg = {};
  reg.ring_addr = pbuf_map.address();
  reg.ring_entries = 16;
  reg.bgid = 7;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &reg, 1),
              SyscallSucceedsWithValue(0));

  io_uring_helper::BufStatus status = {};
  status.buf_group = 7;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &status, 1),
              SyscallSucceedsWithValue(0));
  EXPECT_EQ(status.head, 0U);

  {
    io_uring_helper::BufStatus bad = {};
    bad.buf_group = 7;
    bad.resv[0] = 1;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &bad, 1),
                SyscallFailsWithErrno(EINVAL));
  }
  {
    io_uring_helper::BufStatus missing = {};
    missing.buf_group = 8;
    EXPECT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &missing, 1),
                SyscallFailsWithErrno(ENOENT));
  }
  {
    io_uring_helper::BufStatus overflow_bgid = {};
    overflow_bgid.buf_group = 0x10000U | reg.bgid;
    EXPECT_THAT(
        io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &overflow_bgid, 1),
        SyscallFailsWithErrno(ENOENT));
  }
}

TEST(IoUringTest, PbufRingMissingGroupReturnsEnobufs) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 19)) {
    GTEST_SKIP() << "IORING_REGISTER_PBUF_RING requires Linux 5.19+";
  }

  test_helper::ScopedSocketPair sockets(SOCK_DGRAM);
  ASSERT_TRUE(sockets.is_valid()) << strerror(errno);

  constexpr char kMsg[] = "hi";
  ASSERT_THAT(send(sockets[1].get(), kMsg, sizeof(kMsg), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kMsg))));

  auto ring_res = io_uring_helper::IoUring::Create(4);
  ASSERT_THAT(ring_res, SyscallResultIsOk());
  auto ring = std::move(ring_res.value());

  struct msghdr msg = {};
  ring->SubmitSqe([&](io_uring_helper::Sqe* sqe) {
    sqe->opcode = IORING_OP_RECVMSG;
    sqe->flags = IOSQE_BUFFER_SELECT;
    sqe->fd = sockets[0].get();
    sqe->addr = reinterpret_cast<uintptr_t>(&msg);
    sqe->buf_group = 42;
    sqe->user_data = 99;
  });

  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/1, /*min_complete=*/1,
                             IORING_ENTER_GETEVENTS, nullptr),
              SyscallSucceedsWithValue(1));
  ASSERT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 1U);
  EXPECT_EQ(ring->cqes()[0].user_data, 99U);
  EXPECT_EQ(ring->cqes()[0].res, -ENOBUFS);
  EXPECT_EQ(ring->cqes()[0].flags & IORING_CQE_F_BUFFER, 0U);
}

TEST(IoUringTest, PbufRingClaimAndStatusAdvance) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 19)) {
    GTEST_SKIP() << "IORING_REGISTER_PBUF_RING requires Linux 5.19+";
  }

  test_helper::ScopedSocketPair sockets(SOCK_DGRAM);
  ASSERT_TRUE(sockets.is_valid()) << strerror(errno);

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  auto ring_res = io_uring_helper::IoUring::Create(8);
  ASSERT_THAT(ring_res, SyscallResultIsOk());
  auto ring = std::move(ring_res.value());

  constexpr uint32_t kRingEntries = 4;
  constexpr uint16_t kRingMask = kRingEntries - 1;
  constexpr uint16_t kBgid = 7;

  auto pbuf_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
  io_uring_helper::BufReg reg = {};
  reg.ring_addr = pbuf_map.address();
  reg.ring_entries = kRingEntries;
  reg.bgid = kBgid;
  ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufRing, &reg, 1),
              SyscallSucceedsWithValue(0));

  auto* entries = pbuf_map.as<io_uring_helper::BufEntry>();
  auto store_tail = [&](__u16 tail) {
    std::atomic_ref<__u16>(entries[0].resv).store(tail, std::memory_order_release);
  };

  constexpr size_t kNumBufs = 6;
  constexpr size_t kBufSize = 64;
  char bufs[kNumBufs][kBufSize] = {};
  auto write_entry = [&](uint16_t ring_idx, uint16_t bid, size_t buf_idx) {
    io_uring_helper::BufEntry* entry = &entries[ring_idx & kRingMask];
    entry->addr = reinterpret_cast<uintptr_t>(bufs[buf_idx]);
    entry->len = kBufSize;
    entry->bid = bid;
  };
  auto check_status_head = [&](uint32_t expected_head) {
    if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 8)) {
      return;
    }
    io_uring_helper::BufStatus status = {};
    status.buf_group = kBgid;
    ASSERT_THAT(io_uring_register(ring->fd(), io_uring_helper::kRegisterPbufStatus, &status, 1),
                SyscallSucceedsWithValue(0));
    EXPECT_EQ(status.head, expected_head);
  };

  for (uint16_t i = 0; i < kRingEntries; ++i) {
    write_entry(i, static_cast<uint16_t>(10 + i), i);
  }
  store_tail(kRingEntries);

  struct msghdr msg = {};
  auto submit_recvmsg = [&](std::string_view payload, uint64_t user_data) {
    ASSERT_THAT(send(sockets[1].get(), payload.data(), payload.size(), 0),
                SyscallSucceedsWithValue(static_cast<ssize_t>(payload.size())));
    ring->SubmitSqe([&](io_uring_helper::Sqe* sqe) {
      sqe->opcode = IORING_OP_RECVMSG;
      sqe->flags = IOSQE_BUFFER_SELECT;
      sqe->fd = sockets[0].get();
      sqe->addr = reinterpret_cast<uintptr_t>(&msg);
      sqe->buf_group = kBgid;
      sqe->user_data = user_data;
    });
  };

  auto expect_buffer_cqe = [&](uint32_t index, size_t payload_len, uint32_t expected_bid) {
    SCOPED_TRACE(testing::Message() << "cqe_index=" << index);
    const io_uring_cqe& cqe = ring->cqes()[index];
    EXPECT_EQ(cqe.user_data, index);
    // TODO(https://fxbug.dev/297431387): Single-shot `IORING_OP_RECVMSG` with
    // `IOSQE_BUFFER_SELECT` writes `io_uring_recvmsg_out` only in multishot mode on Linux, while
    // Starnix prepends it for single-shot requests too.
    const size_t expected_res =
        test_helper::IsStarnix() ? sizeof(io_uring_helper::RecvmsgOut) + payload_len : payload_len;
    EXPECT_EQ(cqe.res, static_cast<int32_t>(expected_res));
    EXPECT_NE(cqe.flags & IORING_CQE_F_BUFFER, 0U);
    EXPECT_EQ(cqe.flags >> IORING_CQE_BUFFER_SHIFT, expected_bid);
  };

  for (uint32_t i = 0; i < 3; ++i) {
    ASSERT_NO_FATAL_FAILURE(submit_recvmsg("msg" + std::to_string(i), i));
  }

  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/3, /*min_complete=*/3,
                             IORING_ENTER_GETEVENTS, nullptr),
              SyscallSucceedsWithValue(3));
  ASSERT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 3U);
  for (uint32_t i = 0; i < 3; ++i) {
    expect_buffer_cqe(i, 4, 10U + i);
  }
  ring->cq_head_ptr()->store(3, std::memory_order_release);
  ASSERT_NO_FATAL_FAILURE(check_status_head(3));

  // Replenish slots across the ring wrap boundary (indices 0 and 1), then claim index 3 and wrap
  // to index 0 (`bid` 14).
  write_entry(4, 14, 4);
  write_entry(5, 15, 5);
  store_tail(6);

  for (uint32_t i = 3; i < 5; ++i) {
    ASSERT_NO_FATAL_FAILURE(submit_recvmsg("wrap" + std::to_string(i), i));
  }

  ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/2, /*min_complete=*/2,
                             IORING_ENTER_GETEVENTS, nullptr),
              SyscallSucceedsWithValue(2));
  ASSERT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 5U);
  for (uint32_t i = 3; i < 5; ++i) {
    expect_buffer_cqe(i, 5, 10U + i);
  }
  if (test_helper::IsStarnix()) {
    ASSERT_GE(ring->cqes()[4].res, static_cast<int32_t>(sizeof(io_uring_helper::RecvmsgOut)));
    ASSERT_LE(static_cast<size_t>(ring->cqes()[4].res), kBufSize);
    io_uring_helper::RecvmsgOut out = {};
    memcpy(&out, bufs[4], sizeof(out));
    const size_t payload_len = static_cast<size_t>(ring->cqes()[4].res) - sizeof(out);
    EXPECT_EQ(payload_len, 5U);
    EXPECT_GE(out.payloadlen, payload_len);
    EXPECT_EQ(std::string(bufs[4] + sizeof(out), payload_len), "wrap4");
  } else {
    ASSERT_GE(ring->cqes()[4].res, 0);
    ASSERT_LE(static_cast<size_t>(ring->cqes()[4].res), kBufSize);
    EXPECT_EQ(std::string(bufs[4], static_cast<size_t>(ring->cqes()[4].res)), "wrap4");
  }

  ring->cq_head_ptr()->store(5, std::memory_order_release);
  ASSERT_NO_FATAL_FAILURE(check_status_head(5));

  // Claim the last remaining buffer (`bid = 15`), advancing `head` to `6`.
  {
    ASSERT_NO_FATAL_FAILURE(submit_recvmsg("last5", 5));
    ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/1, /*min_complete=*/1,
                               IORING_ENTER_GETEVENTS, nullptr),
                SyscallSucceedsWithValue(1));
    ASSERT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 6U);
    expect_buffer_cqe(5, 5, 15U);
  }
  ring->cq_head_ptr()->store(6, std::memory_order_release);
  ASSERT_NO_FATAL_FAILURE(check_status_head(6));

  // With the ring empty (`head == tail == 6`), `IOSQE_BUFFER_SELECT` fails with `-ENOBUFS` and
  // leaves `status.head` unchanged at `6`.
  {
    ASSERT_NO_FATAL_FAILURE(submit_recvmsg("empty", 6));
    ASSERT_THAT(io_uring_enter(ring->fd(), /*to_submit=*/1, /*min_complete=*/1,
                               IORING_ENTER_GETEVENTS, nullptr),
                SyscallSucceedsWithValue(1));
    ASSERT_EQ(ring->cq_tail_ptr()->load(std::memory_order_acquire), 7U);
    const io_uring_cqe& cqe = ring->cqes()[6];
    EXPECT_EQ(cqe.user_data, 6U);
    EXPECT_EQ(cqe.res, -ENOBUFS);
    EXPECT_EQ(cqe.flags & IORING_CQE_F_BUFFER, 0U);
  }
  ring->cq_head_ptr()->store(7, std::memory_order_release);
  ASSERT_NO_FATAL_FAILURE(check_status_head(6));
}

}  // namespace
