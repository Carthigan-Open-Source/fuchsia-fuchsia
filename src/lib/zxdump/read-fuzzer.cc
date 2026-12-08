// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/constants.h>
#include <lib/elfldltl/testing/ehdr.h>
#include <lib/elfldltl/testing/fuzzer/ehdr.h>
#include <lib/elfldltl/testing/fuzzer/machine.h>
#include <lib/elfldltl/testing/note.h>
#include <lib/zxdump/task.h>
#include <zircon/assert.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <array>
#include <charconv>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include <fuzzer/FuzzedDataProvider.h>

#include "core.h"
#include "fuzzer-util.h"
#include "job-archive.h"

namespace {

using zxdump::testing::AppendBytes;

constexpr size_t kMaxImageBytes = size_t{64} * 1024;
constexpr size_t kMaxTraversalTasks = 64;

// Scrub raw Zstd frame magic (little-endian 0xFD2FB528) from arbitrary fuzzed
// byte payloads so crafted RLE blocks cannot expand into multi-GiB outputs and
// OOM libFuzzer. Controlled Zstd coverage still runs via CompressZstd().
void NeutralizeRawZstdFrames(std::vector<std::byte>& bytes) {
  constexpr std::array<std::byte, 4> kZstdMagic = {
      std::byte{0x28},
      std::byte{0xb5},
      std::byte{0x2f},
      std::byte{0xfd},
  };
  for (size_t i = 0; i + kZstdMagic.size() <= bytes.size(); ++i) {
    if (std::equal(kZstdMagic.begin(), kZstdMagic.end(),
                   bytes.begin() + static_cast<ptrdiff_t>(i))) {
      bytes[i] ^= std::byte{0x01};
    }
  }
}

void AppendArMember(std::vector<std::byte>& archive, std::string_view name,
                    std::span<const std::byte> body, uint64_t date = 0) {
  zxdump::ar_hdr hdr;
  std::memset(&hdr, ' ', sizeof(hdr));
  name.copy(hdr.ar_name, sizeof(hdr.ar_name));
  std::to_chars(hdr.ar_date, std::end(hdr.ar_date), date);
  hdr.ar_uid[0] = '0';
  hdr.ar_gid[0] = '0';
  hdr.ar_mode[0] = '0';
  std::to_chars(hdr.ar_size, std::end(hdr.ar_size), body.size());
  zxdump::ar_hdr::kMagic.copy(hdr.ar_fmag, sizeof(hdr.ar_fmag));

  AppendBytes(archive, std::as_bytes(std::span{&hdr, 1}));
  AppendBytes(archive, body);
  if (body.size() % 2 != 0) {
    archive.push_back(std::byte{'\n'});
  }
}

std::vector<std::byte> BuildStructuredCore(FuzzedDataProvider& provider,
                                           elfldltl::ElfMachine machine) {
  std::vector<std::byte> notes;
  const uint8_t note_count = provider.ConsumeIntegralInRange<uint8_t>(0, 10);
  for (uint8_t i = 0; i < note_count && provider.remaining_bytes() > 0; ++i) {
    const uint8_t kind = provider.ConsumeIntegralInRange<uint8_t>(0, 6);
    std::string name;
    uint32_t type = provider.ConsumeIntegral<uint32_t>();
    switch (kind) {
      case 0:
        name = std::string(zxdump::kProcessInfoNoteName);
        if (provider.ConsumeBool()) {
          static constexpr std::array<uint32_t, 5> kTopics = {
              ZX_INFO_HANDLE_BASIC, ZX_INFO_PROCESS_THREADS,      ZX_INFO_PROCESS_MAPS,
              ZX_INFO_PROCESS_VMOS, ZX_INFO_PROCESS_HANDLE_STATS,
          };
          type = provider.PickValueInArray(kTopics);
        }
        break;
      case 1:
        name = std::string(zxdump::kProcessPropertyNoteName);
        if (provider.ConsumeBool()) {
          type = ZX_PROP_NAME;
        }
        break;
      case 2:
        name = std::string(zxdump::kThreadInfoNoteName);
        if (provider.ConsumeBool()) {
          type = ZX_INFO_HANDLE_BASIC;
        }
        break;
      case 3:
        name = std::string(zxdump::kThreadStateNoteName);
        if (provider.ConsumeBool()) {
          static constexpr std::array<uint32_t, 4> kStates = {
              ZX_THREAD_STATE_GENERAL_REGS,
              ZX_THREAD_STATE_FP_REGS,
              ZX_THREAD_STATE_VECTOR_REGS,
              ZX_THREAD_STATE_ARM64_SVE,
          };
          type = provider.PickValueInArray(kStates);
        }
        break;
      case 4:
        name = std::string(zxdump::kSystemNoteName);
        type = 0;
        break;
      case 5:
        name = std::string(zxdump::kDateNoteName);
        type = 0;
        break;
      default:
        name = std::string(zxdump::kRemarkNotePrefix) + provider.ConsumeRandomLengthString(16);
        type = 0;
        break;
    }

    const size_t desc_len = provider.ConsumeIntegralInRange<size_t>(
        0, std::min<size_t>(provider.remaining_bytes(), 256));
    std::vector<uint8_t> desc_u8 = provider.ConsumeBytes<uint8_t>(desc_len);
    // Frequently synthesize a valid ZX_INFO_HANDLE_BASIC header so process/thread
    // insertion succeeds and reaches downstream tree/property/state parsing.
    if ((kind == 0 || kind == 2) && type == ZX_INFO_HANDLE_BASIC &&
        desc_u8.size() >= sizeof(zx_info_handle_basic_t) && provider.ConsumeBool()) {
      zx_info_handle_basic_t basic{};
      std::memcpy(&basic, desc_u8.data(), sizeof(basic));
      basic.koid = provider.ConsumeIntegralInRange<zx_koid_t>(1, 32);
      basic.type = kind == 0 ? ZX_OBJ_TYPE_PROCESS : ZX_OBJ_TYPE_THREAD;
      std::memcpy(desc_u8.data(), &basic, sizeof(basic));
    }
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, name, type,
                                               std::as_bytes(std::span{desc_u8}));
  }

  struct LoadSpec {
    std::vector<uint8_t> bytes;
    uint64_t vaddr = 0;
    uint64_t memsz = 0;
    uint64_t align = 1;
    bool use_exact_offset = true;
    uint64_t fuzzed_offset = 0;
  };
  const uint8_t load_count = provider.ConsumeIntegralInRange<uint8_t>(0, 4);
  std::vector<LoadSpec> loads;
  loads.reserve(load_count);
  uint64_t next_vaddr = 0x10000;
  for (uint8_t i = 0; i < load_count && provider.remaining_bytes() > 0; ++i) {
    const size_t seg_len = provider.ConsumeIntegralInRange<size_t>(
        0, std::min<size_t>(provider.remaining_bytes(), 256));
    std::vector<uint8_t> seg_u8 = provider.ConsumeBytes<uint8_t>(seg_len);
    const uint64_t memsz = std::max<uint64_t>(0x1000, seg_len);
    const bool use_exact_offset = provider.ConsumeBool();
    const uint64_t fuzzed_offset = use_exact_offset ? 0 : provider.ConsumeIntegral<uint64_t>();
    const uint64_t align = provider.ConsumeBool() ? uint64_t{1} : uint64_t{4096};
    loads.push_back({
        .bytes = std::move(seg_u8),
        .vaddr = next_vaddr,
        .memsz = memsz,
        .align = align,
        .use_exact_offset = use_exact_offset,
        .fuzzed_offset = fuzzed_offset,
    });
    next_vaddr += (memsz + 0xfff) & ~uint64_t{0xfff};
  }

  const size_t phnum = 1 + loads.size();
  const size_t notes_offset = sizeof(zxdump::Elf::Ehdr) + (phnum * sizeof(zxdump::Elf::Phdr));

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

  std::vector<std::byte> body;
  for (const LoadSpec& load : loads) {
    const uint64_t offset = notes_offset + notes.size() + body.size();
    phdrs.push_back({
        .type = elfldltl::ElfPhdrType::kLoad,
        .flags = zxdump::Elf::Phdr::kRead,
        .offset = load.use_exact_offset ? offset : load.fuzzed_offset,
        .vaddr = load.vaddr,
        .filesz = load.bytes.size(),
        .memsz = load.memsz,
        .align = load.align,
    });
    AppendBytes(body, std::as_bytes(std::span{load.bytes}));
  }

  std::vector<std::byte> core;
  AppendBytes(core, std::as_bytes(std::span{&ehdr, 1}));
  AppendBytes(core, std::as_bytes(std::span{phdrs}));
  AppendBytes(core, notes);
  AppendBytes(core, body);
  return core;
}

struct PendingArchiveMember {
  std::string long_name;
  std::vector<std::byte> body;
  bool use_long_name = true;
};

PendingArchiveMember BuildArchiveMember(FuzzedDataProvider& provider, elfldltl::ElfMachine machine,
                                        uint8_t index, uint8_t kind) {
  PendingArchiveMember member;
  switch (kind) {
    case 0: {
      // Job basic info note.
      member.long_name =
          std::string(zxdump::kJobInfoName) + "." + std::to_string(ZX_INFO_HANDLE_BASIC);
      zx_info_handle_basic_t basic = {
          .koid = provider.ConsumeIntegralInRange<zx_koid_t>(1, 16),
          .type = ZX_OBJ_TYPE_JOB,
      };
      AppendBytes(member.body, std::as_bytes(std::span{&basic, 1}));
      break;
    }
    case 1: {
      // Job children or processes KOID list.
      const bool is_children = provider.ConsumeBool();
      const uint32_t topic = is_children ? ZX_INFO_JOB_CHILDREN : ZX_INFO_JOB_PROCESSES;
      member.long_name = std::string(zxdump::kJobInfoName) + "." + std::to_string(topic);
      const uint8_t n = provider.ConsumeIntegralInRange<uint8_t>(0, 4);
      for (uint8_t j = 0; j < n; ++j) {
        zx_koid_t koid = provider.ConsumeIntegralInRange<zx_koid_t>(1, 32);
        AppendBytes(member.body, std::as_bytes(std::span{&koid, 1}));
      }
      break;
    }
    case 2: {
      // Embedded structured ELF core (optionally zstd-compressed).
      member.long_name = "core." + std::to_string(index);
      member.use_long_name = false;
      member.body = BuildStructuredCore(provider, machine);
      if (provider.ConsumeBool()) {
        member.body = zxdump::testing::CompressZstd(member.body);
      }
      break;
    }
    case 3: {
      // System JSON or remark member.
      member.long_name = provider.ConsumeBool() ? std::string(zxdump::kSystemNoteName)
                                                : std::string(zxdump::kRemarkNotePrefix) +
                                                      provider.ConsumeRandomLengthString(12);
      const size_t len = provider.ConsumeIntegralInRange<size_t>(
          0, std::min<size_t>(provider.remaining_bytes(), 128));
      std::vector<uint8_t> raw = provider.ConsumeBytes<uint8_t>(len);
      AppendBytes(member.body, std::as_bytes(std::span{raw}));
      break;
    }
    default: {
      // Arbitrary member name and body.
      member.long_name = provider.ConsumeRandomLengthString(24);
      const size_t len = provider.ConsumeIntegralInRange<size_t>(
          0, std::min<size_t>(provider.remaining_bytes(), 128));
      std::vector<uint8_t> raw = provider.ConsumeBytes<uint8_t>(len);
      AppendBytes(member.body, std::as_bytes(std::span{raw}));
      NeutralizeRawZstdFrames(member.body);
      break;
    }
  }
  return member;
}

std::vector<std::byte> SerializeArchive(const std::vector<PendingArchiveMember>& members) {
  std::vector<std::byte> archive;
  AppendBytes(archive, std::as_bytes(std::span{zxdump::kArchiveMagic}));

  std::string name_table;
  std::vector<size_t> name_offsets;
  name_offsets.reserve(members.size());
  for (const auto& m : members) {
    if (m.use_long_name) {
      name_offsets.push_back(name_table.size());
      name_table += m.long_name;
      name_table += zxdump::ar_hdr::kNameTableTerminator;
    } else {
      name_offsets.push_back(0);
    }
  }

  if (!name_table.empty()) {
    AppendArMember(archive, zxdump::ar_hdr::kNameTableName, std::as_bytes(std::span{name_table}));
  }

  for (size_t i = 0; i < members.size(); ++i) {
    std::string header_name =
        members[i].use_long_name ? "/" + std::to_string(name_offsets[i]) : members[i].long_name;
    AppendArMember(archive, header_name, members[i].body);
  }

  return archive;
}

std::vector<std::byte> BuildLeafArchive(FuzzedDataProvider& provider,
                                        elfldltl::ElfMachine machine) {
  std::vector<PendingArchiveMember> members;
  const uint8_t count = provider.ConsumeIntegralInRange<uint8_t>(0, 4);
  for (uint8_t i = 0; i < count && provider.remaining_bytes() > 0; ++i) {
    const uint8_t kind = provider.ConsumeIntegralInRange<uint8_t>(0, 4);
    members.push_back(BuildArchiveMember(provider, machine, i, kind));
  }
  return SerializeArchive(members);
}

std::vector<std::byte> BuildStructuredArchive(FuzzedDataProvider& provider,
                                              elfldltl::ElfMachine machine) {
  std::vector<PendingArchiveMember> members;
  const uint8_t count = provider.ConsumeIntegralInRange<uint8_t>(0, 6);
  for (uint8_t i = 0; i < count && provider.remaining_bytes() > 0; ++i) {
    const uint8_t kind = provider.ConsumeIntegralInRange<uint8_t>(0, 5);
    if (kind == 5) {
      PendingArchiveMember nested = {
          .long_name = "job." + std::to_string(i) + ".a",
          .body = BuildLeafArchive(provider, machine),
          .use_long_name = false,
      };
      members.push_back(std::move(nested));
    } else {
      members.push_back(BuildArchiveMember(provider, machine, i, kind));
    }
  }
  return SerializeArchive(members);
}

void ExerciseTaskTree(zxdump::Job& root, size_t budget) {
  std::vector<zxdump::Job*> stack = {&root};
  while (!stack.empty() && budget > 0) {
    zxdump::Job& job = *stack.back();
    stack.pop_back();
    --budget;

    [[maybe_unused]] auto basic = job.get_info<ZX_INFO_HANDLE_BASIC>();
    [[maybe_unused]] auto name = job.get_property<ZX_PROP_NAME>();
    [[maybe_unused]] auto child_koids = job.get_info<ZX_INFO_JOB_CHILDREN>();
    [[maybe_unused]] auto proc_koids = job.get_info<ZX_INFO_JOB_PROCESSES>();
    [[maybe_unused]] const auto& remarks = job.remarks();

    if (auto procs = job.processes(); procs.is_ok()) {
      for (auto& [koid, process] : procs->get()) {
        if (budget == 0) {
          return;
        }
        --budget;
        [[maybe_unused]] auto found = job.find(koid);
        [[maybe_unused]] auto pbasic = process.get_info<ZX_INFO_HANDLE_BASIC>();
        [[maybe_unused]] auto pname = process.get_property<ZX_PROP_NAME>();
        [[maybe_unused]] auto pmaps = process.get_info<ZX_INFO_PROCESS_MAPS>();
        [[maybe_unused]] auto pvmos = process.get_info<ZX_INFO_PROCESS_VMOS>();
        [[maybe_unused]] const auto& premarks = process.remarks();
        if (auto threads = process.threads(); threads.is_ok()) {
          for (auto& [tkoid, thread] : threads->get()) {
            if (budget == 0) {
              return;
            }
            --budget;
            [[maybe_unused]] auto tbasic = thread.get_info<ZX_INFO_HANDLE_BASIC>();
            [[maybe_unused]] auto x64 = thread.read_state<zx_x86_64_thread_state_general_regs_t>();
            [[maybe_unused]] auto a64 = thread.read_state<zx_arm64_thread_state_general_regs_t>();
            [[maybe_unused]] auto sve = thread.read_state<zx_arm64_thread_state_sve_regs_t>();
          }
        }
      }
    }

    if (auto children = job.children(); children.is_ok()) {
      for (auto& [koid, child] : children->get()) {
        [[maybe_unused]] auto found = job.find(koid);
        stack.push_back(&child);
      }
    }
  }
}

void InsertBytes(zxdump::TaskHolder& holder, std::span<const std::byte> bytes, bool read_memory,
                 bool use_pipe) {
  fbl::unique_fd fd = (use_pipe && bytes.size() <= zxdump::testing::kMaxFuzzerPipeBytes)
                          ? zxdump::testing::MakeFuzzerPipe(bytes)
                          : zxdump::testing::MakeFuzzerFile(bytes);
  if (!fd) {
    return;
  }
  [[maybe_unused]] auto res = holder.Insert(std::move(fd), read_memory);
}

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  FuzzedDataProvider provider(data, size);

  // Consume control parameters up front before the provider can run dry.
  const uint8_t mode = provider.ConsumeIntegralInRange<uint8_t>(0, 3);
  const elfldltl::ElfMachine machine = elfldltl::testing::ConsumeElfMachine(provider);
  const bool read_memory = provider.ConsumeBool();
  const bool wrap_zstd = provider.ConsumeBool();
  const bool use_pipe = provider.ConsumeBool();

  zxdump::TaskHolder holder;

  auto feed = [&](std::vector<std::byte> bytes, bool mem_flag) {
    if (bytes.size() > kMaxImageBytes) {
      bytes.resize(kMaxImageBytes);
    }
    if (wrap_zstd && !bytes.empty()) {
      bytes = zxdump::testing::CompressZstd(bytes);
    }
    InsertBytes(holder, bytes, mem_flag, use_pipe);
  };

  switch (mode) {
    case 0: {
      // Raw bytes or ET_CORE-normalized ELF bytes.
      const bool normalize = provider.ConsumeBool();
      std::vector<uint8_t> rest = provider.ConsumeRemainingBytes<uint8_t>();
      std::span<const std::byte> span = std::as_bytes(std::span{rest});
      std::vector<std::byte> image = normalize ? elfldltl::testing::EnsureEhdr<zxdump::Elf>(
                                                     span, elfldltl::ElfType::kCore, machine)
                                               : std::vector<std::byte>(span.begin(), span.end());
      if (!normalize || image.size() < sizeof(zxdump::Elf::Ehdr)) {
        NeutralizeRawZstdFrames(image);
      }
      feed(std::move(image), read_memory);
      break;
    }
    case 1:
      // Structured ELF core dump built via elfldltl::testing::AppendNote.
      feed(BuildStructuredCore(provider, machine), read_memory);
      break;
    case 2:
      // Raw or structured job archive (including nested archives and zstd members).
      if (provider.ConsumeBool()) {
        feed(BuildStructuredArchive(provider, machine), read_memory);
      } else {
        std::vector<std::byte> raw_archive;
        AppendBytes(raw_archive, std::as_bytes(std::span{zxdump::kArchiveMagic}));
        std::vector<uint8_t> rest = provider.ConsumeRemainingBytes<uint8_t>();
        AppendBytes(raw_archive, std::as_bytes(std::span{rest}));
        NeutralizeRawZstdFrames(raw_archive);
        feed(std::move(raw_archive), read_memory);
      }
      break;
    default: {
      // Multiple Insert() calls into one TaskHolder (reconciliation + super-root).
      const bool mem2 = provider.ConsumeBool();
      feed(BuildStructuredArchive(provider, machine), read_memory);
      feed(BuildStructuredCore(provider, machine), mem2);
      break;
    }
  }

  ExerciseTaskTree(holder.root_job(), kMaxTraversalTasks);
  [[maybe_unused]] auto ver = holder.system_get_version_string();
  [[maybe_unused]] auto pg = holder.system_get_page_size();
  [[maybe_unused]] auto phys = holder.system_get_physmem();
  [[maybe_unused]] auto cpus = holder.system_get_num_cpus();
  [[maybe_unused]] auto dcache = holder.system_get_dcache_line_size();

  return 0;
}
