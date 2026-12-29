// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <limits.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/personality.h>
#include <sys/stat.h>
#include <sys/vfs.h>
#include <unistd.h>

#include <cstdint>
#include <cstring>
#include <optional>
#include <sstream>
#include <string>
#include <string_view>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/magic.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"
#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/dma-buf.h"
#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/dma-heap.h"

namespace {

constexpr char kSystemHeap[] = "/dev/dma_heap/system";

using test_helper::ScopedMMap;

class DmaHeapTest : public ::testing::Test {
 protected:
  void SetUp() override {
    const int fd = open(kSystemHeap, O_RDONLY | O_CLOEXEC);
    ASSERT_THAT(fd, SyscallSucceeds()) << kSystemHeap;
    heap_.reset(fd);
    page_size_ = static_cast<size_t>(getpagesize());
  }

  size_t page_size() const { return page_size_; }

  int Alloc(dma_heap_allocation_data* data) const {
    return ioctl(heap_.get(), DMA_HEAP_IOCTL_ALLOC, data);
  }

  int HeapFd() const { return heap_.get(); }

  fbl::unique_fd AllocBuffer(uint64_t len, uint32_t fd_flags) const {
    dma_heap_allocation_data data = {.len = len, .fd_flags = fd_flags};
    if (Alloc(&data) != 0) {
      ADD_FAILURE() << "DMA_HEAP_IOCTL_ALLOC failed: " << strerror(errno);
      return fbl::unique_fd();
    }
    return fbl::unique_fd(static_cast<int>(data.fd));
  }

  static fit::result<int, ScopedMMap> Map(const fbl::unique_fd& buf, size_t len, int prot,
                                          int flags = MAP_SHARED, off_t offset = 0) {
    return ScopedMMap::MMap(nullptr, len, prot, flags, buf.get(), offset);
  }

 private:
  fbl::unique_fd heap_;
  size_t page_size_ = 0;
};

TEST_F(DmaHeapTest, AllocRejectsInvalidArguments) {
  const dma_heap_allocation_data cases[] = {
      {.len = 0, .fd_flags = O_RDWR},
      {.len = UINT64_MAX, .fd_flags = O_RDWR},
      {.len = page_size(), .fd = 1, .fd_flags = O_RDWR},
      {.len = page_size(), .fd_flags = O_RDWR | O_NONBLOCK},
      {.len = page_size(), .fd_flags = O_RDWR, .heap_flags = 1},
  };
  for (dma_heap_allocation_data data : cases) {
    EXPECT_THAT(Alloc(&data), SyscallFailsWithErrno(EINVAL))
        << "len=" << data.len << " fd=" << data.fd << " fd_flags=" << data.fd_flags
        << " heap_flags=" << data.heap_flags;
  }
}

TEST_F(DmaHeapTest, AllocHonorsFdFlags) {
  for (uint32_t access_mode : {O_RDONLY, O_WRONLY, O_RDWR, O_ACCMODE}) {
    fbl::unique_fd buf = AllocBuffer(page_size(), access_mode | O_CLOEXEC);
    ASSERT_TRUE(buf.is_valid());
    const int fl = fcntl(buf.get(), F_GETFL);
    ASSERT_THAT(fl, SyscallSucceeds());
    EXPECT_EQ(static_cast<uint32_t>(fl) & static_cast<uint32_t>(O_ACCMODE), access_mode);
    EXPECT_THAT(fcntl(buf.get(), F_GETFD), SyscallSucceedsWithValue(FD_CLOEXEC));
  }

  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR);
  ASSERT_TRUE(buf.is_valid());
  EXPECT_THAT(fcntl(buf.get(), F_GETFD), SyscallSucceedsWithValue(0));
}

TEST_F(DmaHeapTest, AllocCopyOutFailureLeavesFdInstalled) {
  auto mapping = ScopedMMap::MMapAnon(page_size());
  ASSERT_THAT(mapping, SyscallResultIsOk());
  auto* data = static_cast<dma_heap_allocation_data*>(mapping->mapping());
  *data = {.len = page_size(), .fd_flags = O_RDWR | O_CLOEXEC};
  ASSERT_THAT(mprotect(data, page_size(), PROT_READ), SyscallSucceeds());

  // The new buffer takes the lowest free descriptor.
  fbl::unique_fd probe(dup(HeapFd()));
  ASSERT_TRUE(probe.is_valid());
  const int expected_fd = probe.get();
  probe.reset();

  EXPECT_THAT(Alloc(data), SyscallFailsWithErrno(EFAULT));
  fbl::unique_fd leaked(expected_fd);
  EXPECT_THAT(fcntl(leaked.get(), F_GETFD), SyscallSucceeds());
}

TEST_F(DmaHeapTest, StatReportsSizeAndModeLikeAnonInode) {
  fbl::unique_fd buf = AllocBuffer(100, O_RDWR | O_CLOEXEC);
  fbl::unique_fd other = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  ASSERT_TRUE(other.is_valid());

  struct stat st = {};
  ASSERT_THAT(fstat(buf.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(0600));
  EXPECT_EQ(static_cast<size_t>(st.st_size), page_size());
  EXPECT_EQ(static_cast<size_t>(st.st_blocks), page_size() / 512);

  struct stat other_st = {};
  ASSERT_THAT(fstat(other.get(), &other_st), SyscallSucceeds());
  EXPECT_NE(st.st_ino, other_st.st_ino);

  struct statfs sfs = {};
  ASSERT_THAT(fstatfs(buf.get(), &sfs), SyscallSucceeds());
  EXPECT_EQ(static_cast<uint32_t>(sfs.f_type), static_cast<uint32_t>(DMA_BUF_MAGIC));
}

TEST_F(DmaHeapTest, ProcFdLinkReportsDmaBuf) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  char target[PATH_MAX];
  const std::string proc_path = "/proc/self/fd/" + std::to_string(buf.get());
  const ssize_t len = readlink(proc_path.c_str(), target, sizeof(target));
  ASSERT_THAT(len, SyscallSucceeds());
  EXPECT_EQ(std::string_view(target, static_cast<size_t>(len)), "/dmabuf:");
}

TEST_F(DmaHeapTest, SeekReportsSizeWithoutMovingOffset) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  EXPECT_THAT(lseek(buf.get(), 0, SEEK_END),
              SyscallSucceedsWithValue(static_cast<off_t>(page_size())));
  EXPECT_THAT(lseek(buf.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
  EXPECT_THAT(lseek(buf.get(), 1, SEEK_SET), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(lseek(buf.get(), 0, SEEK_CUR), SyscallFailsWithErrno(EINVAL));
}

TEST_F(DmaHeapTest, DataAndSyncOperationsFail) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  char byte = 0;
  EXPECT_THAT(read(buf.get(), &byte, 1), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(write(buf.get(), &byte, 1), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ftruncate(buf.get(), 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(fsync(buf.get()), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(fdatasync(buf.get()), SyscallFailsWithErrno(EINVAL));
}

TEST_F(DmaHeapTest, MmapIsBoundedAndNonExpanding) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  EXPECT_THAT(Map(buf, 2 * page_size(), PROT_READ), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(Map(buf, page_size(), PROT_READ, MAP_SHARED, static_cast<off_t>(page_size())),
              SyscallResultIsErrno(EINVAL));

  auto mapping = Map(buf, page_size(), PROT_READ);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  EXPECT_THAT(reinterpret_cast<intptr_t>(
                  mremap(mapping->mapping(), page_size(), 2 * page_size(), MREMAP_MAYMOVE)),
              SyscallFailsWithErrno(EFAULT));
}

TEST_F(DmaHeapTest, MmapEnforcesAccessMode) {
  fbl::unique_fd ro = AllocBuffer(page_size(), O_RDONLY | O_CLOEXEC);
  fbl::unique_fd wo = AllocBuffer(page_size(), O_WRONLY | O_CLOEXEC);
  fbl::unique_fd none = AllocBuffer(page_size(), O_ACCMODE | O_CLOEXEC);
  ASSERT_TRUE(ro.is_valid());
  ASSERT_TRUE(wo.is_valid());
  ASSERT_TRUE(none.is_valid());

  EXPECT_THAT(Map(ro, page_size(), PROT_READ | PROT_WRITE), SyscallResultIsErrno(EACCES));
  auto ro_mapping = Map(ro, page_size(), PROT_READ);
  ASSERT_THAT(ro_mapping, SyscallResultIsOk());
  EXPECT_THAT(mprotect(ro_mapping->mapping(), page_size(), PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES));

  EXPECT_THAT(Map(wo, page_size(), PROT_WRITE), SyscallResultIsErrno(EACCES));
  EXPECT_THAT(Map(none, page_size(), PROT_READ), SyscallResultIsErrno(EACCES));
}

TEST_F(DmaHeapTest, SharedMappingCanBeUpgradedToWritable) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  auto writer = Map(buf, page_size(), PROT_READ);
  ASSERT_THAT(writer, SyscallResultIsOk());
  ASSERT_THAT(mprotect(writer->mapping(), page_size(), PROT_READ | PROT_WRITE), SyscallSucceeds());
  static_cast<volatile char*>(writer->mapping())[0] = 'x';

  // A private read-only mapping observes the shared contents.
  auto reader = Map(buf, page_size(), PROT_READ, MAP_PRIVATE);
  ASSERT_THAT(reader, SyscallResultIsOk());
  EXPECT_EQ(static_cast<volatile char*>(reader->mapping())[0], 'x');
}

TEST_F(DmaHeapTest, ReadImpliesExecDoesNotMakeMappingExecutable) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  const int previous = personality(0xffffffff);
  ASSERT_THAT(previous, SyscallSucceeds());
  const auto saved = static_cast<unsigned int>(previous);
  ASSERT_THAT(personality(saved | READ_IMPLIES_EXEC), SyscallSucceeds());
  auto restore = fit::defer([saved] { EXPECT_THAT(personality(saved), SyscallSucceeds()); });
  EXPECT_THAT(Map(buf, page_size(), PROT_READ), SyscallResultIsOk());
}

TEST_F(DmaHeapTest, MmapExecIsRejected) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  // Deliberate divergence: Linux allows executable mappings of system-heap buffers, but
  // Starnix rejects them because device-backed buffers may not support being made executable.
  EXPECT_THAT(Map(buf, page_size(), PROT_READ | PROT_EXEC), SyscallResultIsErrno(EPERM));
}

TEST_F(DmaHeapTest, SyncValidatesFlags) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  constexpr uint64_t kSyncRead = DMA_BUF_SYNC_READ;
  constexpr uint64_t kSyncWrite = DMA_BUF_SYNC_WRITE;
  constexpr uint64_t kSyncRw = kSyncRead | kSyncWrite;
  constexpr uint64_t kSyncStart = DMA_BUF_SYNC_START;
  constexpr uint64_t kSyncEnd = DMA_BUF_SYNC_END;
  const uint64_t invalid[] = {
      0, kSyncEnd, uint64_t{0x80}, kSyncRw | uint64_t{0x80}, kSyncRw | (uint64_t{1} << 32U),
  };
  for (uint64_t flags : invalid) {
    dma_buf_sync sync = {.flags = flags};
    EXPECT_THAT(ioctl(buf.get(), DMA_BUF_IOCTL_SYNC, &sync), SyscallFailsWithErrno(EINVAL))
        << "flags=" << flags;
  }
  const uint64_t valid[] = {
      kSyncStart | kSyncRead,
      kSyncStart | kSyncWrite,
      kSyncStart | kSyncRw,
      kSyncEnd | kSyncRw,
  };
  for (uint64_t flags : valid) {
    dma_buf_sync sync = {.flags = flags};
    EXPECT_THAT(ioctl(buf.get(), DMA_BUF_IOCTL_SYNC, &sync), SyscallSucceeds())
        << "flags=" << flags;
  }
  EXPECT_THAT(ioctl(buf.get(), DMA_BUF_IOCTL_SYNC, nullptr), SyscallFailsWithErrno(EFAULT));
}

TEST_F(DmaHeapTest, SetNameValidatesName) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  EXPECT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, "cam_buf"), SyscallSucceeds());
  EXPECT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, ""), SyscallSucceeds());
  // `DMA_BUF_NAME_LEN` includes the terminating NUL.
  const std::string max_name(DMA_BUF_NAME_LEN - 1, 'a');
  EXPECT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, max_name.c_str()), SyscallSucceeds());
  const std::string long_name(DMA_BUF_NAME_LEN, 'x');
  EXPECT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, long_name.c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, nullptr), SyscallFailsWithErrno(EFAULT));
}

// Returns the value of `key` in `/proc/self/fdinfo/<fd>`, or nullopt if absent.
std::optional<std::string> FdInfoValue(int fd, std::string_view key) {
  std::string info;
  if (!files::ReadFileToString("/proc/self/fdinfo/" + std::to_string(fd), &info)) {
    ADD_FAILURE() << "failed to read fdinfo for fd " << fd;
    return std::nullopt;
  }
  const std::string prefix = std::string(key) + ":\t";
  std::istringstream lines(info);
  for (std::string line; std::getline(lines, line);) {
    if (line.starts_with(prefix)) {
      return line.substr(prefix.size());
    }
  }
  return std::nullopt;
}

TEST_F(DmaHeapTest, FdInfoReportsBufferDetails) {
  fbl::unique_fd buf = AllocBuffer(100, O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  EXPECT_EQ(FdInfoValue(buf.get(), "size"), std::to_string(page_size()));
  EXPECT_EQ(FdInfoValue(buf.get(), "exp_name"), "system");
  EXPECT_EQ(FdInfoValue(buf.get(), "name"), std::nullopt);

  ASSERT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, "cam_buf"), SyscallSucceeds());
  EXPECT_EQ(FdInfoValue(buf.get(), "name"), "cam_buf");
  // A failed rename keeps the previous name.
  const std::string long_name(DMA_BUF_NAME_LEN, 'x');
  ASSERT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, long_name.c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(FdInfoValue(buf.get(), "name"), "cam_buf");
  ASSERT_THAT(ioctl(buf.get(), DMA_BUF_SET_NAME_B, ""), SyscallSucceeds());
  EXPECT_EQ(FdInfoValue(buf.get(), "name"), "");
}

TEST_F(DmaHeapTest, FdInfoCountTracksDescriptorsAndMappings) {
  fbl::unique_fd buf = AllocBuffer(page_size(), O_RDWR | O_CLOEXEC);
  ASSERT_TRUE(buf.is_valid());
  // Only the descriptor: the reference held while the kernel shows fdinfo is left out.
  EXPECT_EQ(FdInfoValue(buf.get(), "count"), "1");

  fbl::unique_fd dup_fd(dup(buf.get()));
  ASSERT_TRUE(dup_fd.is_valid());
  EXPECT_EQ(FdInfoValue(buf.get(), "count"), "2");
  dup_fd.reset();
  EXPECT_EQ(FdInfoValue(buf.get(), "count"), "1");

  {
    auto mapping = Map(buf, page_size(), PROT_READ);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    EXPECT_EQ(FdInfoValue(buf.get(), "count"), "2");
  }
  EXPECT_EQ(FdInfoValue(buf.get(), "count"), "1");
}

}  // namespace
