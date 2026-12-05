// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/testing/ehdr.h>
#include <lib/elfldltl/testing/note.h>
#include <lib/zxdump/task.h>
#include <lib/zxdump/types.h>
#include <zircon/syscalls/object.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <limits>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include <gtest/gtest.h>

#include "core.h"
#include "job-archive.h"
#include "test-file.h"

namespace {

constexpr uint64_t kPageSize = 4096;

void AppendBytes(std::vector<std::byte>& out, std::span<const std::byte> data) {
  out.insert(out.end(), data.begin(), data.end());
}

struct SegmentSpec {
  uint64_t vaddr;
  uint64_t memsz;
  std::vector<std::byte> data;
  // Optional extra page-aligned padding inserted before this segment in the file
  // so it is not file-contiguous with the preceding segment.
  uint64_t extra_file_gap = 0;
  // If true, keep p_offset equal to the current file offset even when filesz == 0.
  bool keep_offset_when_empty = false;
};

std::vector<std::byte> MakeMemoryCore(zx_koid_t koid, std::span<const SegmentSpec> segments) {
  std::vector<std::byte> notes;
  const zx_info_handle_basic_t proc_basic = {
      .koid = koid,
      .type = ZX_OBJ_TYPE_PROCESS,
  };
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_HANDLE_BASIC,
                                             std::as_bytes(std::span{&proc_basic, 1}));

  const uint16_t phnum = static_cast<uint16_t>(1 + segments.size());
  const zxdump::Elf::Ehdr ehdr = elfldltl::testing::MakeEhdr<zxdump::Elf>(
      elfldltl::ElfType::kCore, elfldltl::ElfMachine::kX86_64, phnum);

  const size_t note_offset = sizeof(ehdr) + phnum * sizeof(zxdump::Elf::Phdr);
  const zxdump::Elf::Phdr note_phdr = {
      .type = elfldltl::ElfPhdrType::kNote,
      .offset = note_offset,
      .filesz = notes.size(),
      .align = zxdump::NoteAlign(),
  };

  size_t file_offset = (note_offset + notes.size() + kPageSize - 1) & ~(kPageSize - 1);
  std::vector<zxdump::Elf::Phdr> load_phdrs;
  load_phdrs.reserve(segments.size());

  for (const auto& seg : segments) {
    file_offset += seg.extra_file_gap;
    if (!seg.data.empty()) {
      file_offset = (file_offset + kPageSize - 1) & ~(kPageSize - 1);
    }
    const uint64_t seg_offset = (!seg.data.empty() || seg.keep_offset_when_empty) ? file_offset : 0;
    load_phdrs.push_back({
        .type = elfldltl::ElfPhdrType::kLoad,
        .flags = zxdump::Elf::Phdr::kRead,
        .offset = seg_offset,
        .vaddr = seg.vaddr,
        .filesz = seg.data.size(),
        .memsz = seg.memsz,
        .align = kPageSize,
    });
    file_offset += seg.data.size();
  }

  std::vector<std::byte> out;
  AppendBytes(out, std::as_bytes(std::span{&ehdr, 1}));
  AppendBytes(out, std::as_bytes(std::span{&note_phdr, 1}));
  AppendBytes(out, std::as_bytes(std::span{load_phdrs}));
  AppendBytes(out, notes);

  for (size_t i = 0; i < segments.size(); ++i) {
    if (!segments[i].data.empty()) {
      out.resize(load_phdrs[i].offset, std::byte{0});
      AppendBytes(out, segments[i].data);
    }
  }
  return out;
}

std::vector<std::byte> FillBytes(size_t n, uint8_t start) {
  std::vector<std::byte> out(n);
  for (size_t i = 0; i < n; ++i) {
    out[i] = static_cast<std::byte>((start + i) & 0xff);
  }
  return out;
}

zxdump::Process& InsertCore(zxdump::TaskHolder& holder, std::span<const std::byte> core,
                            zx_koid_t koid) {
  zxdump::testing::TestFile file;
  EXPECT_EQ(fwrite(core.data(), 1, core.size(), file.stdio()), core.size());
  EXPECT_EQ(fflush(file.stdio()), 0);
  auto res = holder.Insert(file.RewoundFd(), true);
  EXPECT_TRUE(res.is_ok()) << res.error_value();
  auto found = holder.root_job().find(koid);
  EXPECT_TRUE(found.is_ok()) << found.error_value();
  return static_cast<zxdump::Process&>(found->get());
}

TEST(ZxdumpTests, ReadMemoryCoalesceThreeSegmentsAndEmptyNeighbor) {
  // Three contiguous file-backed segments followed by an elided (filesz == 0)
  // segment whose p_offset equals the end of the third segment.
  const SegmentSpec segments[] = {
      {.vaddr = 0x10000, .memsz = kPageSize, .data = FillBytes(kPageSize, 0x10)},
      {.vaddr = 0x11000, .memsz = kPageSize, .data = FillBytes(kPageSize, 0x20)},
      {.vaddr = 0x12000, .memsz = kPageSize, .data = FillBytes(kPageSize, 0x30)},
      {.vaddr = 0x13000, .memsz = kPageSize, .data = {}, .keep_offset_when_empty = true},
  };
  auto core = MakeMemoryCore(100, segments);
  zxdump::TaskHolder holder;
  zxdump::Process& proc = InsertCore(holder, core, 100);

  // Reading across all three segments must succeed without looping forever on
  // the fourth filesz == 0 segment.
  auto res = proc.read_memory<std::byte>(0x10000, 3 * kPageSize, zxdump::ReadMemorySize::kExact);
  ASSERT_TRUE(res.is_ok()) << res.error_value();
  ASSERT_EQ(res->size(), 3 * kPageSize);
  EXPECT_EQ((**res)[0], std::byte{0x10});
  EXPECT_EQ((**res)[kPageSize], std::byte{0x20});
  EXPECT_EQ((**res)[2 * kPageSize], std::byte{0x30});
}

TEST(ZxdumpTests, ReadMemoryLessShortReads) {
  // Segment 1: 1 page present + 1 page elided tail.
  // Segment 2 (contiguous vaddr, non-contiguous file offset): 1 page present.
  // Unmapped gap after 0x23000.
  const SegmentSpec segments[] = {
      {.vaddr = 0x20000, .memsz = 2 * kPageSize, .data = FillBytes(kPageSize, 0x40)},
      {.vaddr = 0x22000,
       .memsz = kPageSize,
       .data = FillBytes(kPageSize, 0x80),
       .extra_file_gap = kPageSize},
  };
  auto core = MakeMemoryCore(200, segments);
  zxdump::TaskHolder holder;
  zxdump::Process& proc = InsertCore(holder, core, 200);

  // kLess crossing from present data into elided tail returns the present prefix.
  {
    auto res =
        proc.read_memory<std::byte>(0x20000 + kPageSize - 16, 64, zxdump::ReadMemorySize::kLess);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    ASSERT_EQ(res->size(), 16u);
    EXPECT_EQ((**res)[0], static_cast<std::byte>((0x40 + kPageSize - 16) & 0xff));
  }

  // kLess starting inside the elided tail returns an empty buffer.
  {
    auto res = proc.read_memory<std::byte>(0x21000, 64, zxdump::ReadMemorySize::kLess);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_TRUE(res->empty());
  }

  // kLess crossing from present data into an unmapped gap returns the present prefix.
  {
    auto res =
        proc.read_memory<std::byte>(0x22000 + kPageSize - 32, 128, zxdump::ReadMemorySize::kLess);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    ASSERT_EQ(res->size(), 32u);
    EXPECT_EQ((**res)[0], static_cast<std::byte>((0x80 + kPageSize - 32) & 0xff));
  }
}

TEST(ZxdumpTests, ReadMemoryExactAndMoreAcrossNonContiguousAndElided) {
  // Segments 1 and 2 are adjacent in vaddr but separated in the file.
  // Segment 3 is adjacent in vaddr and elided.
  const SegmentSpec segments[] = {
      {.vaddr = 0x30000, .memsz = kPageSize, .data = FillBytes(kPageSize, 0x11)},
      {.vaddr = 0x31000,
       .memsz = kPageSize,
       .data = FillBytes(kPageSize, 0x22),
       .extra_file_gap = kPageSize},
      {.vaddr = 0x32000, .memsz = kPageSize, .data = {}},
  };
  auto core = MakeMemoryCore(300, segments);
  zxdump::TaskHolder holder;
  zxdump::Process& proc = InsertCore(holder, core, 300);

  // kExact across non-file-contiguous segments gathers bytes cleanly.
  {
    auto res =
        proc.read_memory<std::byte>(0x30000 + kPageSize - 8, 16, zxdump::ReadMemorySize::kExact);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    ASSERT_EQ(res->size(), 16u);
    for (size_t i = 0; i < 8; ++i) {
      EXPECT_EQ((**res)[i], static_cast<std::byte>((0x11 + kPageSize - 8 + i) & 0xff));
      EXPECT_EQ((**res)[8 + i], static_cast<std::byte>((0x22 + i) & 0xff));
    }
  }

  // kMore across non-file-contiguous segments also gathers at least the requested bytes.
  {
    auto res =
        proc.read_memory<std::byte>(0x30000 + kPageSize - 8, 16, zxdump::ReadMemorySize::kMore);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    ASSERT_GE(res->size(), 16u);
    EXPECT_EQ((**res)[8], std::byte{0x22});
  }

  // kExact crossing into an elided segment returns an empty buffer (not abort).
  {
    auto res =
        proc.read_memory<std::byte>(0x31000 + kPageSize - 8, 16, zxdump::ReadMemorySize::kExact);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_TRUE(res->empty());
  }

  // kExact crossing from present or elided memory into unmapped memory fails with NO_MEMORY.
  {
    auto res =
        proc.read_memory<std::byte>(0x32000 + kPageSize - 8, 16, zxdump::ReadMemorySize::kExact);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_NO_MEMORY);
  }
}

TEST(ZxdumpTests, ReadMemoryZeroAndOverflow) {
  const SegmentSpec segments[] = {
      {.vaddr = 0x40000, .memsz = kPageSize, .data = FillBytes(kPageSize, 0x55)},
  };
  auto core = MakeMemoryCore(400, segments);
  zxdump::TaskHolder holder;
  zxdump::Process& proc = InsertCore(holder, core, 400);

  // Zero-length read returns an empty buffer without error or assert.
  {
    auto res = proc.read_memory<uint32_t>(0x40000, 0);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_TRUE(res->empty());
  }

  // count * sizeof(T) overflow is rejected with ZX_ERR_INVALID_ARGS.
  {
    auto res = proc.read_memory<uint64_t>(0x40000, std::numeric_limits<size_t>::max() / 2);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_INVALID_ARGS);
  }

  // vaddr + size overflow is rejected cleanly with ZX_ERR_NO_MEMORY.
  {
    auto res = proc.read_memory<std::byte>(0x40000, std::numeric_limits<size_t>::max(),
                                           zxdump::ReadMemorySize::kExact);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_NO_MEMORY);
  }
}

TEST(ZxdumpTests, ReadMemoryMisalignedLessCopy) {
  // Embed the core dump inside an archive at offset 2 mod 4 so uint32_t reads
  // require copying into an AlignedBufferImpl.
  std::vector<std::byte> page(kPageSize, std::byte{0});
  const uint32_t kWords[4] = {0x11223344u, 0x55667788u, 0x99aabbcdu, 0xdeadbeefu};
  std::memcpy(page.data() + kPageSize - sizeof(kWords), kWords, sizeof(kWords));
  const SegmentSpec segments[] = {
      {.vaddr = 0x50000, .memsz = kPageSize, .data = std::move(page)},
  };
  auto core = MakeMemoryCore(500, segments);

  auto make_hdr = [](std::string_view name, size_t size) {
    zxdump::ar_hdr hdr;
    constexpr auto fill = [](std::span<char> field, std::string_view value) {
      std::memset(field.data(), ' ', field.size());
      value.copy(field.data(), field.size());
    };
    fill(hdr.ar_name, name);
    fill(hdr.ar_date, "0");
    fill(hdr.ar_uid, "0");
    fill(hdr.ar_gid, "0");
    fill(hdr.ar_mode, "400");
    fill(hdr.ar_size, std::to_string(size));
    fill(hdr.ar_fmag, zxdump::ar_hdr::kMagic);
    return hdr;
  };

  std::vector<std::byte> archive;
  AppendBytes(archive,
              std::as_bytes(std::span{zxdump::kArchiveMagic.data(), zxdump::kArchiveMagic.size()}));
  const zxdump::ar_hdr pad_hdr = make_hdr("ZirconDump.x.txt", 1);
  AppendBytes(archive, std::as_bytes(std::span{&pad_hdr, 1}));
  archive.push_back(std::byte{'x'});
  archive.push_back(std::byte{'\n'});
  const zxdump::ar_hdr core_hdr = make_hdr("core.500", core.size());
  AppendBytes(archive, std::as_bytes(std::span{&core_hdr, 1}));
  ASSERT_EQ(archive.size() % sizeof(uint32_t), 2u);
  AppendBytes(archive, core);

  zxdump::TaskHolder holder;
  zxdump::Process& proc = InsertCore(holder, archive, 500);

  // Request far more words than remain in the segment with kLess; only the 4
  // remaining words should be copied and aligned.
  auto res = proc.read_memory<uint32_t>(0x50000 + kPageSize - sizeof(kWords), 1024,
                                        zxdump::ReadMemorySize::kLess);
  ASSERT_TRUE(res.is_ok()) << res.error_value();
  ASSERT_EQ(res->size(), 4u);
  EXPECT_EQ(reinterpret_cast<uintptr_t>(res->data()) % alignof(uint32_t), 0u);
  for (size_t i = 0; i < 4; ++i) {
    EXPECT_EQ((**res)[i], kWords[i]);
  }
}

TEST(ZxdumpTests, ReadMemoryStringAcrossSegmentBoundaries) {
  using namespace std::literals;

  // Place a UTF-8 string across the boundary of two non-file-contiguous
  // segments, a UTF-16 string across a second non-file-contiguous boundary,
  // and a partially elided string crossing into an elided segment.
  std::vector<std::byte> seg1(kPageSize, std::byte{'A'});
  std::vector<std::byte> seg2(kPageSize, std::byte{'B'});
  std::vector<std::byte> seg3(kPageSize, std::byte{'C'});

  constexpr std::string_view kCrossText = "hello across segments";
  constexpr size_t kTextPrefix = 6;
  std::memcpy(seg1.data() + kPageSize - kTextPrefix, kCrossText.data(), kTextPrefix);
  std::memcpy(seg2.data(), kCrossText.data() + kTextPrefix, kCrossText.size() - kTextPrefix + 1);

  constexpr std::u16string_view kCrossU16 = u"wide_across_boundary";
  constexpr size_t kU16PrefixChars = 5;
  constexpr size_t kU16PrefixBytes = kU16PrefixChars * sizeof(char16_t);
  std::memcpy(seg2.data() + kPageSize - kU16PrefixBytes, kCrossU16.data(), kU16PrefixBytes);
  std::memcpy(seg3.data(), kCrossU16.data() + kU16PrefixChars,
              (kCrossU16.size() - kU16PrefixChars + 1) * sizeof(char16_t));

  // Unterminated string at end of seg3 runs into elided seg4.
  constexpr std::string_view kPartial = "part";
  std::memcpy(seg3.data() + kPageSize - kPartial.size(), kPartial.data(), kPartial.size());

  const SegmentSpec segments[] = {
      {.vaddr = 0x60000, .memsz = kPageSize, .data = std::move(seg1)},
      {.vaddr = 0x61000, .memsz = kPageSize, .data = std::move(seg2), .extra_file_gap = kPageSize},
      {.vaddr = 0x62000, .memsz = kPageSize, .data = std::move(seg3), .extra_file_gap = kPageSize},
      {.vaddr = 0x63000, .memsz = kPageSize, .data = {}},
  };
  auto core = MakeMemoryCore(600, segments);
  zxdump::TaskHolder holder;
  zxdump::Process& proc = InsertCore(holder, core, 600);

  {
    auto res = proc.read_memory_string(0x60000 + kPageSize - kTextPrefix);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_EQ(*res, kCrossText);
  }

  {
    auto res = proc.read_memory_u16string(0x61000 + kPageSize - kU16PrefixBytes);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_EQ(*res, kCrossU16);
  }

  {
    auto res = proc.read_memory_string(0x62000 + kPageSize - kPartial.size());
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_NOT_SUPPORTED);
    EXPECT_EQ(res.error_value().op_, "string partially elided from dump"sv);
  }
}

}  // namespace
