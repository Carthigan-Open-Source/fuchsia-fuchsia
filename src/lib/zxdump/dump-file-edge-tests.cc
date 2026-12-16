// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/testing/ehdr.h>
#include <lib/elfldltl/testing/note.h>
#include <lib/zxdump/task.h>
#include <lib/zxdump/zstd-writer.h>
#include <sys/mman.h>
#include <unistd.h>

#include <array>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <limits>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "core.h"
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

void WriteCompressed(zxdump::testing::TestFile& out, zxdump::ByteView payload) {
  fbl::unique_fd fd{dup(fileno(out.stdio()))};
  ASSERT_TRUE(fd);
  zxdump::ZstdWriter writer(std::move(fd));
  if (!payload.empty()) {
    auto write_res = writer.WriteCallback()(0, payload);
    ASSERT_TRUE(write_res.is_ok()) << write_res.error_value();
  }
  auto finish = writer.Finish();
  ASSERT_TRUE(finish.is_ok()) << finish.error_value();
}

TEST(ZxdumpTests, DumpFileZstdMultiChunkAndForwardSkip) {
  // Exceed 2x ZSTD_DStreamOutSize() (128 KiB) with a non-repeating pattern so
  // offsets and skips are unambiguous.
  constexpr size_t kSize = 300 * 1024;
  std::vector<std::byte> payload(kSize);
  for (size_t i = 0; i < kSize; ++i) {
    payload[i] = static_cast<std::byte>((i * 131 + (i >> 8) * 17 + 7) & 0xff);
  }

  zxdump::testing::TestFile compressed;
  ASSERT_NO_FATAL_FAILURE(WriteCompressed(compressed, payload));

  for (bool try_mmap : {true, false}) {
    SCOPED_TRACE(try_mmap ? "mmap" : "stdio");
    auto file = zxdump::internal::DumpFile::Open(compressed.RewoundFd(), try_mmap);
    ASSERT_TRUE(file.is_ok()) << file.error_value();

    auto header = file->ReadProbe({.offset = 0, .size = zxdump::internal::kHeaderProbeSize});
    ASSERT_TRUE(header.is_ok()) << header.error_value();
    ASSERT_TRUE(zxdump::internal::DumpFile::IsCompressed(*header));

    auto zstd = file->Decompress({.offset = 0, .size = file->size()}, *header);
    ASSERT_TRUE(zstd.is_ok()) << zstd.error_value();

    // Ephemeral view must remain intact across a subsequent ReadPermanent.
    auto eph = zstd->ReadEphemeral({.offset = 0, .size = 64});
    ASSERT_TRUE(eph.is_ok()) << eph.error_value();
    ASSERT_EQ(eph->size(), 64u);
    EXPECT_EQ(std::memcmp(eph->data(), payload.data(), 64), 0);

    // Multi-chunk permanent read extending well past initial output buffer.
    constexpr size_t kPermOff = 32;
    constexpr size_t kPermSize = 200 * 1024;
    auto perm = zstd->ReadPermanent({.offset = kPermOff, .size = kPermSize});
    ASSERT_TRUE(perm.is_ok()) << perm.error_value();
    ASSERT_EQ(perm->size(), kPermSize);
    EXPECT_EQ(std::memcmp(perm->data(), payload.data() + kPermOff, kPermSize), 0);
    // Prior ephemeral view is still valid until the next ephemeral/probe call.
    EXPECT_EQ(std::memcmp(eph->data(), payload.data(), 64), 0);

    // Forward skip past the current buffer must decompress and discard
    // intervening bytes rather than relabeling earlier stream offsets.
    constexpr size_t kSkipOff = 250 * 1024;
    constexpr size_t kSkipSize = 16 * 1024;
    auto mem = zstd->ReadMemory({.offset = kSkipOff, .size = kSkipSize});
    ASSERT_TRUE(mem.is_ok()) << mem.error_value();
    ASSERT_EQ(mem->size_bytes(), kSkipSize);
    EXPECT_EQ(std::memcmp(mem->data(), payload.data() + kSkipOff, kSkipSize), 0);

    // ReadProbe extending past EOF clamps cleanly without subspan UB.
    constexpr size_t kTailOff = 295 * 1024;
    auto tail = zstd->ReadProbe({.offset = kTailOff, .size = 20 * 1024});
    ASSERT_TRUE(tail.is_ok()) << tail.error_value();
    ASSERT_EQ(tail->size(), kSize - kTailOff);
    EXPECT_EQ(std::memcmp(tail->data(), payload.data() + kTailOff, tail->size()), 0);

    // Non-probe read past EOF returns TruncatedDump; backward read is refused.
    auto past = zstd->ReadEphemeral({.offset = kSize, .size = 1});
    ASSERT_TRUE(past.is_error());
    EXPECT_EQ(past.error_value().status_, ZX_ERR_OUT_OF_RANGE);

    auto back = zstd->ReadEphemeral({.offset = 0, .size = 1});
    ASSERT_TRUE(back.is_error());
    EXPECT_EQ(back.error_value().status_, ZX_ERR_IO_REFUSED);

    // Permanent view remains valid after shrink_to_fit() and subsequent reads fail cleanly.
    zstd->shrink_to_fit();
    EXPECT_GT(zstd->size(), 0u);
    EXPECT_EQ(std::memcmp(perm->data(), payload.data() + kPermOff, kPermSize), 0);
    auto after_shrink = zstd->ReadEphemeral({.offset = kSize, .size = 0});
    ASSERT_TRUE(after_shrink.is_error());
    EXPECT_EQ(after_shrink.error_value().status_, ZX_ERR_NOT_SUPPORTED);
  }
}

TEST(ZxdumpTests, DumpFileZstdTruncatedBoundedAndSteal) {
  constexpr std::string_view kPayload = "abcdefghijklmnopqrstuvwxyz0123456789";
  zxdump::testing::TestFile compressed;
  ASSERT_NO_FATAL_FAILURE(WriteCompressed(compressed, std::as_bytes(std::span{kPayload})));

  // Read compressed bytes into memory.
  std::vector<std::byte> zstd_bytes;
  {
    auto file = zxdump::internal::DumpFile::Open(compressed.RewoundFd(), true);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    auto all = file->ReadEphemeral({.offset = 0, .size = file->size()});
    ASSERT_TRUE(all.is_ok()) << all.error_value();
    zstd_bytes.assign(all->begin(), all->end());
  }
  ASSERT_GT(zstd_bytes.size(), 10u);

  // Truncated compressed stream must return TruncatedDump instead of looping.
  {
    zxdump::testing::TestFile truncated;
    const size_t trunc_size = zstd_bytes.size() / 2;
    ASSERT_EQ(fwrite(zstd_bytes.data(), 1, trunc_size, truncated.stdio()), trunc_size);
    ASSERT_EQ(fflush(truncated.stdio()), 0);

    auto file = zxdump::internal::DumpFile::Open(truncated.RewoundFd(), true);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    auto header = file->ReadProbe({.offset = 0, .size = 4});
    ASSERT_TRUE(header.is_ok()) << header.error_value();
    auto zstd = file->Decompress({.offset = 0, .size = file->size()}, *header);
    ASSERT_TRUE(zstd.is_ok()) << zstd.error_value();

    auto res = zstd->ReadEphemeral({.offset = 0, .size = kPayload.size()});
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Embedded zstd member with trailing garbage respects its FileRange end.
  {
    zxdump::testing::TestFile embedded;
    constexpr std::string_view kPrefix = "PREFIX_PADDING!!";
    constexpr std::string_view kTrailing = "\xff\xff\xff\xffTRAILING_GARBAGE";
    ASSERT_EQ(fwrite(kPrefix.data(), 1, kPrefix.size(), embedded.stdio()), kPrefix.size());
    ASSERT_EQ(fwrite(zstd_bytes.data(), 1, zstd_bytes.size(), embedded.stdio()), zstd_bytes.size());
    ASSERT_EQ(fwrite(kTrailing.data(), 1, kTrailing.size(), embedded.stdio()), kTrailing.size());
    ASSERT_EQ(fflush(embedded.stdio()), 0);

    auto file = zxdump::internal::DumpFile::Open(embedded.RewoundFd(), true);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    const zxdump::internal::FileRange range = {
        .offset = kPrefix.size(),
        .size = zstd_bytes.size(),
    };
    auto header = file->ReadProbe({.offset = range.offset, .size = 4});
    ASSERT_TRUE(header.is_ok()) << header.error_value();
    auto zstd = file->Decompress(range, *header);
    ASSERT_TRUE(zstd.is_ok()) << zstd.error_value();

    // Huge bogus read size must fail cleanly without OOM.
    auto huge = zstd->ReadEphemeral({.offset = 0, .size = std::numeric_limits<uint64_t>::max()});
    ASSERT_TRUE(huge.is_error());
    EXPECT_EQ(huge.error_value().status_, ZX_ERR_OUT_OF_RANGE);

    // Exact permanent read followed by a follow-up probe must not leave a
    // stale buffer_range_ pointing at an empty stolen buffer_.
    auto first = zstd->ReadPermanent({.offset = 0, .size = 10});
    ASSERT_TRUE(first.is_ok()) << first.error_value();
    EXPECT_EQ(AsString(*first), kPayload.substr(0, 10));

    auto rest = zstd->ReadProbe({.offset = 10, .size = 100});
    ASSERT_TRUE(rest.is_ok()) << rest.error_value();
    EXPECT_EQ(AsString(*rest), kPayload.substr(10));
  }

  // Sticky decompression error: a corrupt payload after a valid frame header
  // returns ZX_ERR_IO_DATA_INTEGRITY and subsequent reads return the same
  // sticky error instead of calling ZSTD_decompressStream on an error-state
  // context.
  {
    std::vector<std::byte> large_payload(64 * 1024);
    for (size_t i = 0; i < large_payload.size(); ++i) {
      large_payload[i] = static_cast<std::byte>((i * 73 + (i >> 6) * 29) & 0xff);
    }
    zxdump::testing::TestFile large_compressed;
    ASSERT_NO_FATAL_FAILURE(WriteCompressed(large_compressed, large_payload));

    std::vector<std::byte> corrupt;
    {
      auto file = zxdump::internal::DumpFile::Open(large_compressed.RewoundFd(), true);
      ASSERT_TRUE(file.is_ok()) << file.error_value();
      auto all = file->ReadEphemeral({.offset = 0, .size = file->size()});
      ASSERT_TRUE(all.is_ok()) << all.error_value();
      corrupt.assign(all->begin(), all->end());
    }
    ASSERT_GT(corrupt.size(), 16u);
    // Flip bytes near the end of the compressed stream (past the 4-byte probe)
    // so Decompress() succeeds and the subsequent Read() triggers ZSTD_isError.
    for (size_t i = corrupt.size() - 8; i < corrupt.size(); ++i) {
      corrupt[i] ^= std::byte{0xff};
    }

    zxdump::testing::TestFile corrupt_file;
    ASSERT_EQ(fwrite(corrupt.data(), 1, corrupt.size(), corrupt_file.stdio()), corrupt.size());
    ASSERT_EQ(fflush(corrupt_file.stdio()), 0);

    auto file = zxdump::internal::DumpFile::Open(corrupt_file.RewoundFd(), true);
    ASSERT_TRUE(file.is_ok()) << file.error_value();
    auto header = file->ReadProbe({.offset = 0, .size = 4});
    ASSERT_TRUE(header.is_ok()) << header.error_value();
    auto zstd = file->Decompress({.offset = 0, .size = file->size()}, *header);
    ASSERT_TRUE(zstd.is_ok()) << zstd.error_value();

    auto err1 = zstd->ReadEphemeral({.offset = 0, .size = large_payload.size()});
    ASSERT_TRUE(err1.is_error());
    EXPECT_EQ(err1.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);

    auto err2 = zstd->ReadProbe({.offset = 0, .size = 16});
    ASSERT_TRUE(err2.is_error());
    EXPECT_EQ(err2.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
  }
}

TEST(ZxdumpTests, DumpFileZstdInsertReadMemoryFalseKeepsPermanentData) {
  constexpr zx_koid_t kProcessKoid = 4242;
  constexpr std::string_view kProcessName = "compressed-core-proc";

  std::vector<std::byte> notes;
  const zx_info_handle_basic_t basic = {
      .koid = kProcessKoid,
      .type = ZX_OBJ_TYPE_PROCESS,
  };
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_HANDLE_BASIC,
                                             std::as_bytes(std::span{&basic, 1}));
  std::array<char, ZX_MAX_NAME_LEN> prop_name{};
  kProcessName.copy(prop_name.data(), prop_name.size() - 1);
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessPropertyNoteName, ZX_PROP_NAME,
                                             std::as_bytes(std::span{prop_name}));

  const zxdump::Elf::Ehdr ehdr = elfldltl::testing::MakeEhdr<zxdump::Elf>(
      elfldltl::ElfType::kCore, elfldltl::ElfMachine::kNative, 1);
  const zxdump::Elf::Phdr phdr = {
      .type = elfldltl::ElfPhdrType::kNote,
      .offset = sizeof(ehdr) + sizeof(phdr),
      .filesz = notes.size(),
      .align = zxdump::NoteAlign(),
  };

  std::vector<std::byte> core;
  auto append_bytes = [&core](zxdump::ByteView v) { core.insert(core.end(), v.begin(), v.end()); };
  append_bytes(std::as_bytes(std::span{&ehdr, 1}));
  append_bytes(std::as_bytes(std::span{&phdr, 1}));
  append_bytes(notes);

  zxdump::testing::TestFile compressed_core;
  ASSERT_NO_FATAL_FAILURE(WriteCompressed(compressed_core, core));

  // Insert with read_memory=false on an mmap-backed compressed core must keep
  // the Zstd DumpFile's permanent buffers alive after dropping the Mmap.
  zxdump::TaskHolder holder;
  auto insert_res = holder.Insert(compressed_core.RewoundFd(), /*read_memory=*/false);
  ASSERT_TRUE(insert_res.is_ok()) << insert_res.error_value();

  auto proc = holder.root_job().find(kProcessKoid);
  ASSERT_TRUE(proc.is_ok()) << proc.error_value();
  ASSERT_EQ(proc->get().type(), ZX_OBJ_TYPE_PROCESS);
  auto name = proc->get().get_property<ZX_PROP_NAME>();
  ASSERT_TRUE(name.is_ok()) << name.error_value();
  EXPECT_EQ(std::string_view(name->data(), kProcessName.size()), kProcessName);
}

}  // namespace
