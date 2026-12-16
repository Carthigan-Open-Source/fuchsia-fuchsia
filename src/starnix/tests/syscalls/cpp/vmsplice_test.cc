// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

#include <atomic>
#include <barrier>
#include <cstdlib>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/files/file_descriptor.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "test_helper.h"

#ifndef MADV_FREE
#define MADV_FREE 8
#endif

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

#ifndef MREMAP_DONTUNMAP
#define MREMAP_DONTUNMAP 4
#endif

namespace {

constexpr size_t kNumPipeEndsCount = 2;

void MakePipe(fbl::unique_fd (&fds)[kNumPipeEndsCount]) {
  int raw_fds[kNumPipeEndsCount] = {};
  ASSERT_EQ(pipe(raw_fds), 0) << strerror(errno);
  for (size_t i = 0; i < kNumPipeEndsCount; ++i) {
    fds[i] = fbl::unique_fd(raw_fds[i]);
    ASSERT_TRUE(fds[i]);
  }
}

TEST(VmspliceTest, VmspliceReadClosedPipe) {
  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  ASSERT_EQ(fds[1].reset(), 0) << strerror(errno);
  char buffer[4096] = {};
  iovec iov = {
      .iov_base = buffer,
      .iov_len = sizeof(buffer),
  };
  ASSERT_EQ(vmsplice(fds[0].get(), &iov, 1, SPLICE_F_NONBLOCK), 0) << strerror(errno);
  ASSERT_EQ(vmsplice(fds[0].get(), &iov, 1, 0), 0) << strerror(errno);
}

TEST(VmspliceTest, VmspliceWriteClosedPipe) {
  constexpr int kRetCode = 42;
  EXPECT_EXIT(([]() {
                test_helper::ScopedSigAction scoped_sigpipe(SIGPIPE, SIG_IGN);

                fbl::unique_fd fds[kNumPipeEndsCount];
                ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
                ASSERT_EQ(fds[0].reset(), 0) << strerror(errno);
                char buffer[4096] = {};
                iovec iov = {
                    .iov_base = buffer,
                    .iov_len = sizeof(buffer),
                };
                ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, SPLICE_F_NONBLOCK), -1);
                ASSERT_EQ(errno, EPIPE);
                ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), -1);
                ASSERT_EQ(errno, EPIPE);
                exit(kRetCode);
              })(),
              testing::ExitedWithCode(kRetCode), "");
}

TEST(VmspliceTest, ModifyBufferInPipe) {
  constexpr char kInitialByte = 'A';
  constexpr char kModifiedByte = 'B';

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  // Volatile to let the compiler know not to optimize out the final write we
  // perform to `write_buffer` which is never directly read here.
  volatile char write_buffer[10];
  std::fill_n(&write_buffer[0], std::size(write_buffer), kInitialByte);
  {
    iovec iov = {
        .iov_base = const_cast<char*>(write_buffer),
        .iov_len = sizeof(write_buffer),
    };
    ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), static_cast<ssize_t>(sizeof(write_buffer)))
        << strerror(errno);
  }
  std::fill_n(&write_buffer[0], std::size(write_buffer), kModifiedByte);

  char read_buffer[sizeof(write_buffer)] = {};
  ASSERT_EQ(read(fds[0].get(), read_buffer, sizeof(read_buffer)),
            static_cast<ssize_t>(sizeof(read_buffer)))
      << strerror(errno);
  EXPECT_THAT(read_buffer, testing::Each(kModifiedByte));
}

TEST(VmspliceTest, ForkWithBufferInPipe) {
  constexpr char kParentInitialByte = 'A';
  constexpr char kParentModifiedByte = 'B';
  constexpr char kChildInitialByte = 'C';
  constexpr char kChildModifiedByte = 'D';
  constexpr size_t kBufSize = 10;

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));

  fbl::unique_fd child_to_parent_pipe_fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(child_to_parent_pipe_fds));
  fbl::unique_fd parent_to_child_pipe_fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(parent_to_child_pipe_fds));

  auto signal_peer = [](const fbl::unique_fd& fd) {
    constexpr char kByte = 1;
    ASSERT_EQ(write(fd.get(), &kByte, sizeof(kByte)), static_cast<ssize_t>(sizeof(kByte)))
        << strerror(errno);
  };

  auto wait_for_peer = [](const fbl::unique_fd& fd) {
    char byte;
    ASSERT_EQ(read(fd.get(), &byte, sizeof(byte)), static_cast<ssize_t>(sizeof(byte)))
        << strerror(errno);
  };

  auto do_write = [&](const char initial_byte, const char modified_byte,
                      const fbl::unique_fd& signal_fd, const fbl::unique_fd& wait_fd) {
    // Volatile to let the compiler know not to optimize out the final write we
    // perform to `write_buffer` which is never directly read here.
    volatile char* write_buffer = reinterpret_cast<volatile char*>(
        mmap(nullptr, kBufSize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
    auto unmap_write_buffer = fit::defer([&]() {
      EXPECT_EQ(munmap(const_cast<char*>(write_buffer), kBufSize), 0) << strerror(errno);
    });
    std::fill_n(write_buffer, kBufSize, initial_byte);
    iovec iov = {
        .iov_base = const_cast<char*>(write_buffer),
        .iov_len = kBufSize,
    };
    ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), static_cast<ssize_t>(kBufSize))
        << strerror(errno);
    ASSERT_NO_FATAL_FAILURE(signal_peer(signal_fd));

    // Wait for the peer to wmsplice a payload before we modify our payload.
    ASSERT_NO_FATAL_FAILURE(wait_for_peer(wait_fd));
    std::fill_n(write_buffer, kBufSize, modified_byte);
  };

  auto do_read = [&](const char peer_expected_byte) {
    char read_buffer[kBufSize] = {};
    ASSERT_EQ(read(fds[0].get(), read_buffer, sizeof(read_buffer)),
              static_cast<ssize_t>(sizeof(read_buffer)))
        << strerror(errno);
    EXPECT_THAT(read_buffer, testing::Each(peer_expected_byte));
  };

  // Flow of the test which lets a parent and child vmsplice/modify payloads
  // to the same pipe then make sure that they are able to observe their peer's
  // modified payloads:
  //   - Child starts blocked.
  //   - Parent vmsplice, unblock child vmsplice, blocked to modify.
  //   - Child vmsplice, unblock parent modify, blocked to modify.
  //   - Parent modify, unblock child modify, blocked to read.
  //   - Child modify, do read, unblock parent read.
  //   - Parent do read.

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    // Wait for parent to write first.
    ASSERT_NO_FATAL_FAILURE(wait_for_peer(parent_to_child_pipe_fds[0]));

    ASSERT_NO_FATAL_FAILURE(do_write(kChildInitialByte, kChildModifiedByte,
                                     child_to_parent_pipe_fds[1], parent_to_child_pipe_fds[0]));
    ASSERT_NO_FATAL_FAILURE(do_read(kParentModifiedByte));
    ASSERT_NO_FATAL_FAILURE(signal_peer(child_to_parent_pipe_fds[1]));
  });

  ASSERT_NO_FATAL_FAILURE(do_write(kParentInitialByte, kParentModifiedByte,
                                   parent_to_child_pipe_fds[1], child_to_parent_pipe_fds[0]));
  // Unblock the child from modifying the vmspliced payload.
  ASSERT_NO_FATAL_FAILURE(signal_peer(parent_to_child_pipe_fds[1]));
  // Wait for the child to read first.
  ASSERT_NO_FATAL_FAILURE(wait_for_peer(child_to_parent_pipe_fds[0]));
  ASSERT_NO_FATAL_FAILURE(do_read(kChildModifiedByte));
}

TEST(VmspliceTest, FileInPipe) {
  constexpr char kInitialByte = 'A';
  constexpr char kFirstModifiedByte = 'B';
  constexpr char kLastModifiedByte = 'C';
  constexpr size_t kFileSize = 10;

  char path[] = "/tmp/tmpfile.XXXXXX";
  fbl::unique_fd tmp_file = fbl::unique_fd(mkstemp(path));
  ASSERT_TRUE(tmp_file) << strerror(errno);

  auto write_to_file = [&](const fbl::unique_fd& fd, char c) {
    char write_buf[kFileSize];
    std::fill_n(&write_buf[0], std::size(write_buf), c);
    ASSERT_EQ(pwrite(fd.get(), write_buf, sizeof(write_buf), 0),
              static_cast<ssize_t>(sizeof(write_buf)))
        << strerror(errno);
  };
  ASSERT_NO_FATAL_FAILURE(write_to_file(tmp_file, kInitialByte));

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  {
    void* write_buffer = mmap(nullptr, kFileSize, PROT_READ, MAP_PRIVATE, tmp_file.get(), 0);
    ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
    auto unmap_write_buffer =
        fit::defer([&]() { EXPECT_EQ(munmap(write_buffer, kFileSize), 0) << strerror(errno); });

    iovec iov = {
        .iov_base = write_buffer,
        .iov_len = kFileSize,
    };
    for (int i = 0; i < 6; ++i) {
      ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), static_cast<ssize_t>(kFileSize))
          << strerror(errno);
    }
  }

  auto read_from_file = [&](const fbl::unique_fd& fd, char c) {
    char read_buffer[kFileSize] = {};
    ASSERT_EQ(read(fd.get(), read_buffer, sizeof(read_buffer)),
              static_cast<ssize_t>(sizeof(read_buffer)))
        << strerror(errno);
    EXPECT_THAT(read_buffer, testing::Each(c));
  };
  ASSERT_NO_FATAL_FAILURE(read_from_file(fds[0], kInitialByte));

  // Update the file contents and expect that the payload sitting in the pipe
  // reflects the write, even after the FD is closed.
  ASSERT_NO_FATAL_FAILURE(write_to_file(tmp_file, kFirstModifiedByte));
  ASSERT_NO_FATAL_FAILURE(read_from_file(fds[0], kFirstModifiedByte));
  tmp_file.reset();
  ASSERT_NO_FATAL_FAILURE(read_from_file(fds[0], kFirstModifiedByte));

  // Update the file contents through a new FD, and expect that the payload
  // sitting in the pipe reflects the write, even after the FD is closed.
  tmp_file = fbl::unique_fd(open(path, O_WRONLY));
  ASSERT_TRUE(tmp_file) << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(write_to_file(tmp_file, kLastModifiedByte));
  ASSERT_NO_FATAL_FAILURE(read_from_file(fds[0], kLastModifiedByte));
  tmp_file.reset();
  ASSERT_NO_FATAL_FAILURE(read_from_file(fds[0], kLastModifiedByte));

  // Remove the file and expect the payload sitting in the pipe to still be
  // valid for reading. This implies that pages allocated for a file will
  // be kept in memory, even after the file is removed, while it sits in the
  // pipe.
  ASSERT_EQ(remove(path), 0) << strerror(errno);
  ASSERT_EQ(access(path, 0), -1);
  ASSERT_EQ(errno, ENOENT);
  ASSERT_NO_FATAL_FAILURE(read_from_file(fds[0], kLastModifiedByte));
}

TEST(VmspliceTest, UnmapBufferInPipe) {
  constexpr size_t kMmapSize = 4096;
  constexpr char kInitialByte = 'A';
  constexpr char kModifiedByte = 'B';

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  {
    // Volatile to let the compiler know not to optimize out the final write we
    // perform to `write_buffer` which is never directly read here.
    volatile char* write_buffer = reinterpret_cast<volatile char*>(
        mmap(nullptr, kMmapSize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
    auto unmap_write_buffer = fit::defer([&]() {
      EXPECT_EQ(munmap(const_cast<char*>(write_buffer), kMmapSize), 0) << strerror(errno);
    });
    std::fill_n(write_buffer, kMmapSize, kInitialByte);
    {
      iovec iov = {
          .iov_base = const_cast<char*>(write_buffer),
          .iov_len = kMmapSize,
      };
      ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), static_cast<ssize_t>(kMmapSize))
          << strerror(errno);
    }
    std::fill_n(write_buffer, kMmapSize, kModifiedByte);
  }

  char read_buffer[kMmapSize] = {};
  ASSERT_EQ(read(fds[0].get(), read_buffer, sizeof(read_buffer)),
            static_cast<ssize_t>(sizeof(read_buffer)))
      << strerror(errno);
  EXPECT_THAT(read_buffer, testing::Each(kModifiedByte));
}

TEST(VmspliceTest, UnmapBufferInPipeThenMapInPlace) {
  constexpr size_t kMmapSize = 4096;
  constexpr char kInitialByte = 'A';
  constexpr char kModifiedByte = 'B';

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  // Volatile to let the compiler know not to optimize out the final write we
  // perform to `write_buffer` which is never directly read here.
  volatile char* write_buffer = reinterpret_cast<volatile char*>(
      mmap(nullptr, kMmapSize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  {
    ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
    auto unmap_write_buffer = fit::defer([&]() {
      EXPECT_EQ(munmap(const_cast<char*>(write_buffer), kMmapSize), 0) << strerror(errno);
    });
    std::fill_n(write_buffer, kMmapSize, kInitialByte);
    {
      iovec iov = {
          .iov_base = const_cast<char*>(write_buffer),
          .iov_len = kMmapSize,
      };
      ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), static_cast<ssize_t>(kMmapSize))
          << strerror(errno);
    }
    std::fill_n(write_buffer, kMmapSize, kModifiedByte);
  }

  {
    // Volatile to let the compiler know not to optimize out the final write we
    // perform to `write_buffer_new` which is never read here.
    volatile char* write_buffer_new = reinterpret_cast<volatile char*>(
        mmap(const_cast<char*>(write_buffer), kMmapSize, PROT_READ | PROT_WRITE,
             MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0));
    ASSERT_NE(write_buffer_new, MAP_FAILED) << strerror(errno);
    ASSERT_EQ(write_buffer, write_buffer_new);
    auto unmap_write_buffer_new = fit::defer([&]() {
      EXPECT_EQ(munmap(const_cast<char*>(write_buffer_new), kMmapSize), 0) << strerror(errno);
    });
    std::fill_n(write_buffer_new, kMmapSize, kInitialByte);
  }

  char read_buffer[kMmapSize] = {};
  ASSERT_EQ(read(fds[0].get(), read_buffer, sizeof(read_buffer)),
            static_cast<ssize_t>(sizeof(read_buffer)))
      << strerror(errno);
  EXPECT_THAT(read_buffer, testing::Each(kModifiedByte));
}

class VmspliceRemapNewMemoryOverBufferInPipeTest : public testing::TestWithParam<bool> {};

TEST_P(VmspliceRemapNewMemoryOverBufferInPipeTest, RemapNewMemoryOverBufferInPipe) {
  constexpr char kInitialByte = 'A';
  constexpr char kModifiedByte = 'B';
  constexpr size_t kMmapSize = 4096;

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  // Volatile to let the compiler know not to optimize out the final write we
  // perform to `write_buffer` which is never read here.
  volatile char* write_buffer = reinterpret_cast<volatile char*>(
      mmap(nullptr, kMmapSize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
  auto unmap_write_buffer = fit::defer([&]() {
    EXPECT_EQ(munmap(const_cast<char*>(write_buffer), kMmapSize), 0) << strerror(errno);
  });
  std::fill_n(write_buffer, kMmapSize, kInitialByte);
  {
    iovec iov = {
        .iov_base = const_cast<char*>(write_buffer),
        .iov_len = kMmapSize,
    };
    ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), static_cast<ssize_t>(kMmapSize))
        << strerror(errno);
  }

  {
    // Volatile to let the compiler know not to optimize out the final write we
    // perform to `write_buffer_new` which is never read here.
    volatile char* write_buffer_new = reinterpret_cast<volatile char*>(
        mmap(nullptr, kMmapSize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    ASSERT_NE(write_buffer_new, MAP_FAILED) << strerror(errno);
    ASSERT_NE(write_buffer_new, write_buffer);
    auto unmap_write_buffer_new = fit::defer([&]() {
      EXPECT_EQ(munmap(const_cast<char*>(write_buffer_new), kMmapSize), 0) << strerror(errno);
    });
    std::fill_n(write_buffer_new, kMmapSize, kModifiedByte);

    void* remapped_addr = mremap(const_cast<char*>(write_buffer_new), kMmapSize, kMmapSize,
                                 MREMAP_MAYMOVE | MREMAP_FIXED, const_cast<char*>(write_buffer));
    ASSERT_NE(remapped_addr, MAP_FAILED) << strerror(errno);
    ASSERT_EQ(remapped_addr, write_buffer);
    // The unmapping will be handled by `unmap_write_buffer`.
    unmap_write_buffer_new.cancel();
  }

  if (GetParam()) {
    // This write is performed on the _new_ mapping, not the old one which is
    // "shared" with the paylaod sitting in the pipe buffer. Even though we no
    // longer hold a reference to the private anon mapping, the kernel continues
    // to keep it alive until it is read from the pipe.
    std::fill_n(write_buffer, kMmapSize, kModifiedByte);
  }

  char read_buffer[kMmapSize] = {};
  ASSERT_EQ(read(fds[0].get(), read_buffer, sizeof(read_buffer)),
            static_cast<ssize_t>(sizeof(read_buffer)))
      << strerror(errno);
  EXPECT_THAT(read_buffer, testing::Each(kInitialByte));
}

void AliasSharedMapping(volatile char* addr, size_t size, volatile char** alias) {
  // First allocate a mapping that will accommodate our alias mapping. This is
  // where the original mapping will alias from.
  void* remap_target = mmap(nullptr, size, 0, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(remap_target, MAP_FAILED) << strerror(errno);
  // The aliased mapping obviously can't be the same as our original mapping.
  ASSERT_NE(remap_target, addr);
  auto unmap_remap_target =
      fit::defer([&]() { EXPECT_EQ(munmap(remap_target, size), 0) << strerror(errno); });

  void* remapped_addr =
      mremap(const_cast<char*>(addr), 0, size, MREMAP_MAYMOVE | MREMAP_FIXED, remap_target);
  ASSERT_NE(remapped_addr, MAP_FAILED) << strerror(errno);
  ASSERT_EQ(remapped_addr, remap_target);

  unmap_remap_target.cancel();
  *alias = reinterpret_cast<volatile char*>(remapped_addr);
}

INSTANTIATE_TEST_SUITE_P(VmspliceTest, VmspliceRemapNewMemoryOverBufferInPipeTest,
                         testing::Values(true, false));

TEST(VmspliceTest, RemapSharedBufferInPipeThenModify) {
  constexpr char kInitialByte = 'A';
  constexpr char kModifiedByte = 'B';
  constexpr size_t kMmapSize = 4096;

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  // Volatile to let the compiler know not to optimize out the final write we
  // perform to `write_buffer` which is never read here.
  volatile char* write_buffer = reinterpret_cast<volatile char*>(
      mmap(nullptr, kMmapSize, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
  auto unmap_write_buffer = fit::defer([&]() {
    EXPECT_EQ(munmap(const_cast<char*>(write_buffer), kMmapSize), 0) << strerror(errno);
  });
  std::fill_n(write_buffer, kMmapSize, kInitialByte);
  {
    iovec iov = {
        .iov_base = const_cast<char*>(write_buffer),
        .iov_len = kMmapSize,
    };
    ASSERT_EQ(vmsplice(fds[1].get(), &iov, 1, 0), static_cast<ssize_t>(kMmapSize))
        << strerror(errno);
  }

  {
    // Volatile to let the compiler know not to optimize out the final write we
    // perform to `write_buffer_new` which is never read here.
    volatile char* write_buffer_new;
    ASSERT_NO_FATAL_FAILURE(AliasSharedMapping(write_buffer, kMmapSize, &write_buffer_new));
    auto unmap_write_buffer_new = fit::defer([&]() {
      EXPECT_EQ(munmap(const_cast<char*>(write_buffer_new), kMmapSize), 0) << strerror(errno);
    });

    // `write_buffer_new` and `write_buffer` should point to the same memory even
    // though they are different virtual addresses.
    ASSERT_NE(write_buffer_new, write_buffer);
    std::fill_n(write_buffer_new, kMmapSize, kModifiedByte);
    std::for_each_n(write_buffer, kMmapSize, [&](char b) { EXPECT_EQ(b, kModifiedByte); });
  }

  char read_buffer[kMmapSize] = {};
  ASSERT_EQ(read(fds[0].get(), read_buffer, sizeof(read_buffer)),
            static_cast<ssize_t>(sizeof(read_buffer)))
      << strerror(errno);
  EXPECT_THAT(read_buffer, testing::Each(kModifiedByte));
}

template <typename U>
void VmspliceUnmapThenModify(fbl::unique_fd& fd, volatile char* addr, volatile char* other_addr,
                             size_t size, char new_byte, U& unmap) {
  iovec iov = {
      .iov_base = const_cast<char*>(addr),
      .iov_len = size,
  };
  ASSERT_EQ(vmsplice(fd.get(), &iov, 1, 0), static_cast<ssize_t>(size)) << strerror(errno);
  unmap.call();
  std::fill_n(other_addr, size, new_byte);
}

class VmspliceUnmapBufferAfterVmsplicingRemappedBufferTest : public testing::TestWithParam<bool> {};

TEST_P(VmspliceUnmapBufferAfterVmsplicingRemappedBufferTest,
       UnmapBufferAfterVmsplicingRemappedBuffer) {
  constexpr char kInitialByte = 'A';
  constexpr char kModifiedByte = 'B';
  constexpr size_t kMmapSize = 4096;

  fbl::unique_fd fds[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(fds));
  // Volatile to let the compiler know not to optimize out the final write we
  // perform to `write_buffer` which is never read here.
  volatile char* write_buffer = reinterpret_cast<volatile char*>(
      mmap(nullptr, kMmapSize, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
  auto unmap_write_buffer = fit::defer([&]() {
    EXPECT_EQ(munmap(const_cast<char*>(write_buffer), kMmapSize), 0) << strerror(errno);
  });
  std::fill_n(write_buffer, kMmapSize, kInitialByte);

  // Volatile to let the compiler know not to optimize out the final write we
  // perform to `write_buffer_new` which is never read here.
  volatile char* write_buffer_new;
  ASSERT_NO_FATAL_FAILURE(AliasSharedMapping(write_buffer, kMmapSize, &write_buffer_new));
  auto unmap_write_buffer_new = fit::defer([&]() {
    EXPECT_EQ(munmap(const_cast<char*>(write_buffer_new), kMmapSize), 0) << strerror(errno);
  });

  // `write_buffer_new` and `write_buffer` should point to the same memory even
  // though they are different virtual addresses.
  ASSERT_NE(write_buffer_new, write_buffer);
  std::for_each_n(write_buffer_new, kMmapSize, [&](char b) { EXPECT_EQ(b, kInitialByte); });

  // Vmsplice one of the mappings, unmap the vmspliced region then modify the memory
  // through the other region.
  if (GetParam()) {
    ASSERT_NO_FATAL_FAILURE(VmspliceUnmapThenModify(fds[1], write_buffer, write_buffer_new,
                                                    kMmapSize, kModifiedByte, unmap_write_buffer));
  } else {
    ASSERT_NO_FATAL_FAILURE(VmspliceUnmapThenModify(
        fds[1], write_buffer_new, write_buffer, kMmapSize, kModifiedByte, unmap_write_buffer_new));
  }

  char read_buffer[kMmapSize] = {};
  ASSERT_EQ(read(fds[0].get(), read_buffer, sizeof(read_buffer)),
            static_cast<ssize_t>(sizeof(read_buffer)))
      << strerror(errno);
  EXPECT_THAT(read_buffer, testing::Each(kModifiedByte));
}

INSTANTIATE_TEST_SUITE_P(VmspliceTest, VmspliceUnmapBufferAfterVmsplicingRemappedBufferTest,
                         testing::Values(true, false));

TEST(VmspliceTest, TeeVmsplicedPayload) {
  constexpr size_t kMmapSize = 4096;
  constexpr size_t kTeeLen = 128;

  fbl::unique_fd pipe_a[kNumPipeEndsCount];
  fbl::unique_fd pipe_b[kNumPipeEndsCount];
  ASSERT_NO_FATAL_FAILURE(MakePipe(pipe_a));
  ASSERT_NO_FATAL_FAILURE(MakePipe(pipe_b));

  char* write_buffer = reinterpret_cast<char*>(
      mmap(nullptr, kMmapSize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(write_buffer, MAP_FAILED) << strerror(errno);
  auto unmap_write_buffer =
      fit::defer([&]() { EXPECT_EQ(munmap(write_buffer, kMmapSize), 0) << strerror(errno); });
  std::fill_n(write_buffer, kMmapSize, 'V');

  iovec iov = {
      .iov_base = write_buffer,
      .iov_len = kMmapSize,
  };
  ASSERT_EQ(vmsplice(pipe_a[1].get(), &iov, 1, 0), static_cast<ssize_t>(kMmapSize))
      << strerror(errno);

  ASSERT_EQ(tee(pipe_a[0].get(), pipe_b[1].get(), kTeeLen, 0), static_cast<ssize_t>(kTeeLen))
      << strerror(errno);

  char read_b[kTeeLen] = {};
  ASSERT_EQ(read(pipe_b[0].get(), read_b, sizeof(read_b)), static_cast<ssize_t>(sizeof(read_b)))
      << strerror(errno);
  EXPECT_THAT(read_b, testing::Each('V'));

  char read_a[kMmapSize] = {};
  ASSERT_EQ(read(pipe_a[0].get(), read_a, sizeof(read_a)), static_cast<ssize_t>(sizeof(read_a)))
      << strerror(errno);
  EXPECT_THAT(read_a, testing::Each('V'));
}

TEST(VmspliceTest, ZeroLengthVmsplice) {
  int raw_fds[kNumPipeEndsCount] = {};
  ASSERT_EQ(pipe2(raw_fds, O_NONBLOCK), 0) << strerror(errno);
  fbl::unique_fd pipe_rd(raw_fds[0]);
  fbl::unique_fd pipe_wr(raw_fds[1]);

  iovec empty_iov = {
      .iov_base = nullptr,
      .iov_len = 0,
  };

  // Zero-length vmsplice from an empty pipe returns 0 without EAGAIN.
  EXPECT_EQ(vmsplice(pipe_rd.get(), &empty_iov, 1, SPLICE_F_NONBLOCK), 0);

  // Close the read end; zero-length vmsplice into a broken pipe returns 0 without EPIPE or SIGPIPE.
  pipe_rd.reset();
  EXPECT_EQ(vmsplice(pipe_wr.get(), &empty_iov, 1, SPLICE_F_NONBLOCK), 0);
}

TEST(VmspliceTest, VmspliceIgnoresPipeNonblockWithoutFlag) {
  test_helper::ScopedPipe pipe(O_NONBLOCK);

  char read_buf[4] = {};
  iovec read_iov = {
      .iov_base = read_buf,
      .iov_len = sizeof(read_buf),
  };

  // With SPLICE_F_NONBLOCK, vmsplice from an empty pipe returns EAGAIN immediately.
  EXPECT_EQ(vmsplice(pipe.ReadSide().get(), &read_iov, 1, SPLICE_F_NONBLOCK), -1);
  EXPECT_EQ(errno, EAGAIN);

  // Without SPLICE_F_NONBLOCK, vmsplice ignores O_NONBLOCK on the pipe fd and blocks until data
  // arrives.
  std::thread writer([&pipe]() {
    usleep(20000);
    const char payload[] = "ABCD";
    EXPECT_EQ(write(pipe.WriteSide().get(), payload, 4), 4);
  });

  ASSERT_EQ(vmsplice(pipe.ReadSide().get(), &read_iov, 1, 0), 4) << strerror(errno);
  writer.join();
  EXPECT_EQ(std::string(read_buf, 4), "ABCD");
}

TEST(VmspliceTest, UnmapSubpageBufferInPipe) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedPipe pipe(O_NONBLOCK);
  constexpr std::string_view kPayload = "0123456789abcdef";

  {
    volatile char* buf = reinterpret_cast<volatile char*>(
        mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    ASSERT_NE(buf, MAP_FAILED) << strerror(errno);
    auto unmap_buf = fit::defer(
        [&]() { EXPECT_EQ(munmap(const_cast<char*>(buf), page_size), 0) << strerror(errno); });

    std::fill_n(buf, page_size, 'A');
    std::copy(kPayload.begin(), kPayload.end(), buf + 17);

    iovec iov = {
        .iov_base = const_cast<char*>(buf + 17),
        .iov_len = kPayload.size(),
    };
    ASSERT_EQ(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), static_cast<ssize_t>(kPayload.size()))
        << strerror(errno);
  }

  char read_buf[kPayload.size()] = {};
  ASSERT_EQ(read(pipe.ReadSide().get(), read_buf, sizeof(read_buf)),
            static_cast<ssize_t>(sizeof(read_buf)))
      << strerror(errno);
  EXPECT_EQ(std::string_view(read_buf, sizeof(read_buf)), kPayload);
}

TEST(VmspliceTest, UnmapAfterPartialReadPreservesData) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedPipe pipe(O_NONBLOCK);
  constexpr std::string_view kPayload = "0123456789abcdef";

  volatile char* buf = reinterpret_cast<volatile char*>(
      mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(buf, MAP_FAILED) << strerror(errno);
  auto unmap_buf = fit::defer(
      [&]() { EXPECT_EQ(munmap(const_cast<char*>(buf), page_size), 0) << strerror(errno); });

  std::fill_n(buf, page_size, 'A');
  std::copy(kPayload.begin(), kPayload.end(), buf);

  iovec iov = {
      .iov_base = const_cast<char*>(buf),
      .iov_len = kPayload.size(),
  };
  ASSERT_EQ(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), static_cast<ssize_t>(kPayload.size()))
      << strerror(errno);

  char first_read[6] = {};
  ASSERT_EQ(read(pipe.ReadSide().get(), first_read, sizeof(first_read)), 6) << strerror(errno);
  EXPECT_EQ(std::string_view(first_read, sizeof(first_read)), "012345");

  void* overwritten = mmap(const_cast<char*>(buf), page_size, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
  ASSERT_EQ(overwritten, const_cast<char*>(buf)) << strerror(errno);
  std::fill_n(buf, page_size, 'Z');

  char remaining[10] = {};
  ASSERT_EQ(read(pipe.ReadSide().get(), remaining, sizeof(remaining)), 10) << strerror(errno);
  EXPECT_EQ(std::string_view(remaining, sizeof(remaining)), "6789abcdef");
}

TEST(VmspliceTest, TeePrivateAnonymousThenOverwritePreservesData) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedPipe pipe_a;
  test_helper::ScopedPipe pipe_b;
  constexpr std::string_view kPayload = "0123456789abcdef";
  constexpr size_t kTeeLen = 8;

  auto mapping = test_helper::ScopedMMap::MMapAnon(page_size);
  ASSERT_TRUE(mapping.is_ok()) << strerror(mapping.error_value());
  volatile char* buf = static_cast<volatile char*>(mapping->mapping());

  std::fill_n(buf, page_size, 'A');
  std::copy(kPayload.begin(), kPayload.end(), buf);

  iovec iov = {.iov_base = mapping->mapping(), .iov_len = kPayload.size()};
  ASSERT_EQ(vmsplice(pipe_a.WriteSide().get(), &iov, 1, 0), static_cast<ssize_t>(kPayload.size()))
      << strerror(errno);
  ASSERT_EQ(tee(pipe_a.ReadSide().get(), pipe_b.WriteSide().get(), kTeeLen, 0),
            static_cast<ssize_t>(kTeeLen))
      << strerror(errno);

  // Overwriting the private anonymous mapping after `tee(2)` must snapshot both payloads.
  ASSERT_EQ(mmap(mapping->mapping(), page_size, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
            mapping->mapping())
      << strerror(errno);
  std::fill_n(buf, page_size, 'Z');

  char read_b[kTeeLen] = {};
  ASSERT_EQ(read(pipe_b.ReadSide().get(), read_b, sizeof(read_b)),
            static_cast<ssize_t>(sizeof(read_b)))
      << strerror(errno);
  EXPECT_EQ(std::string_view(read_b, sizeof(read_b)), kPayload.substr(0, kTeeLen));

  char read_a[kPayload.size()] = {};
  ASSERT_EQ(read(pipe_a.ReadSide().get(), read_a, sizeof(read_a)),
            static_cast<ssize_t>(sizeof(read_a)))
      << strerror(errno);
  EXPECT_EQ(std::string_view(read_a, sizeof(read_a)), kPayload);
}

TEST(VmspliceTest, ConcurrentSplitCloneAndOverwritePreservesData) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  constexpr size_t kIterations = 64;
  constexpr size_t kChunkSize = 256;
  constexpr char kOverwriteByte = 'Z';
  ASSERT_GT(page_size, kChunkSize);

  test_helper::ScopedPipe pipe_a;
  test_helper::ScopedPipe pipe_b;

  auto mapping = test_helper::ScopedMMap::MMapAnon(page_size);
  ASSERT_TRUE(mapping.is_ok()) << strerror(mapping.error_value());
  volatile char* buf = static_cast<volatile char*>(mapping->mapping());

  std::barrier sync(2);
  std::atomic<bool> stop{false};
  std::atomic<bool> worker_mmap_failed{false};

  std::thread worker([&]() {
    for (size_t iter = 0; iter < kIterations; ++iter) {
      sync.arrive_and_wait();
      if (stop.load(std::memory_order_acquire)) {
        return;
      }
      if (mmap(mapping->mapping(), page_size, PROT_READ | PROT_WRITE,
               MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == mapping->mapping()) {
        std::fill_n(buf, page_size, kOverwriteByte);
      } else {
        worker_mmap_failed.store(true, std::memory_order_relaxed);
      }
      sync.arrive_and_wait();
    }
  });
  auto join_worker = fit::defer([&]() {
    stop.store(true, std::memory_order_release);
    sync.arrive_and_drop();
    if (worker.joinable()) {
      worker.join();
    }
  });

  auto drain_and_verify = [](int fd, size_t expected_len, char expected_byte) {
    std::vector<char> out(expected_len);
    size_t total = 0;
    while (total < expected_len) {
      ssize_t n = read(fd, out.data() + total, expected_len - total);
      ASSERT_GT(n, 0) << strerror(errno);
      total += static_cast<size_t>(n);
    }
    EXPECT_THAT(out, testing::Each(expected_byte));
  };

  for (size_t iter = 0; iter < kIterations; ++iter) {
    const char expected_byte = static_cast<char>('A' + (iter % 25));
    std::fill_n(buf, page_size, expected_byte);

    iovec iov = {.iov_base = mapping->mapping(), .iov_len = page_size};
    ASSERT_EQ(vmsplice(pipe_a.WriteSide().get(), &iov, 1, 0), static_cast<ssize_t>(page_size))
        << strerror(errno);

    sync.arrive_and_wait();

    // Race one split/clone syscall per iteration against the concurrent `MAP_FIXED` overwrite.
    std::vector<char> chunk(kChunkSize);
    size_t remaining_a = page_size - kChunkSize;
    size_t remaining_b = 0;
    switch (iter % 3) {
      case 0:
        EXPECT_EQ(tee(pipe_a.ReadSide().get(), pipe_b.WriteSide().get(), kChunkSize, 0),
                  static_cast<ssize_t>(kChunkSize))
            << strerror(errno);
        remaining_a = page_size;
        remaining_b = kChunkSize;
        break;
      case 1:
        EXPECT_EQ(read(pipe_a.ReadSide().get(), chunk.data(), chunk.size()),
                  static_cast<ssize_t>(kChunkSize))
            << strerror(errno);
        break;
      case 2:
        EXPECT_EQ(splice(pipe_a.ReadSide().get(), nullptr, pipe_b.WriteSide().get(), nullptr,
                         kChunkSize, 0),
                  static_cast<ssize_t>(kChunkSize))
            << strerror(errno);
        remaining_b = kChunkSize;
        break;
    }

    sync.arrive_and_wait();
    ASSERT_FALSE(worker_mmap_failed.load(std::memory_order_relaxed));

    if (iter % 3 == 1) {
      EXPECT_THAT(chunk, testing::Each(expected_byte));
    }
    if (remaining_b > 0) {
      ASSERT_NO_FATAL_FAILURE(
          drain_and_verify(pipe_b.ReadSide().get(), remaining_b, expected_byte));
    }
    ASSERT_NO_FATAL_FAILURE(drain_and_verify(pipe_a.ReadSide().get(), remaining_a, expected_byte));
  }
  join_worker.cancel();
  worker.join();
}

TEST(VmspliceTest, RemapMoveInPipe) {
  test_helper::ScopedPipe pipe;
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));

  void* src = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(src, MAP_FAILED) << strerror(errno);
  auto unmap_src = fit::defer([&]() { EXPECT_THAT(munmap(src, page_size), SyscallSucceeds()); });

  void* dst = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(dst, MAP_FAILED) << strerror(errno);
  auto unmap_dst = fit::defer([&]() { EXPECT_THAT(munmap(dst, page_size), SyscallSucceeds()); });

  // Use a non-page-aligned `iov_base` and consume a prefix before `mremap` to verify retargeting
  // handles intra-page VMO offsets cleanly.
  constexpr size_t kIntraPageOffset = 37;
  constexpr char kOriginalString[] = "MremapMovePreservesVmsplice";
  constexpr size_t kBufferSize = sizeof(kOriginalString);
  constexpr size_t kPrefixLen = 6;
  char* src_payload = static_cast<char*>(src) + kIntraPageOffset;
  memcpy(src_payload, kOriginalString, kBufferSize);

  iovec iov = {
      .iov_base = src_payload,
      .iov_len = kBufferSize,
  };
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), SyscallSucceedsWithValue(kBufferSize));

  char read_buffer[kBufferSize] = {};
  ASSERT_THAT(read(pipe.ReadSide().get(), read_buffer, kPrefixLen),
              SyscallSucceedsWithValue(kPrefixLen));

  void* remapped = mremap(src, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst);
  ASSERT_EQ(remapped, dst) << strerror(errno);
  unmap_src.cancel();

  // Read the remainder from the pipe while `dst` remains mapped so `munmap(dst)` cannot mask a
  // missed retarget during `mremap`.
  EXPECT_STREQ(static_cast<const char*>(remapped) + kIntraPageOffset, kOriginalString);
  ASSERT_THAT(
      read(pipe.ReadSide().get(), read_buffer + kPrefixLen, sizeof(read_buffer) - kPrefixLen),
      SyscallSucceedsWithValue(sizeof(read_buffer) - kPrefixLen));
  EXPECT_STREQ(read_buffer, kOriginalString);
}

TEST(VmspliceTest, RemapDontUnmapInPipe) {
  test_helper::ScopedPipe pipe;
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));

  void* src = mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(src, MAP_FAILED) << strerror(errno);
  auto unmap_src = fit::defer([&]() { EXPECT_THAT(munmap(src, page_size), SyscallSucceeds()); });

  void* dst = mmap(nullptr, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(dst, MAP_FAILED) << strerror(errno);
  auto unmap_dst = fit::defer([&]() { EXPECT_THAT(munmap(dst, page_size), SyscallSucceeds()); });

  constexpr size_t kIntraPageOffset = 23;
  constexpr char kOriginalString[] = "MremapDontUnmapPreservesVmsplice";
  constexpr size_t kBufferSize = sizeof(kOriginalString);
  char* src_payload = static_cast<char*>(src) + kIntraPageOffset;
  memcpy(src_payload, kOriginalString, kBufferSize);

  iovec iov = {
      .iov_base = src_payload,
      .iov_len = kBufferSize,
  };
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), SyscallSucceedsWithValue(kBufferSize));

  void* remapped =
      mremap(src, page_size, page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP | MREMAP_FIXED, dst);
  ASSERT_EQ(remapped, dst) << strerror(errno);

  // `MREMAP_DONTUNMAP` zeroes `src` without unmapping it; mutating `src` afterward allocates a
  // fresh page and must not corrupt either `dst` or the buffered pipe payload.
  EXPECT_EQ(src_payload[0], '\0');
  constexpr char kOverwrittenString[] = "OverwrittenSourceAfterDontUnmap!";
  static_assert(sizeof(kOverwrittenString) == kBufferSize);
  memcpy(src_payload, kOverwrittenString, sizeof(kOverwrittenString));

  EXPECT_STREQ(static_cast<const char*>(remapped) + kIntraPageOffset, kOriginalString);
  char read_buffer[kBufferSize] = {};
  ASSERT_THAT(read(pipe.ReadSide().get(), read_buffer, sizeof(read_buffer)),
              SyscallSucceedsWithValue(sizeof(read_buffer)));
  EXPECT_STREQ(read_buffer, kOriginalString);
}

TEST(VmspliceTest, RemapPrivateBufferInPipeThenModify) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  constexpr size_t kIntraPageOffset = 37;
  constexpr size_t kPayloadLen = 32;

  for (bool move_down : {false, true}) {
    for (bool dont_unmap : {false, true}) {
      SCOPED_TRACE(std::string(move_down ? "move_down" : "move_up") +
                   (dont_unmap ? "+dont_unmap" : ""));
      test_helper::ScopedPipe pipe;

      // Reserve two adjacent pages so we can deterministically move both upward and downward.
      auto arena = test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_NONE);
      ASSERT_THAT(arena, SyscallResultIsOk());
      char* base = static_cast<char*>(arena->mapping());
      char* src = move_down ? base + page_size : base;
      char* dst = move_down ? base : base + page_size;

      ASSERT_EQ(mmap(src, page_size, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
                src)
          << strerror(errno);
      volatile char* vsrc = src;
      volatile char* vdst = dst;
      std::fill_n(vsrc, page_size, 'A');

      iovec iov = {
          .iov_base = src + kIntraPageOffset,
          .iov_len = kPayloadLen,
      };
      ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0),
                  SyscallSucceedsWithValue(kPayloadLen));

      const int remap_flags = MREMAP_MAYMOVE | MREMAP_FIXED | (dont_unmap ? MREMAP_DONTUNMAP : 0);
      ASSERT_EQ(mremap(src, page_size, page_size, remap_flags, dst), dst) << strerror(errno);

      if (dont_unmap) {
        // Under `MREMAP_DONTUNMAP`, mutating `src` hits a fresh page and must not affect the pipe.
        std::fill_n(vsrc, page_size, 'Z');
      } else {
        // Re-reserve the vacated source slot so `arena` owns both pages through teardown.
        ASSERT_EQ(mmap(src, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
                  src)
            << strerror(errno);
      }

      // Mutating the moved mapping through `dst` must be visible to the pipe reader.
      std::fill_n(vdst + kIntraPageOffset, kPayloadLen, 'B');

      // Overwriting `dst` afterward must snapshot the updated bytes rather than losing them.
      ASSERT_EQ(mmap(dst, page_size, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
                dst)
          << strerror(errno);
      std::fill_n(vdst, page_size, 'C');

      std::vector<char> out(kPayloadLen);
      ASSERT_THAT(read(pipe.ReadSide().get(), out.data(), out.size()),
                  SyscallSucceedsWithValue(kPayloadLen));
      EXPECT_THAT(out, testing::Each('B'));
    }
  }
}

TEST(VmspliceTest, RemapPartialMultiPageBufferInPipeThenModify) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  test_helper::ScopedPipe pipe;

  auto src_map = test_helper::ScopedMMap::MMapAnon(2 * page_size);
  ASSERT_THAT(src_map, SyscallResultIsOk());
  char* src = static_cast<char*>(src_map->mapping());
  volatile char* vsrc = src;
  std::fill_n(vsrc, page_size, 'A');
  std::fill_n(vsrc + page_size, page_size, 'B');

  auto dst_map = test_helper::ScopedMMap::MMapAnon(page_size, PROT_NONE);
  ASSERT_THAT(dst_map, SyscallResultIsOk());
  char* dst = static_cast<char*>(dst_map->mapping());
  volatile char* vdst = dst;

  iovec iov = {
      .iov_base = src,
      .iov_len = 2 * page_size,
  };
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0),
              SyscallSucceedsWithValue(2 * page_size));

  // Move only the first page, leaving the second page in place.
  ASSERT_EQ(mremap(src, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst), dst)
      << strerror(errno);
  // Re-reserve the vacated first page so `src_map` owns both pages through teardown.
  ASSERT_EQ(mmap(src, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0), src)
      << strerror(errno);

  std::fill_n(vdst, page_size, 'X');
  std::fill_n(vsrc + page_size, page_size, 'Y');

  // Overwrite both pages so snapshots preserve `'X'` and `'Y'` before reading.
  ASSERT_EQ(
      mmap(dst, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
      dst)
      << strerror(errno);
  std::fill_n(vdst, page_size, 'Z');
  ASSERT_EQ(mmap(src + page_size, page_size, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
            src + page_size)
      << strerror(errno);
  std::fill_n(vsrc + page_size, page_size, 'Z');

  std::vector<char> out(2 * page_size);
  ASSERT_THAT(
      fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(), static_cast<ssize_t>(out.size())),
      SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
  EXPECT_THAT(std::string_view(out.data(), page_size), testing::Each('X'));
  EXPECT_THAT(std::string_view(out.data() + page_size, page_size), testing::Each('Y'));
}

TEST(VmspliceTest, RemapShrinkMoveInPipe) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  test_helper::ScopedPipe pipe;

  auto src_map = test_helper::ScopedMMap::MMapAnon(2 * page_size);
  ASSERT_THAT(src_map, SyscallResultIsOk());
  char* src = static_cast<char*>(src_map->mapping());
  volatile char* vsrc = src;
  std::fill_n(vsrc, page_size, 'A');
  std::fill_n(vsrc + page_size, page_size, 'B');

  auto dst_map = test_helper::ScopedMMap::MMapAnon(page_size, PROT_NONE);
  ASSERT_THAT(dst_map, SyscallResultIsOk());
  char* dst = static_cast<char*>(dst_map->mapping());
  volatile char* vdst = dst;

  iovec iov = {
      .iov_base = src,
      .iov_len = 2 * page_size,
  };
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0),
              SyscallSucceedsWithValue(2 * page_size));

  // Shrink from two pages to one while moving the first page to `dst`: the moved prefix is
  // retargeted while the shrunk tail is unmapped and must remain snapshotted.
  ASSERT_EQ(mremap(src, 2 * page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst), dst)
      << strerror(errno);
  // Re-reserve the unmapped source range so `src_map` owns both pages through teardown.
  ASSERT_EQ(mmap(src, 2 * page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
            src)
      << strerror(errno);

  std::fill_n(vdst, page_size, 'X');
  ASSERT_EQ(
      mmap(dst, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0),
      dst)
      << strerror(errno);
  std::fill_n(vdst, page_size, 'Z');

  std::vector<char> out(2 * page_size);
  ASSERT_THAT(
      fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(), static_cast<ssize_t>(out.size())),
      SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
  EXPECT_THAT(std::string_view(out.data(), page_size), testing::Each('X'));
  EXPECT_THAT(std::string_view(out.data() + page_size, page_size), testing::Each('B'));
}

TEST(VmspliceTest, ConcurrentRemapMoveAndPipeReadPreservesData) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  constexpr size_t kIterations = 64;

  test_helper::ScopedPipe pipe;
  test_helper::ScopedTempFD splice_target;
  ASSERT_TRUE(splice_target) << strerror(errno);
  auto arena = test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_NONE);
  ASSERT_THAT(arena, SyscallResultIsOk());
  char* slot_a = static_cast<char*>(arena->mapping());
  char* slot_b = slot_a + page_size;
  ASSERT_EQ(mmap(slot_a, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                 -1, 0),
            slot_a)
      << strerror(errno);

  std::barrier sync(2);
  std::atomic<bool> stop{false};
  std::atomic<bool> remap_failed{false};

  std::thread worker([&]() {
    for (size_t iter = 0; iter < kIterations; ++iter) {
      sync.arrive_and_wait();
      if (stop.load(std::memory_order_acquire)) {
        return;
      }
      char* src = (iter % 2 == 0) ? slot_a : slot_b;
      char* dst = (iter % 2 == 0) ? slot_b : slot_a;
      // Re-reserve the vacated slot with `MAP_FIXED_NOREPLACE` so we fail loudly instead of
      // clobbering any unrelated mapping that might race into the vacated address.
      if (mremap(src, page_size, page_size, MREMAP_MAYMOVE | MREMAP_FIXED, dst) != dst ||
          mmap(src, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1,
               0) != src) {
        remap_failed.store(true, std::memory_order_relaxed);
      }
      sync.arrive_and_wait();
    }
  });
  auto join_worker = fit::defer([&]() {
    stop.store(true, std::memory_order_release);
    sync.arrive_and_drop();
    if (worker.joinable()) {
      worker.join();
    }
  });

  std::vector<char> out(page_size);
  for (size_t iter = 0; iter < kIterations; ++iter) {
    SCOPED_TRACE(testing::Message() << "iter=" << iter);
    const char expected_byte = static_cast<char>('A' + (iter % 25));
    char* cur = (iter % 2 == 0) ? slot_a : slot_b;
    std::fill_n(cur, page_size, expected_byte);

    iovec iov = {.iov_base = cur, .iov_len = page_size};
    ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), SyscallSucceedsWithValue(page_size));

    const bool use_read = ((iter / 2) % 2 == 0);
    ssize_t op_result = 0;
    int op_errno = 0;
    size_t transferred = 0;
    loff_t file_offset = 0;

    sync.arrive_and_wait();

    // Keep only raw `read(2)` / `splice(2)` syscalls inside the concurrent window so GTest
    // matchers or temporary-file I/O do not allocate while the worker temporarily vacates a slot.
    if (use_read) {
      op_result = fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(),
                                          static_cast<ssize_t>(out.size()));
      if (op_result < 0) {
        op_errno = errno;
      } else {
        transferred = static_cast<size_t>(op_result);
      }
    } else {
      while (transferred < page_size) {
        ssize_t n = HANDLE_EINTR(splice(pipe.ReadSide().get(), nullptr, splice_target.fd(),
                                        &file_offset, page_size - transferred, 0));
        if (n <= 0) {
          op_result = n;
          op_errno = errno;
          break;
        }
        transferred += static_cast<size_t>(n);
      }
    }

    sync.arrive_and_wait();
    ASSERT_FALSE(remap_failed.load(std::memory_order_relaxed));
    ASSERT_EQ(transferred, page_size)
        << "op_result=" << op_result << " errno=" << strerror(op_errno);
    if (!use_read) {
      ASSERT_THAT(lseek(splice_target.fd(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
      ASSERT_THAT(
          fxl::ReadFileDescriptor(splice_target.fd(), out.data(), static_cast<ssize_t>(out.size())),
          SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
    }
    EXPECT_THAT(out, testing::Each(expected_byte));
  }
  join_worker.cancel();
  worker.join();
}

TEST(VmspliceTest, MadviseDontNeedPreservesPayloadAndPreventsReuseLeak) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  test_helper::ScopedPipe pipe;
  auto map = test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_READ | PROT_WRITE);
  ASSERT_THAT(map, SyscallResultIsOk());

  // Use an unaligned `iov_base` spanning across the page boundary to cover unaligned cross-page
  // snapshotting as well.
  constexpr size_t kOffset = 137;
  const size_t slice_len = page_size + 200;
  char* base = static_cast<char*>(map->mapping());
  std::vector<char> expected(slice_len);
  for (size_t i = 0; i < slice_len; ++i) {
    expected[i] = static_cast<char>('A' + (i % 26));
  }
  memcpy(base + kOffset, expected.data(), slice_len);

  iovec iov = {
      .iov_base = base + kOffset,
      .iov_len = slice_len,
  };
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), SyscallSucceedsWithValue(slice_len));

  ASSERT_THAT(madvise(base, 2 * page_size, MADV_DONTNEED), SyscallSucceeds());

  // Verify the mapping now reads as zeroes, then overwrite it with a sentinel value.
  volatile char* vbase = base;
  EXPECT_EQ(vbase[kOffset], '\0');
  EXPECT_EQ(vbase[kOffset + page_size], '\0');
  std::fill_n(vbase, 2 * page_size, 'Z');

  // The pipe must still yield the pre-`MADV_DONTNEED` bytes, neither zeroed nor overwritten.
  std::vector<char> out(slice_len);
  ASSERT_THAT(
      fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(), static_cast<ssize_t>(out.size())),
      SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
  EXPECT_EQ(out, expected);
}

TEST(VmspliceTest, MadviseFreePreservesInflightVmsplicePayload) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  test_helper::ScopedPipe pipe;
  auto map = test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE);
  ASSERT_THAT(map, SyscallResultIsOk());

  char* base = static_cast<char*>(map->mapping());
  std::fill_n(base, page_size, 'F');

  iovec iov = {
      .iov_base = base,
      .iov_len = page_size,
  };
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), SyscallSucceedsWithValue(page_size));

  ASSERT_THAT(madvise(base, page_size, MADV_FREE), SyscallSucceeds());

  std::vector<char> out(page_size);
  ASSERT_THAT(
      fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(), static_cast<ssize_t>(out.size())),
      SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
  EXPECT_THAT(out, testing::Each('F'));
}

TEST(VmspliceTest, MremapMayMoveWithoutFixedPreservesPayload) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  test_helper::ScopedPipe pipe;

  // Reserve two adjacent pages and map page 0 read-write while keeping page 1 as a `PROT_NONE`
  // guard so `mremap(..., MREMAP_MAYMOVE)` must relocate rather than grow in place.
  auto arena = test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_NONE);
  ASSERT_THAT(arena, SyscallResultIsOk());
  char* slot_a = static_cast<char*>(arena->mapping());
  ASSERT_EQ(mmap(slot_a, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                 -1, 0),
            slot_a)
      << strerror(errno);

  std::fill_n(slot_a, page_size, 'M');
  iovec iov = {
      .iov_base = slot_a,
      .iov_len = page_size,
  };
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), SyscallSucceedsWithValue(page_size));

  void* moved = mremap(slot_a, page_size, 2 * page_size, MREMAP_MAYMOVE);
  ASSERT_NE(moved, MAP_FAILED) << strerror(errno);
  ASSERT_NE(moved, slot_a);
  auto cleanup_moved = fit::defer([&]() { munmap(moved, 2 * page_size); });
  // Re-reserve `slot_a` so `arena` teardown only unmaps owned space.
  ASSERT_EQ(
      mmap(slot_a, page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0),
      slot_a)
      << strerror(errno);

  // Subsequent writes through the relocated mapping remain visible to the pipe, and unmapping
  // snapshots those writes.
  volatile char* vmoved = static_cast<volatile char*>(moved);
  std::fill_n(vmoved, page_size, 'N');
  cleanup_moved.cancel();
  ASSERT_THAT(munmap(moved, 2 * page_size), SyscallSucceeds());

  std::vector<char> out(page_size);
  ASSERT_THAT(
      fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(), static_cast<ssize_t>(out.size())),
      SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
  EXPECT_THAT(out, testing::Each('N'));
}

TEST(VmspliceTest, ConcurrentMadviseDontNeedAndVmsplice) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  constexpr size_t kIterations = 64;

  test_helper::ScopedPipe pipe;
  auto map = test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE);
  ASSERT_THAT(map, SyscallResultIsOk());
  char* base = static_cast<char*>(map->mapping());

  std::barrier sync(2);
  std::atomic<bool> stop{false};
  std::atomic<bool> madvise_failed{false};

  std::thread worker([&]() {
    for (size_t iter = 0; iter < kIterations; ++iter) {
      sync.arrive_and_wait();
      if (stop.load(std::memory_order_acquire)) {
        return;
      }
      if (madvise(base, page_size, MADV_DONTNEED) != 0) {
        madvise_failed.store(true, std::memory_order_relaxed);
      }
      sync.arrive_and_wait();
    }
  });
  auto join_worker = fit::defer([&]() {
    stop.store(true, std::memory_order_release);
    sync.arrive_and_drop();
    if (worker.joinable()) {
      worker.join();
    }
  });

  std::vector<char> out(page_size);
  for (size_t iter = 0; iter < kIterations; ++iter) {
    SCOPED_TRACE(testing::Message() << "iter=" << iter);
    const char expected_byte = static_cast<char>('A' + (iter % 25));
    std::fill_n(base, page_size, expected_byte);

    iovec iov = {.iov_base = base, .iov_len = page_size};
    ssize_t spliced = 0;
    int splice_errno = 0;

    sync.arrive_and_wait();
    spliced = HANDLE_EINTR(vmsplice(pipe.WriteSide().get(), &iov, 1, 0));
    if (spliced < 0) {
      splice_errno = errno;
    }
    sync.arrive_and_wait();

    ASSERT_FALSE(madvise_failed.load(std::memory_order_relaxed));
    ASSERT_EQ(spliced, static_cast<ssize_t>(page_size)) << strerror(splice_errno);

    ASSERT_THAT(fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(),
                                        static_cast<ssize_t>(out.size())),
                SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
    // Depending on scheduling order, `vmsplice` either captured the pre-`MADV_DONTNEED` page or
    // the freshly zeroed page, but never a partially zeroed page.
    EXPECT_THAT(out, testing::AnyOf(testing::Each(expected_byte), testing::Each('\0')));
  }

  join_worker.cancel();
  worker.join();
}

TEST(VmspliceTest, DevZeroPrivateMadviseDontNeedPreservesPayload) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));
  test_helper::ScopedPipe pipe;

  fbl::unique_fd dev_zero(open("/dev/zero", O_RDWR));
  ASSERT_TRUE(dev_zero.is_valid()) << strerror(errno);

  auto map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, dev_zero.get(), 0));
  char* base = static_cast<char*>(map.mapping());
  std::fill_n(base, page_size, 'D');

  iovec iov = {.iov_base = base, .iov_len = page_size};
  ASSERT_THAT(vmsplice(pipe.WriteSide().get(), &iov, 1, 0), SyscallSucceedsWithValue(page_size));

  ASSERT_THAT(madvise(base, page_size, MADV_DONTNEED), SyscallSucceeds());
  volatile char* vbase = base;
  EXPECT_EQ(vbase[0], '\0');
  std::fill_n(vbase, page_size, 'Z');

  std::vector<char> out(page_size);
  ASSERT_THAT(
      fxl::ReadFileDescriptor(pipe.ReadSide().get(), out.data(), static_cast<ssize_t>(out.size())),
      SyscallSucceedsWithValue(static_cast<ssize_t>(out.size())));
  EXPECT_THAT(out, testing::Each('D'));
}

}  // namespace
