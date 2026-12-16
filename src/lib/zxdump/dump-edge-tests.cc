// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/testing/ehdr.h>
#include <lib/elfldltl/testing/note.h>
#include <lib/zxdump/dump.h>
#include <lib/zxdump/fd-writer.h>
#include <lib/zxdump/task.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include <gtest/gtest.h>

#include "core.h"
#include "job-archive.h"
#include "test-file.h"

#ifdef __Fuchsia__
#include <zircon/syscalls.h>

#include "dump-tests.h"
#endif

namespace {

void WriteSyntheticCore(FILE* out, elfldltl::ElfMachine machine, zx_koid_t process_koid,
                        uint64_t present_vaddr, zxdump::ByteView present_data,
                        uint64_t elided_vaddr, size_t elided_size) {
  constexpr zx_koid_t kVmo1 = 6001;
  constexpr zx_koid_t kVmo2 = 6002;

  std::vector<std::byte> notes;
  const zx_info_handle_basic_t basic = {
      .koid = process_koid,
      .type = ZX_OBJ_TYPE_PROCESS,
  };
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_HANDLE_BASIC,
                                             std::as_bytes(std::span{&basic, 1}));

  std::array<zx_info_maps_t, 2> maps{};
  maps[0].base = present_vaddr;
  maps[0].size = present_data.size();
  maps[0].depth = 1;
  maps[0].type = ZX_INFO_MAPS_TYPE_MAPPING;
  maps[0].u.mapping.mmu_flags = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE;
  maps[0].u.mapping.vmo_koid = kVmo1;
  maps[0].u.mapping.committed_bytes = present_data.size();

  maps[1].base = elided_vaddr;
  maps[1].size = elided_size;
  maps[1].depth = 1;
  maps[1].type = ZX_INFO_MAPS_TYPE_MAPPING;
  maps[1].u.mapping.mmu_flags = ZX_VM_PERM_READ;
  maps[1].u.mapping.vmo_koid = kVmo2;
  maps[1].u.mapping.committed_bytes = elided_size;

  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_PROCESS_MAPS, std::as_bytes(std::span{maps}));

  std::array<zx_info_vmo_t, 2> vmos{};
  vmos[0].koid = kVmo1;
  vmos[0].size_bytes = present_data.size();
  vmos[0].flags = ZX_INFO_VMO_TYPE_PAGED;
  vmos[1].koid = kVmo2;
  vmos[1].size_bytes = elided_size;
  vmos[1].flags = ZX_INFO_VMO_TYPE_PAGED;
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_PROCESS_VMOS, std::as_bytes(std::span{vmos}));

  constexpr size_t kPhdrCount = 3;
  const size_t notes_offset = sizeof(zxdump::Elf::Ehdr) + (kPhdrCount * sizeof(zxdump::Elf::Phdr));
  const size_t data_offset = (notes_offset + notes.size() + 4095) & ~size_t{4095};

  const zxdump::Elf::Ehdr ehdr =
      elfldltl::testing::MakeEhdr<zxdump::Elf>(elfldltl::ElfType::kCore, machine, kPhdrCount);

  std::array<zxdump::Elf::Phdr, kPhdrCount> phdrs = {
      {
          {
              .type = elfldltl::ElfPhdrType::kNote,
              .flags = zxdump::Elf::Phdr::kRead,
              .offset = notes_offset,
              .filesz = notes.size(),
              .align = zxdump::NoteAlign(),
          },
          {
              .type = elfldltl::ElfPhdrType::kLoad,
              .flags = zxdump::Elf::Phdr::kRead | zxdump::Elf::Phdr::kWrite,
              .offset = data_offset,
              .vaddr = present_vaddr,
              .filesz = present_data.size(),
              .memsz = present_data.size(),
              .align = 4096,
          },
          {
              .type = elfldltl::ElfPhdrType::kLoad,
              .flags = zxdump::Elf::Phdr::kRead,
              .offset = 0,
              .vaddr = elided_vaddr,
              .filesz = 0,
              .memsz = elided_size,
              .align = 4096,
          },
      },
  };

  ASSERT_EQ(fwrite(&ehdr, sizeof(ehdr), 1, out), 1u);
  ASSERT_EQ(fwrite(phdrs.data(), sizeof(zxdump::Elf::Phdr), phdrs.size(), out), phdrs.size());
  ASSERT_EQ(fwrite(notes.data(), 1, notes.size(), out), notes.size());
  const size_t pad = data_offset - (notes_offset + notes.size());
  if (pad > 0) {
    std::vector<std::byte> zeros(pad);
    ASSERT_EQ(fwrite(zeros.data(), 1, zeros.size(), out), zeros.size());
  }
  ASSERT_EQ(fwrite(present_data.data(), 1, present_data.size(), out), present_data.size());
  ASSERT_EQ(fflush(out), 0);
}

TEST(ZxdumpTests, ProcessDumpPreservesMachineAndHandlesElidedMemory) {
  constexpr zx_koid_t kProcessKoid = 5000;
  constexpr uint64_t kPresentVaddr = 0x10000;
  constexpr uint64_t kElidedVaddr = 0x20000;
  constexpr size_t kPageSize = 4096;

  // Use a non-native machine so preserving dump_machine() is distinguished
  // from hardcoding ElfMachine::kNative on both x86_64 and arm64.
  constexpr elfldltl::ElfMachine kNonNativeMachine =
      elfldltl::ElfMachine::kNative == elfldltl::ElfMachine::kRiscv ? elfldltl::ElfMachine::kAarch64
                                                                    : elfldltl::ElfMachine::kRiscv;

  std::vector<std::byte> seg_data(kPageSize);
  for (size_t i = 0; i < seg_data.size(); ++i) {
    seg_data[i] = static_cast<std::byte>(((i * 29u) + 3u) & 0xffu);
  }

  zxdump::testing::TestFile src_file;
  ASSERT_NO_FATAL_FAILURE(WriteSyntheticCore(src_file.stdio(), kNonNativeMachine, kProcessKoid,
                                             kPresentVaddr, seg_data, kElidedVaddr, kPageSize));

  zxdump::TaskHolder src_holder;
  auto insert_src = src_holder.Insert(src_file.RewoundFd(), /*read_memory=*/true);
  ASSERT_TRUE(insert_src.is_ok()) << insert_src.error_value();

  auto src_found = src_holder.root_job().find(kProcessKoid);
  ASSERT_TRUE(src_found.is_ok()) << src_found.error_value();
  ASSERT_EQ(src_found->get().type(), ZX_OBJ_TYPE_PROCESS);
  auto& src_process = static_cast<zxdump::Process&>(src_found->get());
  ASSERT_EQ(src_process.dump_machine(), kNonNativeMachine);

  // Re-dump the postmortem process keeping only the present segment, verifying
  // e_machine preservation and exact memory content.
  zxdump::testing::TestFile dst_file;
  {
    fbl::unique_fd dst_fd = dst_file.RewoundFd();
    ASSERT_TRUE(dst_fd);
    zxdump::FdWriter writer(std::move(dst_fd));

    zxdump::ProcessDump dump{src_process};
    auto collect = dump.CollectProcess(
        [](zxdump::SegmentDisposition segment, const zx_info_maps_t& mapping,
           const zx_info_vmo_t&) -> fit::result<zxdump::Error, zxdump::SegmentDisposition> {
          if (mapping.base == kElidedVaddr) {
            segment.filesz = 0;
          }
          return fit::ok(segment);
        });
    ASSERT_TRUE(collect.is_ok()) << collect.error_value();

    auto headers = dump.DumpHeaders(writer.AccumulateFragmentsCallback());
    ASSERT_TRUE(headers.is_ok()) << headers.error_value();
    auto written = writer.WriteFragments();
    ASSERT_TRUE(written.is_ok()) << written.error_value();

    auto mem = dump.DumpMemory(writer.WriteCallback());
    ASSERT_TRUE(mem.is_ok()) << mem.error_value();
  }

  // Read the re-dumped core back and check preserved e_machine and memory.
  zxdump::TaskHolder dst_holder;
  auto insert_dst = dst_holder.Insert(dst_file.RewoundFd(), /*read_memory=*/true);
  ASSERT_TRUE(insert_dst.is_ok()) << insert_dst.error_value();

  auto dst_found = dst_holder.root_job().find(kProcessKoid);
  ASSERT_TRUE(dst_found.is_ok()) << dst_found.error_value();
  ASSERT_EQ(dst_found->get().type(), ZX_OBJ_TYPE_PROCESS);
  auto& dst_process = static_cast<zxdump::Process&>(dst_found->get());

  EXPECT_EQ(dst_process.dump_machine(), kNonNativeMachine);

  auto read_back = dst_process.read_memory<std::byte>(kPresentVaddr, kPageSize);
  ASSERT_TRUE(read_back.is_ok()) << read_back.error_value();
  ASSERT_EQ((*read_back)->size(), kPageSize);
  EXPECT_EQ(std::memcmp((*read_back)->data(), seg_data.data(), kPageSize), 0);

  // Attempting to DumpMemory() a segment whose bytes were elided from the
  // source dump must return an error cleanly instead of asserting or looping.
  {
    zxdump::ProcessDump dump{src_process};
    auto collect = dump.CollectProcess(
        [](zxdump::SegmentDisposition segment, const zx_info_maps_t&,
           const zx_info_vmo_t&) -> fit::result<zxdump::Error, zxdump::SegmentDisposition> {
          return fit::ok(segment);
        });
    ASSERT_TRUE(collect.is_ok()) << collect.error_value();
    auto headers =
        dump.DumpHeaders([](size_t, zxdump::ByteView) -> fit::result<int> { return fit::ok(); });
    ASSERT_TRUE(headers.is_ok()) << headers.error_value();
    auto mem =
        dump.DumpMemory([](size_t, zxdump::ByteView) -> fit::result<int> { return fit::ok(); });
    ASSERT_TRUE(mem.is_error());
    EXPECT_EQ(mem.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }
}

TEST(ZxdumpTests, ProcessDumpHeadersLimitAndRemarkError) {
  constexpr zx_koid_t kProcessKoid = 5001;
  constexpr uint64_t kPresentVaddr = 0x10000;
  constexpr uint64_t kElidedVaddr = 0x20000;
  constexpr size_t kPageSize = 4096;
  std::vector<std::byte> seg_data(kPageSize, std::byte{0x42});

  zxdump::testing::TestFile src_file;
  ASSERT_NO_FATAL_FAILURE(WriteSyntheticCore(src_file.stdio(), elfldltl::ElfMachine::kNative,
                                             kProcessKoid, kPresentVaddr, seg_data, kElidedVaddr,
                                             kPageSize));

  zxdump::TaskHolder holder;
  auto insert = holder.Insert(src_file.RewoundFd(), /*read_memory=*/true);
  ASSERT_TRUE(insert.is_ok()) << insert.error_value();

  auto found = holder.root_job().find(kProcessKoid);
  ASSERT_TRUE(found.is_ok()) << found.error_value();
  auto& process = static_cast<zxdump::Process&>(found->get());

  zxdump::ProcessDump dump{process};
  ASSERT_TRUE(dump.Remarks("first.txt", "first remark payload").is_ok());
  ASSERT_TRUE(dump.Remarks("second.txt", "second remark payload").is_ok());
  auto collect = dump.CollectProcess(
      [](zxdump::SegmentDisposition segment, const zx_info_maps_t&,
         const zx_info_vmo_t&) -> fit::result<zxdump::Error, zxdump::SegmentDisposition> {
        segment.filesz = 0;
        return fit::ok(segment);
      });
  ASSERT_TRUE(collect.is_ok()) << collect.error_value();

  // Measure the full header + notes + remarks size first.
  size_t full_size = 0;
  std::vector<std::pair<size_t, size_t>> full_chunks;
  {
    auto res = dump.DumpHeaders([&](size_t offset, zxdump::ByteView data) -> fit::result<int> {
      EXPECT_EQ(offset, full_size);
      full_chunks.emplace_back(offset, data.size());
      full_size += data.size();
      return fit::ok();
    });
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_EQ(*res, full_size);
  }
  ASSERT_GT(full_size, sizeof(zxdump::Elf::Ehdr) + 32);

  // Truncating inside the ELF headers must stop immediately at <= limit with
  // contiguous offsets (never skipping a large chunk and emitting later ones).
  for (size_t limit :
       {size_t{0}, sizeof(zxdump::Elf::Ehdr), sizeof(zxdump::Elf::Ehdr) + 8, full_size - 8}) {
    size_t expected_offset = 0;
    auto res = dump.DumpHeaders(
        [&](size_t offset, zxdump::ByteView data) -> fit::result<int> {
          EXPECT_EQ(offset, expected_offset);
          EXPECT_LE(offset + data.size(), limit);
          expected_offset += data.size();
          return fit::ok();
        },
        limit);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_EQ(*res, expected_offset);
    EXPECT_LE(*res, limit);
  }

  // Failing the callback during remarks must propagate the error cleanly.
  {
    ASSERT_GT(full_chunks.size(), 1u);
    size_t fail_at = full_chunks.size() - 1;
    size_t call_index = 0;
    auto res = dump.DumpHeaders([&](size_t, zxdump::ByteView) -> fit::result<int> {
      if (call_index++ == fail_at) {
        return fit::error(99);
      }
      return fit::ok();
    });
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().dump_error_, std::optional<int>{99});
  }
}

TEST(ZxdumpTests, JobDumpRemarksAndSizeAccounting) {
  constexpr zx_koid_t kJobKoid = 7000;
  constexpr std::string_view kAlphaName = "alpha.txt";
  constexpr std::string_view kAlphaData = "hello job remark";
  constexpr std::string_view kBetaName = "beta.bin";
  constexpr std::string_view kBetaData = "odd";  // Odd size exercises 2-byte archive padding.

  // Create a minimal synthetic standalone job archive with ZX_INFO_HANDLE_BASIC.
  zxdump::testing::TestFile src_archive;
  {
    fbl::unique_fd fd{dup(fileno(src_archive.stdio()))};
    ASSERT_TRUE(fd);
    zxdump::FdWriter writer(std::move(fd));

    auto hdr = zxdump::JobDump::DumpArchiveHeader(writer.WriteCallback());
    ASSERT_TRUE(hdr.is_ok()) << hdr.error_value();

    const zx_info_handle_basic_t basic = {
        .koid = kJobKoid,
        .type = ZX_OBJ_TYPE_JOB,
    };
    const std::string member_name =
        std::string(zxdump::kJobInfoName) + "." + std::to_string(ZX_INFO_HANDLE_BASIC);
    writer.ResetOffset();
    auto mem_hdr = zxdump::JobDump::DumpMemberHeader(writer.WriteCallback(), 0, member_name,
                                                     sizeof(basic), 12345);
    ASSERT_TRUE(mem_hdr.is_ok()) << mem_hdr.error_value();
    auto written = writer.WriteCallback()(*mem_hdr, std::as_bytes(std::span{&basic, 1}));
    ASSERT_TRUE(written.is_ok()) << written.error_value();
  }

  zxdump::TaskHolder src_holder;
  auto insert_src = src_holder.Insert(src_archive.RewoundFd(), /*read_memory=*/false);
  ASSERT_TRUE(insert_src.is_ok()) << insert_src.error_value();
  ASSERT_EQ(src_holder.root_job().koid(), kJobKoid);

  // Dump the job with multiple remarks and verify CollectJob() size matches
  // the actual bytes emitted by DumpHeaders().
  zxdump::JobDump dump{src_holder.root_job()};
  ASSERT_TRUE(dump.Remarks(kAlphaName, kAlphaData).is_ok());
  ASSERT_TRUE(dump.Remarks(kBetaName, kBetaData).is_ok());

  auto collected = dump.CollectJob();
  ASSERT_TRUE(collected.is_ok()) << collected.error_value();

  zxdump::testing::TestFile dst_archive;
  {
    fbl::unique_fd fd{dup(fileno(dst_archive.stdio()))};
    ASSERT_TRUE(fd);
    zxdump::FdWriter writer(std::move(fd));

    auto dumped = dump.DumpHeaders(writer.AccumulateFragmentsCallback(), 12345);
    ASSERT_TRUE(dumped.is_ok()) << dumped.error_value();
    EXPECT_EQ(*dumped, *collected);

    auto written = writer.WriteFragments();
    ASSERT_TRUE(written.is_ok()) << written.error_value();
    EXPECT_EQ(*written, *collected);
  }

  // Round-trip the dumped archive through TaskHolder and verify both remarks.
  zxdump::TaskHolder dst_holder;
  auto insert_dst = dst_holder.Insert(dst_archive.RewoundFd(), /*read_memory=*/false);
  ASSERT_TRUE(insert_dst.is_ok()) << insert_dst.error_value();
  EXPECT_EQ(dst_holder.root_job().koid(), kJobKoid);

  const auto& remarks = dst_holder.root_job().remarks();
  ASSERT_EQ(remarks.size(), 2u);
  auto as_string = [](zxdump::ByteView v) {
    return std::string_view(reinterpret_cast<const char*>(v.data()), v.size());
  };
  EXPECT_EQ(remarks[0].first, kAlphaName);
  EXPECT_EQ(as_string(remarks[0].second), kAlphaData);
  EXPECT_EQ(remarks[1].first, kBetaName);
  EXPECT_EQ(as_string(remarks[1].second), kBetaData);

  // Also verify callback error during remark name-table emission stops early.
  {
    zxdump::JobDump fail_dump{src_holder.root_job()};
    ASSERT_TRUE(fail_dump.Remarks(kAlphaName, kAlphaData).is_ok());
    ASSERT_TRUE(fail_dump.Remarks(kBetaName, kBetaData).is_ok());
    ASSERT_TRUE(fail_dump.CollectJob().is_ok());

    size_t call_count = 0;
    auto res = fail_dump.DumpHeaders(
        [&](size_t, zxdump::ByteView) -> fit::result<int> {
          // Call 0 = archive magic, call 1 = "//" header, call 2 = first remark name.
          if (call_count++ == 2) {
            return fit::error(77);
          }
          return fit::ok();
        },
        12345);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().dump_error_, std::optional<int>{77});
    EXPECT_EQ(call_count, 3u);
  }
}

#ifdef __Fuchsia__
TEST(ZxdumpTests, ProcessDumpLiveMemorySubPageLimit) {
  zxdump::testing::TestProcessForMemory process;
  ASSERT_NO_FATAL_FAILURE(process.StartChild());

  zxdump::TaskHolder holder;
  auto insert = holder.Insert(process.handle());
  ASSERT_TRUE(insert.is_ok()) << insert.error_value();

  auto found = holder.root_job().find(process.koid());
  ASSERT_TRUE(found.is_ok()) << found.error_value();
  auto& live_process = static_cast<zxdump::Process&>(found->get());

  const size_t page_size = zx_system_get_page_size();
  const uint64_t target_base = process.pages_ptr();

  // Dump only the multi-page mapping at pages_ptr(), and cut DumpMemory's
  // limit mid-way through its second page so ReadLiveMemory's 1-page kLess
  // loop hits a final iteration with left < page_size.
  zxdump::ProcessDump dump{live_process};
  auto collect = dump.CollectProcess(
      [target_base](
          zxdump::SegmentDisposition segment, const zx_info_maps_t& mapping,
          const zx_info_vmo_t&) -> fit::result<zxdump::Error, zxdump::SegmentDisposition> {
        if (mapping.base != target_base) {
          segment.filesz = 0;
        }
        return fit::ok(segment);
      });
  ASSERT_TRUE(collect.is_ok()) << collect.error_value();

  size_t headers_end = 0;
  auto headers = dump.DumpHeaders([&](size_t offset, zxdump::ByteView data) -> fit::result<int> {
    headers_end = offset + data.size();
    return fit::ok();
  });
  ASSERT_TRUE(headers.is_ok()) << headers.error_value();

  const size_t seg_offset = (headers_end + page_size - 1) & -page_size;
  const size_t wanted = page_size + 512;
  const size_t limit = seg_offset + wanted;

  size_t dumped_bytes = 0;
  auto mem = dump.DumpMemory(
      [&](size_t offset, zxdump::ByteView data) -> fit::result<int> {
        EXPECT_EQ(offset, seg_offset + dumped_bytes);
        dumped_bytes += data.size();
        EXPECT_LE(offset + data.size(), limit);
        return fit::ok();
      },
      limit);
  ASSERT_TRUE(mem.is_ok()) << mem.error_value();
  EXPECT_EQ(dumped_bytes, wanted);
  EXPECT_EQ(*mem, limit);
}
#endif

}  // namespace
