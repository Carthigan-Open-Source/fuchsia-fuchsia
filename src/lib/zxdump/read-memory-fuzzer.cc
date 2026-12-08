// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/constants.h>
#include <lib/elfldltl/testing/ehdr.h>
#include <lib/elfldltl/testing/fuzzer/machine.h>
#include <lib/elfldltl/testing/note.h>
#include <lib/zxdump/task.h>
#include <zircon/assert.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <span>
#include <vector>

#include <fuzzer/FuzzedDataProvider.h>

#include "core.h"
#include "fuzzer-util.h"

namespace {

using zxdump::testing::AppendBytes;

constexpr zx_koid_t kProcessKoid = 100;
constexpr uint64_t kPageSize = 4096;
constexpr size_t kMaxSegments = 6;
constexpr size_t kMaxQueries = 32;

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  FuzzedDataProvider provider(data, size);

  const elfldltl::ElfMachine machine = elfldltl::testing::ConsumeElfMachine(provider);
  const bool read_memory = provider.ConsumeBool();
  const bool compress = provider.ConsumeBool();
  const uint8_t seg_count = provider.ConsumeIntegralInRange<uint8_t>(1, kMaxSegments);

  std::vector<std::byte> notes;
  const zx_info_handle_basic_t basic = {
      .koid = kProcessKoid,
      .type = ZX_OBJ_TYPE_PROCESS,
  };
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_HANDLE_BASIC,
                                             std::as_bytes(std::span{&basic, 1}));

  struct SegSpec {
    uint64_t vaddr = 0;
    uint64_t memsz = 0;
    uint64_t filesz = 0;
    uint64_t file_gap = 0;
    std::vector<uint8_t> bytes;
  };
  std::vector<SegSpec> specs;
  specs.reserve(seg_count);

  uint64_t next_vaddr = 0x10000;
  for (uint8_t i = 0; i < seg_count && provider.remaining_bytes() > 0; ++i) {
    // Allow either immediately adjacent virtual segments or a gap.
    const uint64_t vgap_pages =
        provider.ConsumeBool() ? 0 : provider.ConsumeIntegralInRange<uint64_t>(1, 4);
    next_vaddr += vgap_pages * kPageSize;

    const uint64_t mem_pages = provider.ConsumeIntegralInRange<uint64_t>(1, 3);
    const uint64_t memsz = mem_pages * kPageSize;
    const uint8_t filesz_kind = provider.ConsumeIntegralInRange<uint8_t>(0, 2);
    uint64_t filesz = 0;
    if (filesz_kind == 1) {
      filesz = provider.ConsumeIntegralInRange<uint64_t>(1, std::min<uint64_t>(memsz, 512));
    } else if (filesz_kind == 2) {
      filesz = std::min<uint64_t>(memsz, 2 * kPageSize);
    }

    // Optionally introduce a page gap in the file between adjacent vaddr
    // segments to exercise non-file-contiguous PT_LOAD stitching.
    const uint64_t file_gap = provider.ConsumeBool() ? 0 : kPageSize;

    const size_t data_take = static_cast<size_t>(
        std::min<uint64_t>({filesz, provider.remaining_bytes(), uint64_t{256}}));
    std::vector<uint8_t> seg_bytes = provider.ConsumeBytes<uint8_t>(data_take);
    seg_bytes.resize(static_cast<size_t>(filesz), 0x41);

    specs.push_back({
        .vaddr = next_vaddr,
        .memsz = memsz,
        .filesz = filesz,
        .file_gap = file_gap,
        .bytes = std::move(seg_bytes),
    });
    next_vaddr += memsz;
  }

  if (specs.empty()) {
    return 0;
  }

  const size_t phnum = 1 + specs.size();
  const size_t notes_offset = sizeof(zxdump::Elf::Ehdr) + (phnum * sizeof(zxdump::Elf::Phdr));
  const size_t first_seg_offset = (notes_offset + notes.size() + kPageSize - 1) & ~(kPageSize - 1);

  const zxdump::Elf::Ehdr ehdr = elfldltl::testing::MakeEhdr<zxdump::Elf>(
      elfldltl::ElfType::kCore, machine, static_cast<uint16_t>(phnum));

  std::vector<zxdump::Elf::Phdr> phdrs;
  phdrs.reserve(phnum);
  phdrs.push_back({
      .type = elfldltl::ElfPhdrType::kNote,
      .flags = zxdump::Elf::Phdr::kRead,
      .offset = notes_offset,
      .filesz = notes.size(),
      .align = zxdump::NoteAlign(),
  });

  std::vector<std::byte> seg_payload;
  uint64_t cur_offset = first_seg_offset;
  for (const auto& spec : specs) {
    if (spec.filesz == 0) {
      phdrs.push_back({
          .type = elfldltl::ElfPhdrType::kLoad,
          .flags = zxdump::Elf::Phdr::kRead,
          .offset = 0,
          .vaddr = spec.vaddr,
          .filesz = 0,
          .memsz = spec.memsz,
          .align = kPageSize,
      });
      continue;
    }

    // Ensure p_offset is page-aligned and optionally insert a file gap.
    const uint64_t aligned = ((cur_offset + spec.file_gap) + kPageSize - 1) & ~(kPageSize - 1);
    const uint64_t pad = aligned - cur_offset;
    seg_payload.resize(seg_payload.size() + static_cast<size_t>(pad));
    cur_offset = aligned;

    phdrs.push_back({
        .type = elfldltl::ElfPhdrType::kLoad,
        .flags = zxdump::Elf::Phdr::kRead,
        .offset = cur_offset,
        .vaddr = spec.vaddr,
        .filesz = spec.filesz,
        .memsz = spec.memsz,
        .align = kPageSize,
    });
    AppendBytes(seg_payload, std::as_bytes(std::span{spec.bytes}));
    cur_offset += spec.filesz;
  }

  std::vector<std::byte> core;
  AppendBytes(core, std::as_bytes(std::span{&ehdr, 1}));
  AppendBytes(core, std::as_bytes(std::span{phdrs}));
  AppendBytes(core, notes);
  core.resize(first_seg_offset);
  AppendBytes(core, seg_payload);

  if (compress) {
    core = zxdump::testing::CompressZstd(core);
  }

  fbl::unique_fd fd = zxdump::testing::MakeFuzzerFile(core);
  if (!fd) {
    return 0;
  }

  zxdump::TaskHolder holder;
  auto insert = holder.Insert(std::move(fd), read_memory);
  if (insert.is_error()) {
    return 0;
  }

  auto found = holder.root_job().find(kProcessKoid);
  if (found.is_error() || found->get().type() != ZX_OBJ_TYPE_PROCESS) {
    return 0;
  }
  auto& process = static_cast<zxdump::Process&>(found->get());

  const uint64_t min_vaddr = specs.front().vaddr;
  const uint64_t max_vaddr = next_vaddr;

  for (uint8_t q = 0; q < kMaxQueries && provider.remaining_bytes() > 0; ++q) {
    const uint8_t op = provider.ConsumeIntegralInRange<uint8_t>(0, 5);
    uint64_t vaddr = 0;
    switch (provider.ConsumeIntegralInRange<uint8_t>(0, 3)) {
      case 0: {
        const auto& s = specs[provider.ConsumeIntegralInRange<size_t>(0, specs.size() - 1)];
        vaddr = s.vaddr + provider.ConsumeIntegralInRange<uint64_t>(0, s.memsz);
        break;
      }
      case 1:
        vaddr = provider.ConsumeIntegralInRange<uint64_t>(min_vaddr, max_vaddr + kPageSize);
        break;
      case 2:
        vaddr =
            std::numeric_limits<uint64_t>::max() - provider.ConsumeIntegralInRange<uint64_t>(0, 64);
        break;
      default:
        vaddr = provider.ConsumeIntegral<uint64_t>();
        break;
    }

    const size_t req_size = provider.ConsumeBool()
                                ? provider.ConsumeIntegralInRange<size_t>(
                                      0, static_cast<size_t>(max_vaddr - min_vaddr + kPageSize))
                                : provider.ConsumeIntegral<size_t>();

    switch (op) {
      case 0: {
        auto res = process.read_memory<std::byte>(vaddr, req_size, zxdump::ReadMemorySize::kExact);
        if (res.is_ok() && !(*res)->empty()) {
          ZX_ASSERT((*res)->size() == req_size);
        }
        break;
      }
      case 1: {
        auto res = process.read_memory<std::byte>(vaddr, req_size, zxdump::ReadMemorySize::kLess);
        if (res.is_ok() && req_size == 0) {
          ZX_ASSERT((*res)->empty());
        }
        break;
      }
      case 2: {
        auto res = process.read_memory<std::byte>(vaddr, req_size, zxdump::ReadMemorySize::kMore);
        if (res.is_ok() && !(*res)->empty()) {
          ZX_ASSERT((*res)->size() >= req_size);
        }
        break;
      }
      case 3: {
        const size_t limit = std::min<size_t>(req_size, 16 * kPageSize);
        auto res = process.read_memory_string(vaddr, limit);
        if (res.is_ok()) {
          ZX_ASSERT(res->size() <= limit);
          ZX_ASSERT(!res->contains('\0'));
        }
        break;
      }
      case 4: {
        const size_t limit = std::min<size_t>(req_size, 8 * kPageSize);
        auto res = process.read_memory_wstring(vaddr, limit);
        if (res.is_ok()) {
          ZX_ASSERT(res->size() <= limit);
        }
        break;
      }
      default: {
        const size_t limit = std::min<size_t>(req_size, 8 * kPageSize);
        auto res = process.read_memory_u16string(vaddr, limit);
        if (res.is_ok()) {
          ZX_ASSERT(res->size() <= limit);
        }
        break;
      }
    }
  }

  return 0;
}
