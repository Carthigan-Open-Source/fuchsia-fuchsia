// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <string>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/aio_abi.h>

#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

intptr_t io_setup(unsigned nr_events, aio_context_t* ctx_idp) {
  return syscall(SYS_io_setup, nr_events, ctx_idp);
}

intptr_t io_destroy(aio_context_t ctx_id) { return syscall(SYS_io_destroy, ctx_id); }

intptr_t io_submit(aio_context_t ctx_id, intptr_t nr, struct iocb** iocbpp) {
  return syscall(SYS_io_submit, ctx_id, nr, iocbpp);
}

intptr_t io_getevents(aio_context_t ctx_id, intptr_t min_nr, intptr_t nr, struct io_event* events,
                      struct timespec* timeout) {
  return syscall(SYS_io_getevents, ctx_id, min_nr, nr, events, timeout);
}

intptr_t io_cancel(aio_context_t ctx_id, struct iocb* iocb, struct io_event* result) {
  return syscall(SYS_io_cancel, ctx_id, iocb, result);
}

uint64_t ToAioBuf(const void* ptr) {
  return static_cast<uint64_t>(reinterpret_cast<uintptr_t>(ptr));
}

std::string ReadFilePrefix(int fd, size_t len) {
  std::string buf(len, '\0');
  ssize_t n = SAFE_SYSCALL(pread(fd, buf.data(), len, 0));
  buf.resize(static_cast<size_t>(n));
  return buf;
}

class AioWriteTest : public ::testing::Test {
 protected:
  static constexpr uint64_t kBlockOpData = 0x1000;

  void SetUp() override {
    page_size_ = static_cast<size_t>(SAFE_SYSCALL(sysconf(_SC_PAGESIZE)));
    ASSERT_THAT(io_setup(8, &ctx_), SyscallSucceeds());
    ASSERT_TRUE(target_fd_.is_valid());

    int pipe_fds[2] = {-1, -1};
    ASSERT_THAT(pipe2(pipe_fds, O_NONBLOCK), SyscallSucceeds());
    block_pipe_read_fd_.reset(pipe_fds[0]);
    block_pipe_write_fd_.reset(pipe_fds[1]);

    // On Starnix, AIO writes are dispatched sequentially on a background worker thread. Fill the
    // pipe to capacity so the first queued write blocks the worker until `UnblockFirstWrite()`
    // drains the pipe. (On native Linux, `io_submit` executes pipe writes synchronously on the
    // calling thread before returning, so leaving space in the pipe avoids deadlocking the single
    // test thread inside `io_submit`.)
    if (test_helper::IsStarnix()) {
      std::vector<char> fill_buf(page_size_, 'F');
      while (true) {
        ssize_t n = write(block_pipe_write_fd_.get(), fill_buf.data(), fill_buf.size());
        if (n < 0) {
          ASSERT_EQ(errno, EAGAIN);
          break;
        }
      }
    }

    int flags = SAFE_SYSCALL(fcntl(block_pipe_write_fd_.get(), F_GETFL, 0));
    ASSERT_THAT(fcntl(block_pipe_write_fd_.get(), F_SETFL, flags & ~O_NONBLOCK), SyscallSucceeds());
  }

  void TearDown() override {
    // Drain any still-blocked pipe write on Starnix before `io_destroy(ctx_)` if a test aborts
    // early (for example on an `ASSERT_*` failure) before calling `UnblockFirstWrite()`.
    if (test_helper::IsStarnix() && block_pipe_read_fd_.is_valid()) {
      UnblockFirstWrite();
    }
    if (ctx_ != 0) {
      EXPECT_THAT(io_destroy(ctx_), SyscallSucceeds());
    }
  }

  struct iocb MakeBlockedWriteIocb(const char* byte_ptr) const {
    struct iocb cb = {};
    cb.aio_fildes = static_cast<uint32_t>(block_pipe_write_fd_.get());
    cb.aio_lio_opcode = IOCB_CMD_PWRITE;
    cb.aio_buf = ToAioBuf(byte_ptr);
    cb.aio_nbytes = 1;
    cb.aio_data = kBlockOpData;
    return cb;
  }

  void UnblockFirstWrite() {
    std::vector<char> drain_buf(page_size_);
    while (true) {
      ssize_t n = read(block_pipe_read_fd_.get(), drain_buf.data(), drain_buf.size());
      if (n < 0) {
        ASSERT_EQ(errno, EAGAIN);
        break;
      }
      if (n == 0) {
        break;
      }
    }
  }

  // Queues 2 write operations where the first operation blocks on `block_pipe_write_fd_`, mutates
  // the user buffer(s) of the second operation while the first operation is blocked, unblocks the
  // first operation, and verifies that the second operation wrote the submit-time data.
  void VerifySecondWriteUsesSubmitTimeBuffer(struct iocb second_write_cb,
                                             fit::function<void()> mutate_buffers,
                                             std::string_view expected_data) {
    char block_byte = 'B';
    struct iocb block_cb = MakeBlockedWriteIocb(&block_byte);
    struct iocb* ptrs[2] = {&block_cb, &second_write_cb};

    ASSERT_THAT(io_submit(ctx_, 2, ptrs), SyscallSucceedsWithValue(2));

    mutate_buffers();
    UnblockFirstWrite();

    struct io_event events[2] = {};
    ASSERT_THAT(io_getevents(ctx_, 2, 2, events, nullptr), SyscallSucceedsWithValue(2));

    int64_t block_res = -1;
    int64_t target_res = -1;
    for (const auto& ev : events) {
      if (ev.data == kBlockOpData) {
        block_res = ev.res;
      } else if (ev.data == second_write_cb.aio_data) {
        target_res = ev.res;
      }
    }
    EXPECT_EQ(block_res, 1);
    EXPECT_EQ(target_res, static_cast<int64_t>(expected_data.size()));
    EXPECT_EQ(ReadFilePrefix(target_fd_.fd(), expected_data.size()), expected_data);
  }

  size_t page_size_ = 0;
  aio_context_t ctx_ = 0;
  test_helper::ScopedTempFD target_fd_;
  fbl::unique_fd block_pipe_read_fd_;
  fbl::unique_fd block_pipe_write_fd_;
};

// Validates that `IOCB_CMD_PWRITE` snapshots the caller's user buffer synchronously during
// `io_submit` rather than reading from user virtual addresses when the background worker executes.
TEST_F(AioWriteTest, PWriteSnapshotsUserBufferAtSubmitTime) {
  std::string buf = "aio-pwrite-synchronous-snapshot";
  struct iocb write_cb = {};
  write_cb.aio_fildes = static_cast<uint32_t>(target_fd_.fd());
  write_cb.aio_lio_opcode = IOCB_CMD_PWRITE;
  write_cb.aio_buf = ToAioBuf(buf.data());
  write_cb.aio_nbytes = buf.size();
  write_cb.aio_offset = 0;
  write_cb.aio_data = 0x1001;

  VerifySecondWriteUsesSubmitTimeBuffer(
      write_cb, [&] { std::fill(buf.begin(), buf.end(), 'X'); }, "aio-pwrite-synchronous-snapshot");
}

// Validates that `IOCB_CMD_PWRITEV` snapshots all vectored user buffers synchronously during
// `io_submit` rather than reading from user virtual addresses when the background worker executes.
TEST_F(AioWriteTest, PWriteVSnapshotsVectoredBuffersAtSubmitTime) {
  std::string part1 = "aio-pwritev-header:";
  std::string part2 = "vectored-payload-body";
  struct iovec iovs[2] = {
      {.iov_base = part1.data(), .iov_len = part1.size()},
      {.iov_base = part2.data(), .iov_len = part2.size()},
  };

  struct iocb writev_cb = {};
  writev_cb.aio_fildes = static_cast<uint32_t>(target_fd_.fd());
  writev_cb.aio_lio_opcode = IOCB_CMD_PWRITEV;
  writev_cb.aio_buf = ToAioBuf(iovs);
  writev_cb.aio_nbytes = 2;
  writev_cb.aio_offset = 0;
  writev_cb.aio_data = 0x1002;

  VerifySecondWriteUsesSubmitTimeBuffer(
      writev_cb,
      [&] {
        std::fill(part1.begin(), part1.end(), 'X');
        std::fill(part2.begin(), part2.end(), 'Y');
      },
      "aio-pwritev-header:vectored-payload-body");
}

// Validates that an `IOCB_CMD_PWRITE` to a broken pipe (which raises `SIGPIPE` on the Starnix
// background AIO worker) does not poison the worker and cause a subsequent blocking write on the
// same AIO context to fail with `-EINTR`.
TEST_F(AioWriteTest, BrokenPipeWriteDoesNotInterruptSubsequentWrite) {
  struct sigaction ign = {};
  ign.sa_handler = SIG_IGN;
  sigemptyset(&ign.sa_mask);
  struct sigaction prev_sigaction = {};
  ASSERT_THAT(sigaction(SIGPIPE, &ign, &prev_sigaction), SyscallSucceeds());
  auto restore_sigpipe = fit::defer(
      [&] { EXPECT_THAT(sigaction(SIGPIPE, &prev_sigaction, nullptr), SyscallSucceeds()); });

  test_helper::ScopedPipe broken_pipe;
  broken_pipe.ReadSide().reset();

  char payload = 'P';
  struct iocb broken_cb = {};
  broken_cb.aio_fildes = static_cast<uint32_t>(broken_pipe.WriteSide().get());
  broken_cb.aio_lio_opcode = IOCB_CMD_PWRITE;
  broken_cb.aio_buf = ToAioBuf(&payload);
  broken_cb.aio_nbytes = 1;
  broken_cb.aio_data = 0x1003;
  struct iocb* broken_ptrs[1] = {&broken_cb};

  ASSERT_THAT(io_submit(ctx_, 1, broken_ptrs), SyscallSucceedsWithValue(1));

  struct io_event broken_ev = {};
  ASSERT_THAT(io_getevents(ctx_, 1, 1, &broken_ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(broken_ev.data, 0x1003u);
  EXPECT_EQ(broken_ev.res, -EPIPE);

  char block_byte = 'B';
  struct iocb block_cb = MakeBlockedWriteIocb(&block_byte);
  struct iocb* block_ptrs[1] = {&block_cb};
  ASSERT_THAT(io_submit(ctx_, 1, block_ptrs), SyscallSucceedsWithValue(1));

  struct io_event block_ev = {};
  if (test_helper::IsStarnix()) {
    // `block_pipe_write_fd_` is full, so the AIO worker must remain blocked rather than failing
    // immediately with `-EINTR` from stale `SIGPIPE` state left by the broken-pipe write.
    struct timespec short_timeout = {.tv_sec = 0, .tv_nsec = 50L * 1000L * 1000L};
    ASSERT_THAT(io_getevents(ctx_, 1, 1, &block_ev, &short_timeout), SyscallSucceedsWithValue(0));
    UnblockFirstWrite();
  }

  ASSERT_THAT(io_getevents(ctx_, 1, 1, &block_ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(block_ev.data, kBlockOpData);
  EXPECT_EQ(block_ev.res, 1);
}

struct ChildSubmitArgs {
  aio_context_t ctx;
  int block_pipe_write_fd;
  int target_fd;
  size_t page_size;
};

int ChildSubmitAndExitImmediately(void* arg) {
  auto* args = static_cast<ChildSubmitArgs*>(arg);

  constexpr std::string_view kHeader = "A_WRTE_HEADER:";
  constexpr std::string_view kBodyPart1 = "restarting adbd ";
  constexpr std::string_view kBodyPart2 = "as root\n";

  char* page = static_cast<char*>(
      mmap(nullptr, args->page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  if (page == MAP_FAILED) {
    return 1;
  }
  page[0] = 'B';
  char* payload_ptr = page + 1;
  std::memcpy(payload_ptr, kHeader.data(), kHeader.size());
  char* part1_ptr = payload_ptr + kHeader.size();
  std::memcpy(part1_ptr, kBodyPart1.data(), kBodyPart1.size());
  char* part2_ptr = part1_ptr + kBodyPart1.size();
  std::memcpy(part2_ptr, kBodyPart2.data(), kBodyPart2.size());

  struct iovec iovs[2] = {
      {.iov_base = part1_ptr, .iov_len = kBodyPart1.size()},
      {.iov_base = part2_ptr, .iov_len = kBodyPart2.size()},
  };

  struct iocb cb_block = {};
  cb_block.aio_fildes = static_cast<uint32_t>(args->block_pipe_write_fd);
  cb_block.aio_lio_opcode = IOCB_CMD_PWRITE;
  cb_block.aio_buf = ToAioBuf(page);
  cb_block.aio_nbytes = 1;
  cb_block.aio_data = 0x2000;

  struct iocb cb_pwrite = {};
  cb_pwrite.aio_fildes = static_cast<uint32_t>(args->target_fd);
  cb_pwrite.aio_lio_opcode = IOCB_CMD_PWRITE;
  cb_pwrite.aio_buf = ToAioBuf(payload_ptr);
  cb_pwrite.aio_nbytes = kHeader.size();
  cb_pwrite.aio_offset = 0;
  cb_pwrite.aio_data = 0x2001;

  struct iocb cb_pwritev = {};
  cb_pwritev.aio_fildes = static_cast<uint32_t>(args->target_fd);
  cb_pwritev.aio_lio_opcode = IOCB_CMD_PWRITEV;
  cb_pwritev.aio_buf = ToAioBuf(iovs);
  cb_pwritev.aio_nbytes = 2;
  cb_pwritev.aio_offset = static_cast<int64_t>(kHeader.size());
  cb_pwritev.aio_data = 0x2002;

  struct iocb* ptrs[3] = {&cb_block, &cb_pwrite, &cb_pwritev};
  if (io_submit(args->ctx, 3, ptrs) != 3) {
    munmap(page, args->page_size);
    return 1;
  }
  std::memset(page, 'X', args->page_size);
  if (munmap(page, args->page_size) < 0) {
    return 1;
  }
  if (close(args->block_pipe_write_fd) < 0) {
    return 1;
  }
  if (close(args->target_fd) < 0) {
    return 1;
  }
  return 0;
}

// Validates that async `IOCB_CMD_PWRITE` and `IOCB_CMD_PWRITEV` writes complete reliably even when
// the submitting process unmaps its buffers, closes its file descriptors, and exits before the
// background AIO worker unblocks from an earlier write.
TEST_F(AioWriteTest, WriteCompletesAfterSubmittingProcessExits) {
  ChildSubmitArgs args = {
      .ctx = ctx_,
      .block_pipe_write_fd = block_pipe_write_fd_.get(),
      .target_fd = target_fd_.fd(),
      .page_size = page_size_,
  };

  constexpr size_t kStackSize = 64ULL * 1024;
  std::vector<char> child_stack(kStackSize);
  pid_t child_pid =
      SAFE_SYSCALL(clone(&ChildSubmitAndExitImmediately, child_stack.data() + child_stack.size(),
                         CLONE_VM | SIGCHLD, &args));

  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFEXITED(status));
  ASSERT_EQ(WEXITSTATUS(status), 0);

  // Unblock the first write only AFTER the submitting child process has unmapped its memory,
  // closed its FDs, and exited.
  UnblockFirstWrite();

  struct io_event events[3] = {};
  ASSERT_THAT(io_getevents(ctx_, 3, 3, events, nullptr), SyscallSucceedsWithValue(3));

  constexpr std::string_view kHeader = "A_WRTE_HEADER:";
  constexpr std::string_view kBody = "restarting adbd as root\n";

  int64_t block_res = -1;
  int64_t pwrite_res = -1;
  int64_t pwritev_res = -1;
  for (const auto& ev : events) {
    if (ev.data == 0x2000) {
      block_res = ev.res;
    } else if (ev.data == 0x2001) {
      pwrite_res = ev.res;
    } else if (ev.data == 0x2002) {
      pwritev_res = ev.res;
    }
  }
  EXPECT_EQ(block_res, 1);
  EXPECT_EQ(pwrite_res, static_cast<int64_t>(kHeader.size()));
  EXPECT_EQ(pwritev_res, static_cast<int64_t>(kBody.size()));

  const std::string expected = std::string(kHeader) + std::string(kBody);
  EXPECT_EQ(ReadFilePrefix(target_fd_.fd(), expected.size()), expected);
}

TEST(AioTest, MultiThreadExitGroupDrainsQueuedWrite) {
  test_helper::ScopedPipe data_pipe;

  constexpr size_t kWriteSize = 256ULL * 1024;
  const std::vector<uint8_t> expected(kWriteSize, 0x5A);

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();

  pid_t child_pid = helper.RunInForkedProcess([&data_pipe, &expected] {
    data_pipe.ReadSide().reset();

    aio_context_t ctx = 0;
    ASSERT_THAT(io_setup(4, &ctx), SyscallSucceeds());

    test_helper::ScopedPipe ready_pipe;
    test_helper::ScopedPipe block_pipe;

    constexpr int kNumSiblingThreads = 3;
    for (int i = 0; i < kNumSiblingThreads; ++i) {
      std::thread([ready_w = ready_pipe.WriteSide().get(), block_r = block_pipe.ReadSide().get()] {
        char tok = 'R';
        EXPECT_THAT(write(ready_w, &tok, 1), SyscallSucceedsWithValue(1));
        char unblock = 0;
        // Sibling threads must remain blocked until `SYS_exit_group` terminates the entire thread
        // group. If `read` returns, the thread unexpectedly woke up or encountered an error.
        ssize_t read_res = read(block_r, &unblock, 1);
        ADD_FAILURE() << "Sibling thread unexpectedly unblocked from read: " << read_res;
      }).detach();
    }
    for (int i = 0; i < kNumSiblingThreads; ++i) {
      char tok = 0;
      ASSERT_THAT(read(ready_pipe.ReadSide().get(), &tok, 1), SyscallSucceedsWithValue(1));
      EXPECT_EQ(tok, 'R');
    }

    struct iocb cb = {
        .aio_data = 0x201,
        .aio_lio_opcode = IOCB_CMD_PWRITE,
        .aio_fildes = static_cast<uint32_t>(data_pipe.WriteSide().get()),
        .aio_buf = ToAioBuf(expected.data()),
        .aio_nbytes = expected.size(),
    };
    struct iocb* cbs[1] = {&cb};
    ASSERT_THAT(io_submit(ctx, 1, cbs), SyscallSucceedsWithValue(1));

    syscall(SYS_exit_group, testing::Test::HasFailure() ? 1 : 0);
  });
  ASSERT_GT(child_pid, 0);

  data_pipe.WriteSide().reset();

  std::vector<uint8_t> received(kWriteSize);
  size_t total_read = 0;
  while (total_read < kWriteSize) {
    ssize_t n =
        read(data_pipe.ReadSide().get(), received.data() + total_read, kWriteSize - total_read);
    ASSERT_THAT(n, SyscallSucceeds());
    if (n == 0) {
      break;
    }
    total_read += static_cast<size_t>(n);
  }
  EXPECT_EQ(total_read, kWriteSize);
  EXPECT_EQ(received, expected);
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(AioTest, InteriorContextOffsetReturnsEinval) {
  aio_context_t ctx = 0;
  ASSERT_THAT(io_setup(4, &ctx), SyscallSucceeds());
  auto destroy_ctx = fit::defer([&] { EXPECT_THAT(io_destroy(ctx), SyscallSucceeds()); });

  const aio_context_t interior_ctx = ctx + 8;
  struct iocb cb = {};
  struct iocb* ptrs[1] = {&cb};
  struct io_event ev = {};

  EXPECT_THAT(io_submit(interior_ctx, 1, ptrs), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(io_getevents(interior_ctx, 0, 1, &ev, nullptr), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(io_cancel(interior_ctx, &cb, &ev), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(io_destroy(interior_ctx), SyscallFailsWithErrno(EINVAL));

  // Verify `ctx` itself was not destroyed or invalidated.
  EXPECT_THAT(io_getevents(ctx, 0, 1, &ev, nullptr), SyscallSucceedsWithValue(0));
}

TEST(AioTest, ContextNotInheritedAcrossFork) {
  aio_context_t ctx = 0;
  ASSERT_THAT(io_setup(4, &ctx), SyscallSucceeds());
  ASSERT_NE(ctx, aio_context_t{0});
  auto destroy_ctx = fit::defer([&] { EXPECT_THAT(io_destroy(ctx), SyscallSucceeds()); });

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t child_pid = helper.RunInForkedProcess([ctx] {
    struct iocb cb = {};
    struct iocb* ptrs[1] = {&cb};
    struct io_event ev = {};

    EXPECT_THAT(io_submit(ctx, 1, ptrs), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(io_getevents(ctx, 0, 1, &ev, nullptr), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(io_cancel(ctx, &cb, &ev), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(io_destroy(ctx), SyscallFailsWithErrno(EINVAL));
  });
  ASSERT_GT(child_pid, 0);
  ASSERT_TRUE(helper.WaitForChildren());

  // The parent's context remains intact after the child exits.
  struct io_event ev = {};
  EXPECT_THAT(io_getevents(ctx, 0, 1, &ev, nullptr), SyscallSucceedsWithValue(0));
}

TEST(AioTest, PReadNullBufferWithNonZeroLengthReturnsEfault) {
  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd.is_valid());
  constexpr std::string_view kPayload = "aio-pread-null-buffer-test";
  ASSERT_THAT(write(temp_fd.fd(), kPayload.data(), kPayload.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));

  aio_context_t ctx = 0;
  ASSERT_THAT(io_setup(4, &ctx), SyscallSucceeds());

  struct iocb cb = {};
  cb.aio_fildes = static_cast<uint32_t>(temp_fd.fd());
  cb.aio_lio_opcode = IOCB_CMD_PREAD;
  cb.aio_buf = 0;
  cb.aio_nbytes = kPayload.size();
  cb.aio_offset = 0;
  cb.aio_data = 0x3001;
  struct iocb* ptrs[1] = {&cb};

  ASSERT_THAT(io_submit(ctx, 1, ptrs), SyscallSucceedsWithValue(1));

  struct io_event ev = {};
  ASSERT_THAT(io_getevents(ctx, 1, 1, &ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(ev.data, 0x3001u);
  EXPECT_EQ(ev.res, -EFAULT);

  EXPECT_THAT(io_destroy(ctx), SyscallSucceeds());
}

TEST(AioTest, PReadVNullIovecHandling) {
  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd.is_valid());
  constexpr std::string_view kPayload = "aio-preadv-null-iovec-payload";
  ASSERT_THAT(write(temp_fd.fd(), kPayload.data(), kPayload.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));

  aio_context_t ctx = 0;
  ASSERT_THAT(io_setup(4, &ctx), SyscallSucceeds());

  // A NULL iovec with non-zero length completes with -EFAULT.
  struct iovec bad_iov[1] = {
      {.iov_base = nullptr, .iov_len = kPayload.size()},
  };
  struct iocb bad_cb = {};
  bad_cb.aio_fildes = static_cast<uint32_t>(temp_fd.fd());
  bad_cb.aio_lio_opcode = IOCB_CMD_PREADV;
  bad_cb.aio_buf = ToAioBuf(bad_iov);
  bad_cb.aio_nbytes = 1;
  bad_cb.aio_offset = 0;
  bad_cb.aio_data = 0x3002;
  struct iocb* bad_ptrs[1] = {&bad_cb};

  ASSERT_THAT(io_submit(ctx, 1, bad_ptrs), SyscallSucceedsWithValue(1));

  struct io_event bad_ev = {};
  ASSERT_THAT(io_getevents(ctx, 1, 1, &bad_ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(bad_ev.data, 0x3002u);
  EXPECT_EQ(bad_ev.res, -EFAULT);

  // Zero-length NULL and non-NULL iovecs followed by a valid destination buffer succeed.
  char placeholder = 0;
  std::string out(kPayload.size(), '\0');
  struct iovec good_iov[3] = {
      {.iov_base = nullptr, .iov_len = 0},
      {.iov_base = &placeholder, .iov_len = 0},
      {.iov_base = out.data(), .iov_len = out.size()},
  };
  struct iocb good_cb = {};
  good_cb.aio_fildes = static_cast<uint32_t>(temp_fd.fd());
  good_cb.aio_lio_opcode = IOCB_CMD_PREADV;
  good_cb.aio_buf = ToAioBuf(good_iov);
  good_cb.aio_nbytes = 3;
  good_cb.aio_offset = 0;
  good_cb.aio_data = 0x3003;
  struct iocb* good_ptrs[1] = {&good_cb};

  ASSERT_THAT(io_submit(ctx, 1, good_ptrs), SyscallSucceedsWithValue(1));

  struct io_event good_ev = {};
  ASSERT_THAT(io_getevents(ctx, 1, 1, &good_ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(good_ev.data, 0x3003u);
  EXPECT_EQ(good_ev.res, static_cast<int64_t>(kPayload.size()));
  EXPECT_EQ(out, kPayload);

  EXPECT_THAT(io_destroy(ctx), SyscallSucceeds());
}

TEST(AioTest, EventfdNotificationOnCompletion) {
  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd.is_valid());
  fbl::unique_fd efd(eventfd(0, EFD_NONBLOCK));
  ASSERT_TRUE(efd.is_valid());

  aio_context_t ctx = 0;
  ASSERT_THAT(io_setup(4, &ctx), SyscallSucceeds());

  const std::string payload = "aio-eventfd-notification";
  struct iocb write_cb = {};
  write_cb.aio_fildes = static_cast<uint32_t>(temp_fd.fd());
  write_cb.aio_lio_opcode = IOCB_CMD_PWRITE;
  write_cb.aio_buf = ToAioBuf(payload.data());
  write_cb.aio_nbytes = payload.size();
  write_cb.aio_offset = 0;
  write_cb.aio_data = 0x4001;
  write_cb.aio_flags = IOCB_FLAG_RESFD;
  write_cb.aio_resfd = static_cast<uint32_t>(efd.get());
  struct iocb* w_ptrs[1] = {&write_cb};
  ASSERT_THAT(io_submit(ctx, 1, w_ptrs), SyscallSucceedsWithValue(1));

  struct pollfd pfd = {
      .fd = efd.get(),
      .events = POLLIN,
      .revents = 0,
  };
  ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, -1)), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN);

  uint64_t counter = 0;
  ASSERT_THAT(read(efd.get(), &counter, sizeof(counter)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(counter))));
  EXPECT_EQ(counter, 1u);

  struct io_event w_ev = {};
  ASSERT_THAT(io_getevents(ctx, 0, 1, &w_ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(w_ev.data, 0x4001u);
  EXPECT_EQ(w_ev.res, static_cast<int64_t>(payload.size()));

  std::string read_buf(payload.size(), '\0');
  struct iocb read_cb = {};
  read_cb.aio_fildes = static_cast<uint32_t>(temp_fd.fd());
  read_cb.aio_lio_opcode = IOCB_CMD_PREAD;
  read_cb.aio_buf = ToAioBuf(read_buf.data());
  read_cb.aio_nbytes = read_buf.size();
  read_cb.aio_offset = 0;
  read_cb.aio_data = 0x4002;
  read_cb.aio_flags = IOCB_FLAG_RESFD;
  read_cb.aio_resfd = static_cast<uint32_t>(efd.get());
  struct iocb* r_ptrs[1] = {&read_cb};
  ASSERT_THAT(io_submit(ctx, 1, r_ptrs), SyscallSucceedsWithValue(1));

  pfd.revents = 0;
  ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, -1)), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN);

  counter = 0;
  ASSERT_THAT(read(efd.get(), &counter, sizeof(counter)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(counter))));
  EXPECT_EQ(counter, 1u);

  struct io_event r_ev = {};
  ASSERT_THAT(io_getevents(ctx, 0, 1, &r_ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(r_ev.data, 0x4002u);
  EXPECT_EQ(r_ev.res, static_cast<int64_t>(payload.size()));
  EXPECT_EQ(read_buf, payload);

  EXPECT_THAT(io_destroy(ctx), SyscallSucceeds());
}

TEST(AioTest, EventfdNotificationOverflowSaturates) {
  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd.is_valid());
  fbl::unique_fd efd(eventfd(0, EFD_NONBLOCK));
  ASSERT_TRUE(efd.is_valid());

  uint64_t initial = UINT64_MAX - 1;
  ASSERT_THAT(write(efd.get(), &initial, sizeof(initial)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(initial))));

  aio_context_t ctx = 0;
  ASSERT_THAT(io_setup(4, &ctx), SyscallSucceeds());

  const std::string payload = "aio-eventfd-overflow";
  struct iocb write_cb = {};
  write_cb.aio_fildes = static_cast<uint32_t>(temp_fd.fd());
  write_cb.aio_lio_opcode = IOCB_CMD_PWRITE;
  write_cb.aio_buf = ToAioBuf(payload.data());
  write_cb.aio_nbytes = payload.size();
  write_cb.aio_offset = 0;
  write_cb.aio_data = 0x4010;
  write_cb.aio_flags = IOCB_FLAG_RESFD;
  write_cb.aio_resfd = static_cast<uint32_t>(efd.get());
  struct iocb* ptrs[1] = {&write_cb};
  ASSERT_THAT(io_submit(ctx, 1, ptrs), SyscallSucceedsWithValue(1));

  // Wait for `POLLERR` directly because `POLLIN` is already set at `UINT64_MAX - 1` and
  // `io_getevents` can observe the completed event before `eventfd` is signaled.
  struct pollfd err_pfd = {
      .fd = efd.get(),
      .events = 0,
      .revents = 0,
  };
  ASSERT_THAT(HANDLE_EINTR(poll(&err_pfd, 1, -1)), SyscallSucceedsWithValue(1));
  EXPECT_EQ(err_pfd.revents, POLLERR);

  struct io_event ev = {};
  ASSERT_THAT(io_getevents(ctx, 0, 1, &ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(ev.data, 0x4010u);
  EXPECT_EQ(ev.res, static_cast<int64_t>(payload.size()));

  struct pollfd pfd = {
      .fd = efd.get(),
      .events = POLLIN | POLLOUT,
      .revents = 0,
  };
  ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN | POLLERR);

  uint64_t zero = 0;
  EXPECT_THAT(write(efd.get(), &zero, sizeof(zero)), SyscallFailsWithErrno(EAGAIN));
  uint64_t one = 1;
  EXPECT_THAT(write(efd.get(), &one, sizeof(one)), SyscallFailsWithErrno(EAGAIN));

  uint64_t counter = 0;
  ASSERT_THAT(read(efd.get(), &counter, sizeof(counter)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(counter))));
  EXPECT_EQ(counter, UINT64_MAX);

  pfd.revents = 0;
  ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLOUT);

  EXPECT_THAT(io_destroy(ctx), SyscallSucceeds());
}

TEST(AioTest, IoCancelAndIoDestroy) {
  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd.is_valid());
  constexpr std::string_view kPayload = "cancel-check";
  ASSERT_THAT(write(temp_fd.fd(), kPayload.data(), kPayload.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));

  aio_context_t ctx = 0;
  ASSERT_THAT(io_setup(8, &ctx), SyscallSucceeds());

  // Canceling an already-completed operation or an invalid context fails with EINVAL.
  std::string buf(kPayload.size(), '\0');
  struct iocb completed_cb = {};
  completed_cb.aio_fildes = static_cast<uint32_t>(temp_fd.fd());
  completed_cb.aio_lio_opcode = IOCB_CMD_PREAD;
  completed_cb.aio_buf = ToAioBuf(buf.data());
  completed_cb.aio_nbytes = buf.size();
  completed_cb.aio_offset = 0;
  completed_cb.aio_data = 0x5001;
  struct iocb* ptrs[1] = {&completed_cb};
  ASSERT_THAT(io_submit(ctx, 1, ptrs), SyscallSucceedsWithValue(1));

  struct io_event ev = {};
  ASSERT_THAT(io_getevents(ctx, 1, 1, &ev, nullptr), SyscallSucceedsWithValue(1));
  EXPECT_EQ(ev.res, static_cast<int64_t>(kPayload.size()));

  struct io_event cancel_ev = {};
  EXPECT_THAT(io_cancel(ctx, &completed_cb, &cancel_ev), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(io_cancel(0, &completed_cb, &cancel_ev), SyscallFailsWithErrno(EINVAL));

  if (test_helper::IsStarnix()) {
    // On Starnix, submit two reads on an empty blocking pipe: the first blocks the read worker,
    // allowing `io_cancel` to cancel the second queued read and `io_destroy` to cancel the
    // blocked read without hanging.
    test_helper::ScopedPipe pipe_fds;
    char read1[16] = {};
    char read2[16] = {};
    struct iocb cb1 = {};
    cb1.aio_fildes = static_cast<uint32_t>(pipe_fds.ReadSide().get());
    cb1.aio_lio_opcode = IOCB_CMD_PREAD;
    cb1.aio_buf = ToAioBuf(read1);
    cb1.aio_nbytes = sizeof(read1);
    cb1.aio_data = 0x5002;

    fbl::unique_fd event_fd(eventfd(0, EFD_NONBLOCK));
    ASSERT_TRUE(event_fd.is_valid()) << strerror(errno);

    struct iocb cb2 = {};
    cb2.aio_fildes = static_cast<uint32_t>(pipe_fds.ReadSide().get());
    cb2.aio_lio_opcode = IOCB_CMD_PREAD;
    cb2.aio_buf = ToAioBuf(read2);
    cb2.aio_nbytes = sizeof(read2);
    cb2.aio_data = 0x5003;
    cb2.aio_flags = IOCB_FLAG_RESFD;
    cb2.aio_resfd = static_cast<uint32_t>(event_fd.get());

    struct iocb* pipe_ptrs[2] = {&cb1, &cb2};
    ASSERT_THAT(io_submit(ctx, 2, pipe_ptrs), SyscallSucceedsWithValue(2));
    EXPECT_THAT(io_cancel(ctx, &cb2, &cancel_ev), SyscallFailsWithErrno(EINPROGRESS));
    EXPECT_THAT(io_cancel(ctx, &cb2, &cancel_ev), SyscallFailsWithErrno(EINVAL));
    struct io_event canceled_ev = {};
    ASSERT_THAT(io_getevents(ctx, 1, 1, &canceled_ev, nullptr), SyscallSucceedsWithValue(1));
    EXPECT_EQ(canceled_ev.data, uint64_t{0x5003});
    EXPECT_EQ(canceled_ev.obj, ToAioBuf(&cb2));
    EXPECT_EQ(canceled_ev.res, static_cast<int64_t>(-ECANCELED));
    uint64_t eventfd_value = 0;
    ASSERT_THAT(read(event_fd.get(), &eventfd_value, sizeof(eventfd_value)),
                SyscallSucceedsWithValue(sizeof(eventfd_value)));
    EXPECT_EQ(eventfd_value, uint64_t{1});
  }

  EXPECT_THAT(io_destroy(ctx), SyscallSucceeds());
}

}  // namespace
