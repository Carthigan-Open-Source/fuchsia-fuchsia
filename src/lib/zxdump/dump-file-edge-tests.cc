// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <sys/mman.h>
#include <unistd.h>

#include <cerrno>
#include <cstdio>
#include <cstring>
#include <limits>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "dump-file-mmap.h"
#include "dump-file.h"
#include "test-file.h"

namespace {

std::string_view AsString(zxdump::ByteView bytes) {
  return {reinterpret_cast<const char*>(bytes.data()), bytes.size()};
}

fbl::unique_fd MakePipeWithData(std::string_view data) {
  int pipefd[2] = {-1, -1};
  if (pipe(pipefd) != 0) {
    ADD_FAILURE() << strerror(errno);
    return {};
  }
  if (!data.empty()) {
    EXPECT_EQ(write(pipefd[1], data.data(), data.size()), static_cast<ssize_t>(data.size()));
  }
  close(pipefd[1]);
  return fbl::unique_fd{pipefd[0]};
}

TEST(ZxdumpTests, DumpFileMmapMoveAndShrinkToFit) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));

  // Verify move-construction leaves the source cleanly empty (no garbage munmap).
  {
    void* map =
        mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(map, MAP_FAILED);
    std::memset(map, 0x5a, page_size);
    zxdump::internal::DumpFile::Mmap orig{map, page_size};
    zxdump::internal::DumpFile::Mmap moved{std::move(orig)};
    EXPECT_EQ(orig.size(), 0u);  // NOLINT(bugprone-use-after-move)
    EXPECT_EQ(moved.size(), page_size);
    auto bytes = moved.ReadPermanent({0, 16});
    ASSERT_TRUE(bytes.is_ok()) << bytes.error_value();
    EXPECT_EQ((*bytes)[0], std::byte{0x5a});
  }

  // Exact page-multiple file: reading all pages and calling shrink_to_fit()
  // must NOT unmap past the end of the mapping or alter size().
  {
    zxdump::testing::TestFile test_file;
    std::vector<char> data(2 * page_size, 'x');
    data[0] = 'A';
    data[page_size] = 'B';
    data.back() = 'Z';
    ASSERT_EQ(fwrite(data.data(), 1, data.size(), test_file.stdio()), data.size());
    ASSERT_EQ(fflush(test_file.stdio()), 0);

    auto file = zxdump::internal::DumpFile::Open(test_file.RewoundFd(), true);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    ASSERT_EQ(file->size(), 2 * page_size);

    auto all = file->ReadPermanent({0, 2 * page_size});
    ASSERT_TRUE(all.is_ok()) << all.error_value();
    file->shrink_to_fit();
    EXPECT_EQ(file->size(), 2 * page_size);
    EXPECT_EQ((*all)[0], std::byte{'A'});
    EXPECT_EQ((*all)[page_size], std::byte{'B'});
    EXPECT_EQ((*all)[2 * page_size - 1], std::byte{'Z'});
  }

  // Exact page-multiple file with partial permanent read trims trailing page.
  {
    zxdump::testing::TestFile test_file;
    std::vector<char> data(2 * page_size, 'y');
    data[0] = 'P';
    ASSERT_EQ(fwrite(data.data(), 1, data.size(), test_file.stdio()), data.size());
    ASSERT_EQ(fflush(test_file.stdio()), 0);

    auto file = zxdump::internal::DumpFile::Open(test_file.RewoundFd(), true);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    auto head = file->ReadPermanent({0, 64});
    ASSERT_TRUE(head.is_ok()) << head.error_value();
    file->shrink_to_fit();
    EXPECT_EQ(file->size(), page_size);
    EXPECT_EQ((*head)[0], std::byte{'P'});
    // Second shrink_to_fit() is a safe no-op.
    file->shrink_to_fit();
    EXPECT_EQ(file->size(), page_size);
  }

  // Zero-byte ReadPermanent at EOF does not advance read_limit_, so
  // shrink_to_fit() still trims the entire mapping to size 0.
  {
    zxdump::testing::TestFile test_file;
    std::vector<char> data(2 * page_size, 'z');
    ASSERT_EQ(fwrite(data.data(), 1, data.size(), test_file.stdio()), data.size());
    ASSERT_EQ(fflush(test_file.stdio()), 0);

    auto file = zxdump::internal::DumpFile::Open(test_file.RewoundFd(), true);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    auto zero = file->ReadPermanent({2 * page_size, 0});
    ASSERT_TRUE(zero.is_ok()) << zero.error_value();
    EXPECT_TRUE(zero->empty());
    file->shrink_to_fit();
    EXPECT_EQ(file->size(), 0u);
    file->shrink_to_fit();
    EXPECT_EQ(file->size(), 0u);
  }
}

TEST(ZxdumpTests, DumpFileMmapBoundsAndZeroSize) {
  constexpr std::string_view kData = "hello world";
  zxdump::testing::TestFile test_file;
  ASSERT_EQ(fwrite(kData.data(), 1, kData.size(), test_file.stdio()), kData.size());
  ASSERT_EQ(fflush(test_file.stdio()), 0);

  auto file = zxdump::internal::DumpFile::Open(test_file.RewoundFd(), true);
  ASSERT_TRUE(file.is_ok()) << file.error_value();

  // Zero-byte reads at valid offsets (including EOF) succeed with empty span.
  for (uint64_t off : {uint64_t{0}, uint64_t{5}, uint64_t{kData.size()}}) {
    auto res = file->ReadEphemeral({off, 0});
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_TRUE(res->empty());
  }

  // Non-probe reads extending past EOF or starting past EOF return TruncatedDump.
  for (zxdump::internal::FileRange bad : {
           zxdump::internal::FileRange{0, kData.size() + 1},
           zxdump::internal::FileRange{kData.size(), 1},
           zxdump::internal::FileRange{kData.size() + 10, 4},
           zxdump::internal::FileRange{0, std::numeric_limits<uint64_t>::max()},
       }) {
    auto eph = file->ReadEphemeral(bad);
    ASSERT_TRUE(eph.is_error());
    EXPECT_EQ(eph.error_value().status_, ZX_ERR_OUT_OF_RANGE);

    auto mem = file->ReadMemory(bad);
    ASSERT_TRUE(mem.is_error());
    EXPECT_EQ(mem.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // ReadProbe past EOF returns the available prefix (or empty if offset >= size).
  {
    auto probe = file->ReadProbe({6, 100});
    ASSERT_TRUE(probe.is_ok()) << probe.error_value();
    EXPECT_EQ(AsString(*probe), "world");

    auto past = file->ReadProbe({kData.size() + 5, 10});
    ASSERT_TRUE(past.is_ok()) << past.error_value();
    EXPECT_TRUE(past->empty());
  }
}

TEST(ZxdumpTests, DumpFileStdioBoundsAndPipeEdgeCases) {
  constexpr std::string_view kData = "0123456789";

  // Regular file (non-mmap Stdio): short ReadMemory returns TruncatedDump, and
  // huge requested sizes don't OOM.
  {
    zxdump::testing::TestFile test_file;
    ASSERT_EQ(fwrite(kData.data(), 1, kData.size(), test_file.stdio()), kData.size());
    ASSERT_EQ(fflush(test_file.stdio()), 0);

    auto file = zxdump::internal::DumpFile::Open(test_file.RewoundFd(), false);
    ASSERT_TRUE(file.is_ok()) << file.error_value();

    auto mem = file->ReadMemory({0, kData.size() + 1});
    ASSERT_TRUE(mem.is_error());
    EXPECT_EQ(mem.error_value().status_, ZX_ERR_OUT_OF_RANGE);

    auto huge = file->ReadEphemeral({0, std::numeric_limits<size_t>::max()});
    ASSERT_TRUE(huge.is_error());
    EXPECT_EQ(huge.error_value().status_, ZX_ERR_OUT_OF_RANGE);

    auto past = file->ReadProbe({kData.size() + 50, 10});
    ASSERT_TRUE(past.is_ok()) << past.error_value();
    EXPECT_TRUE(past->empty());
  }

  // Zero-byte regular file (mmap falls back to Stdio with size == 0): behaves
  // consistently with empty pipes/Mmap rather than failing ZX_ERR_NOT_SUPPORTED.
  for (bool try_mmap : {true, false}) {
    SCOPED_TRACE(try_mmap ? "empty-file-mmap-fallback" : "empty-file-stdio");
    zxdump::testing::TestFile empty;
    auto file = zxdump::internal::DumpFile::Open(empty.RewoundFd(), try_mmap);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    EXPECT_EQ(file->size(), 0u);

    auto probe = file->ReadProbe({0, 10});
    ASSERT_TRUE(probe.is_ok()) << probe.error_value();
    EXPECT_TRUE(probe->empty());

    auto zero = file->ReadEphemeral({0, 0});
    ASSERT_TRUE(zero.is_ok()) << zero.error_value();
    EXPECT_TRUE(zero->empty());

    auto eph = file->ReadEphemeral({0, 1});
    ASSERT_TRUE(eph.is_error());
    EXPECT_EQ(eph.error_value().status_, ZX_ERR_OUT_OF_RANGE);

    auto perm = file->ReadPermanent({0, 1});
    ASSERT_TRUE(perm.is_error());
    EXPECT_EQ(perm.error_value().status_, ZX_ERR_OUT_OF_RANGE);

    auto mem = file->ReadMemory({0, 1});
    ASSERT_TRUE(mem.is_error());
    EXPECT_EQ(mem.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Pipe: short ReadProbe followed by overlapping backward read must not
  // over-read ephemeral_buffer_ beyond the actual bytes read.
  {
    auto file = zxdump::internal::DumpFile::Open(MakePipeWithData(kData));
    ASSERT_TRUE(file.is_ok()) << file.error_value();

    auto probe1 = file->ReadProbe({0, 100});
    ASSERT_TRUE(probe1.is_ok()) << probe1.error_value();
    EXPECT_EQ(AsString(*probe1), kData);

    auto probe2 = file->ReadProbe({2, 50});
    ASSERT_TRUE(probe2.is_ok()) << probe2.error_value();
    EXPECT_EQ(AsString(*probe2), "23456789");

    auto mem = file->ReadMemory({2, 50});
    ASSERT_TRUE(mem.is_error());
    EXPECT_EQ(mem.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Pipe: skipping forward past EOF returns empty for ReadProbe and
  // TruncatedDump (not ZX_ERR_IO) for ReadEphemeral.
  {
    auto file = zxdump::internal::DumpFile::Open(MakePipeWithData(kData));
    ASSERT_TRUE(file.is_ok()) << file.error_value();

    auto probe = file->ReadProbe({50, 10});
    ASSERT_TRUE(probe.is_ok()) << probe.error_value();
    EXPECT_TRUE(probe->empty());
  }
  {
    auto file = zxdump::internal::DumpFile::Open(MakePipeWithData(kData));
    ASSERT_TRUE(file.is_ok()) << file.error_value();

    auto eph = file->ReadEphemeral({50, 10});
    ASSERT_TRUE(eph.is_error());
    EXPECT_EQ(eph.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Pipe: huge requested size does not OOM before hitting EOF.
  {
    auto file = zxdump::internal::DumpFile::Open(MakePipeWithData(kData));
    ASSERT_TRUE(file.is_ok()) << file.error_value();

    auto huge = file->ReadEphemeral({0, std::numeric_limits<uint64_t>::max()});
    ASSERT_TRUE(huge.is_error());
    EXPECT_EQ(huge.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }
}

}  // namespace
