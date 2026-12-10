// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <unistd.h>

#include <cstring>
#include <string>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/test_helper.h"

TEST(ReadWriteTest, preadv_pwritev) {
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  // Add some data to the file and seek back to the beginning so we know the offset took effect.
  constexpr int kOffset = 7;
  const char kOffsetBuffer[kOffset + 1] = "zzzzzzz";
  EXPECT_EQ(kOffset, HANDLE_EINTR(write(temp_file.fd(), kOffsetBuffer, kOffset)));

  constexpr size_t kWriteBufferSize = 32;
  char kWriteBuffer[kWriteBufferSize + 1] = "aaaaaaaabbbbbbbbccccccccdddddddd";

  struct iovec iov[] = {
      {
          .iov_base = &kWriteBuffer[8],  // Pick 8 b's.
          .iov_len = 8,
      },
      {
          .iov_base = &kWriteBuffer[0],  // a's followed by b's
          .iov_len = 16,
      },
      {
          .iov_base = &kWriteBuffer[16],  // c's followed by d's.
          .iov_len = 16,
      },
  };

  // Technically this can do partial writes but our implementation doesn't support this.
  constexpr ssize_t kExpectedSize = 40;
  ssize_t result = HANDLE_EINTR(pwritev(temp_file.fd(), iov, std::size(iov), kOffset));
  EXPECT_EQ(kExpectedSize, result);

  lseek(temp_file.fd(), 0, SEEK_SET);

  // Generate read the vector using the same offsets as above, but pointing into the read buffer.
  char read_buffer[kWriteBufferSize + 1] = {0};
  iov[0].iov_base = &read_buffer[8];
  iov[1].iov_base = &read_buffer[0];
  iov[2].iov_base = &read_buffer[16];
  result = HANDLE_EINTR(preadv(temp_file.fd(), iov, std::size(iov), kOffset));
  EXPECT_EQ(kExpectedSize, result);

  read_buffer[kWriteBufferSize] = 0;  // Null terminate input for comparison.
  EXPECT_STREQ(read_buffer, kWriteBuffer);
}

// TODO(https://fxbug.dev/42068846) implement partial read/write support (we'll
// also need tests for read(), writev(), and readv()).
TEST(ReadWriteTest, DISABLED_PartialWrite) {
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  // Allocate 2 pages and remove permission from the second.
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t size = 2 * page_size;
  auto mapping =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(size, PROT_READ));

  void* bad_addr = mapping.at(page_size);
  ASSERT_EQ(0, mprotect(bad_addr, page_size, PROT_NONE));

  // Complete bad write.
  errno = 0;
  ssize_t sresult = write(temp_file.fd(), bad_addr, 2);
  EXPECT_EQ(-1, sresult);
  EXPECT_EQ(EFAULT, errno);

  // Partial write, should write the first page and stop on the (invalid) second one.
  errno = 0;
  sresult = write(temp_file.fd(), mapping.mapping(), size);
  EXPECT_EQ(ssize_t(page_size), sresult);
  EXPECT_EQ(0, errno);

  // The seek offset should reflect the last partial write.
  off_t off = lseek(temp_file.fd(), 0, SEEK_CUR);
  EXPECT_EQ(off_t(page_size), off);
}

TEST(ReadWriteTest, PwriteOAppendAtomicity) {
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  int flags = fcntl(temp_file.fd(), F_GETFL);
  ASSERT_NE(flags, -1);
  ASSERT_EQ(fcntl(temp_file.fd(), F_SETFL, flags | O_APPEND), 0);

  constexpr size_t kNumThreads = 100;
  constexpr size_t kWriteSize = 1000;
  constexpr size_t kNumWrites = 10;
  std::vector<std::thread> threads;

  for (size_t i = 0; i < kNumThreads; ++i) {
    threads.emplace_back([fd = temp_file.fd(), i]() {
      char buf[kWriteSize];
      memset(buf, static_cast<int>('a' + i), kWriteSize);
      for (size_t j = 0; j < kNumWrites; ++j) {
        ssize_t written = pwrite(fd, buf, kWriteSize, 0);
        EXPECT_EQ(written, static_cast<ssize_t>(kWriteSize));
      }
    });
  }

  for (auto& t : threads) {
    t.join();
  }

  // Check file size. If atomicity fails, size will likely be less than expected.
  struct stat st;
  ASSERT_EQ(fstat(temp_file.fd(), &st), 0);
  EXPECT_EQ(st.st_size, static_cast<off_t>(kNumThreads * kWriteSize * kNumWrites));
}

// This test is somewhat best-effort; it won't reliably fail, necessarily.
// It attempts to verify the atomicity of concurrent write and truncate operations
// on an O_APPEND file by spawning multiple writer and truncater threads and
// checking if holes are created in the file.
TEST(ReadWriteTest, TruncateWriteAtomicity) {
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  int fd = temp_file.fd();
  int flags = fcntl(fd, F_GETFL);
  ASSERT_NE(flags, -1);
  ASSERT_EQ(fcntl(fd, F_SETFL, flags | O_APPEND), 0);

  // Write some initial data.
  constexpr size_t kBufferSize = 1000;
  char buf[kBufferSize];
  memset(buf, 'A', kBufferSize);
  ASSERT_EQ(write(fd, buf, kBufferSize), static_cast<ssize_t>(kBufferSize));

  constexpr size_t kNumIterations = 1000;
  constexpr size_t kNumThreads = 10;
  std::vector<std::thread> writers;
  std::vector<std::thread> truncaters;

  for (size_t i = 0; i < kNumThreads; ++i) {
    writers.emplace_back([fd, buf]() {
      for (size_t j = 0; j < kNumIterations; ++j) {
        HANDLE_EINTR(write(fd, buf, kBufferSize));
      }
    });
    truncaters.emplace_back([fd]() {
      for (size_t j = 0; j < kNumIterations; ++j) {
        HANDLE_EINTR(ftruncate(fd, 0));
      }
    });
  }

  for (auto& t : writers)
    t.join();
  for (auto& t : truncaters)
    t.join();

  // Check if the file contains holes.
  lseek(fd, 0, SEEK_SET);
  char read_buf[kBufferSize];
  ssize_t n = read(fd, read_buf, kBufferSize);
  if (n > 0) {
    EXPECT_NE(read_buf[0], 0) << "Found hole at beginning of file!";
  }
}

TEST(ReadWriteTest, WriteOSyncAndODSyncRegularFifoAndDevNull) {
  test_helper::ScopedTempDir temp_dir;
  constexpr char kPayload[] = "sync-test";
  constexpr size_t kPayloadLen = sizeof(kPayload) - 1;

  for (int sync_flag : {O_SYNC, O_DSYNC}) {
    // Regular file.
    std::string reg_path = temp_dir.path() + "/reg_" + std::to_string(sync_flag);
    fbl::unique_fd reg_fd(open(reg_path.c_str(), O_CREAT | O_RDWR | sync_flag, 0600));
    ASSERT_TRUE(reg_fd.is_valid()) << strerror(errno);
    EXPECT_EQ(write(reg_fd.get(), kPayload, 0), 0);
    EXPECT_EQ(write(reg_fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));

    char buf[kPayloadLen] = {};
    ASSERT_EQ(pread(reg_fd.get(), buf, kPayloadLen, 0), static_cast<ssize_t>(kPayloadLen));
    EXPECT_EQ(memcmp(buf, kPayload, kPayloadLen), 0);

    // FIFO (ignores O_SYNC / O_DSYNC rather than failing with EINVAL).
    std::string fifo_path = temp_dir.path() + "/fifo_" + std::to_string(sync_flag);
    ASSERT_EQ(mkfifo(fifo_path.c_str(), 0600), 0) << strerror(errno);
    fbl::unique_fd fifo_r(open(fifo_path.c_str(), O_RDONLY | O_NONBLOCK));
    ASSERT_TRUE(fifo_r.is_valid()) << strerror(errno);
    fbl::unique_fd fifo_w(open(fifo_path.c_str(), O_WRONLY | sync_flag));
    ASSERT_TRUE(fifo_w.is_valid()) << strerror(errno);
    EXPECT_EQ(write(fifo_w.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));

    char fifo_buf[kPayloadLen] = {};
    ASSERT_EQ(read(fifo_r.get(), fifo_buf, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
    EXPECT_EQ(memcmp(fifo_buf, kPayload, kPayloadLen), 0);

    // /dev/null (character device ignores O_SYNC / O_DSYNC).
    fbl::unique_fd null_fd(open("/dev/null", O_WRONLY | sync_flag));
    ASSERT_TRUE(null_fd.is_valid()) << strerror(errno);
    EXPECT_EQ(write(null_fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
  }
}
