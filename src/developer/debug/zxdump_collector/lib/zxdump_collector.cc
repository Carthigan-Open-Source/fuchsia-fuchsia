// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdump_collector/lib/zxdump_collector.h"

#include <lib/fit/result.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/thread.h>
#include <lib/zxdump/dump.h>
#include <lib/zxdump/elf-search.h>
#include <lib/zxdump/task.h>
#include <zircon/assert.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <charconv>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <ctime>
#include <memory>
#include <optional>
#include <set>
#include <span>
#include <string>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <utility>
#include <variant>
#include <vector>

#include <fbl/algorithm.h>
#include <zstd/zstd.h>

#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/zxdump_collector/lib/zxdump_suspender.h"

namespace zxdump_collector {

AspaceLayout ClassifyAspaces(std::span<const zx_info_maps_t> maps) {
  auto info = debug_agent::zircon::FindSharedAspace(maps);
  if (!info.shared_map) {
    return {};
  }
  return {
      .kind = info.is_owner ? AspaceKind::kSharedOwner : AspaceKind::kSharedChild,
      .shared_base = info.shared_map->base,
      .shared_size = info.shared_map->size,
  };
}

bool IsSharedChildMapping(const zx_info_maps_t& mapping, const AspaceLayout& layout) {
  return layout.kind == AspaceKind::kSharedChild && mapping.base >= layout.shared_base &&
         mapping.base - layout.shared_base < layout.shared_size;
}

std::unordered_map<zx_koid_t, uint64_t> ExtractRestrictedStateAddrs(
    std::span<const zx_info_maps_t> maps) {
  constexpr std::string_view kPrefix = "restricted_state_vmo:";
  std::unordered_map<zx_koid_t, uint64_t> addrs;
  for (const zx_info_maps_t& map : maps) {
    if (map.type != ZX_INFO_MAPS_TYPE_MAPPING) {
      continue;
    }
    const std::string_view name(map.name, strnlen(map.name, sizeof(map.name)));
    if (!name.starts_with(kPrefix)) {
      continue;
    }
    const std::string_view tid_str = name.substr(kPrefix.size());
    zx_koid_t tid = 0;
    const char* begin = map.name + kPrefix.size();
    const char* end = begin + tid_str.size();
    auto [ptr, ec] = std::from_chars(begin, end, tid);
    if (ec == std::errc{} && ptr == end) {
      addrs[tid] = map.base;
    } else {
      FX_LOGS(WARNING) << "Failed to parse tid from restricted state VMO name: " << name;
    }
  }
  return addrs;
}

uint64_t GetStackPointer(const zx_thread_state_general_regs_t& regs) {
#ifdef __aarch64__
  return regs.sp;
#elifdef __x86_64__
  return regs.rsp;
#elifdef __riscv
  return regs.sp;
#else
#error "unsupported architecture"
#endif
}

uint64_t GetStackPointer(const zx_restricted_state_t& state) {
#ifdef __aarch64__
  return state.sp;
#elifdef __x86_64__
  return state.rsp;
#elifdef __riscv
  return state.sp;
#else
#error "unsupported architecture"
#endif
}

bool IsRelroMapping(const zx_info_maps_t& mapping) {
  if (mapping.type != ZX_INFO_MAPS_TYPE_MAPPING) {
    return false;
  }
  if ((mapping.u.mapping.mmu_flags & ZX_VM_PERM_READ) == 0 ||
      (mapping.u.mapping.mmu_flags & ZX_VM_PERM_EXECUTE) != 0) {
    return false;
  }
  const std::string_view name(mapping.name, strnlen(mapping.name, sizeof(mapping.name)));
  return name.starts_with("relro:");
}

namespace {

// Maximum unpopulated byte count (filesz - populated_bytes) allowed for a non-pager-backed sparse
// writable mapping of a non-owner process to be dumped whole.
constexpr uint64_t kMaxUnpopulatedBytes = uint64_t{16} * 1024 * 1024;

bool HoldsAnyPointer(const std::set<uint64_t>& pointers, const zx_info_maps_t& mapping) {
  auto it = pointers.lower_bound(mapping.base);
  return it != pointers.end() && *it - mapping.base < mapping.size;
}

}  // namespace

bool ShouldDumpWritableMapping(const zx_info_maps_t& mapping, const zx_info_vmo_t& vmo,
                               const AspaceLayout& layout, const ThreadPointers& pointers,
                               std::optional<uint64_t> segment_filesz) {
  // Sanitizer shadow VMOs span terabytes of virtual space once touched.
  const std::string_view vmo_name(vmo.name, strnlen(vmo.name, sizeof(vmo.name)));
  if (vmo_name == "asan-shadow" || vmo_name == "hwasan-shadow") {
    return false;
  }
  if (IsSharedChildMapping(mapping, layout)) {
    return false;
  }
  if (mapping.u.mapping.populated_bytes == 0) {
    return false;
  }
  if (ZX_INFO_VMO_TYPE(vmo.flags) == ZX_INFO_VMO_TYPE_PHYSICAL ||
      vmo.cache_policy != ZX_CACHE_POLICY_CACHED) {
    return false;
  }
  if ((vmo.flags & ZX_INFO_VMO_PAGER_BACKED) != 0 && (vmo.flags & ZX_INFO_VMO_IS_COW_CLONE) == 0) {
    return false;
  }
  if (HoldsAnyPointer(pointers.stack_pointers, mapping)) {
    return true;
  }
  if (HoldsAnyPointer(pointers.scs_pointers, mapping)) {
    return false;
  }
  const uint64_t filesz = segment_filesz.value_or(mapping.size);
  // Exempt kSharedOwner (e.g. starnix_kernel) because its shared address space contains large
  // sparse allocator arenas needed to inspect the kernel and all shared children; non-owner
  // processes may hold multi-GiB sparse reservations (e.g. V8/Wasm/Linux mmap) that bloat dumps.
  return layout.kind == AspaceKind::kSharedOwner || filesz <= mapping.u.mapping.populated_bytes ||
         filesz - mapping.u.mapping.populated_bytes <= kMaxUnpopulatedBytes;
}

zx::result<std::optional<size_t>> FindSharedOwner(std::span<const AspaceLayout> layouts) {
  bool saw_child = false;
  std::optional<size_t> owner;
  for (size_t i = 0; i < layouts.size(); ++i) {
    if (layouts[i].kind == AspaceKind::kSharedOwner) {
      owner = i;
    } else if (layouts[i].kind == AspaceKind::kSharedChild) {
      saw_child = true;
    }
  }
  if (saw_child && !owner) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  return zx::ok(owner);
}

// Uses covering-range lookup rather than exact base matching because adjacent PT_LOAD segments can
// share a boundary page or be merged into one contiguous mapping.
bool HasMatchingLoadMappings(std::span<const zx_info_maps_t> mappings, uint64_t elf_base,
                             std::span<const ElfLoadSegment> load_segments, uint64_t page_size) {
  if (page_size == 0) {
    return false;
  }
  const uint64_t page_mask = ~(page_size - 1);
  std::optional<uint64_t> first_load_vaddr;

  for (const ElfLoadSegment& seg : load_segments) {
    if (seg.memsz == 0) {
      continue;
    }
    const uint64_t seg_vaddr = seg.vaddr & page_mask;
    if (!first_load_vaddr) {
      first_load_vaddr = seg_vaddr;
    }
    if (seg_vaddr < *first_load_vaddr) {
      return false;
    }
    const uint64_t offset = seg_vaddr - *first_load_vaddr;
    if (offset > UINT64_MAX - elf_base) {
      return false;
    }
    const uint64_t expected_addr = elf_base + offset;

    auto it = std::ranges::upper_bound(mappings, expected_addr, {}, &zx_info_maps_t::base);
    if (it == mappings.begin()) {
      return false;
    }
    --it;
    if (expected_addr < it->base || expected_addr - it->base >= it->size) {
      return false;
    }
    if (seg.execute && (it->u.mapping.mmu_flags & ZX_VM_PERM_EXECUTE) == 0) {
      return false;
    }
  }
  return first_load_vaddr.has_value();
}

namespace {

template <typename ZxdumpError>
zx_status_t ErrorStatus(const ZxdumpError& error) {
  return error.status_ != ZX_OK ? error.status_ : ZX_ERR_INTERNAL;
}

template <typename DumpError>
zx_status_t DumpErrorStatus(const DumpError& error) {
  if (error.dump_error_) {
    return *error.dump_error_;
  }
  return error.status_ != ZX_OK ? error.status_ : ZX_ERR_IO;
}

fit::result<zx_status_t> WriteAllToSocket(const zx::socket& socket, zxdump::ByteView chunk) {
  while (!chunk.empty()) {
    size_t actual = 0;
    zx_status_t status = socket.write(0, chunk.data(), chunk.size(), &actual);
    if (status == ZX_OK) {
      chunk = chunk.subspan(actual);
      continue;
    }
    if (status == ZX_ERR_SHOULD_WAIT) {
      zx_signals_t pending = 0;
      status = socket.wait_one(ZX_SOCKET_WRITABLE | ZX_SOCKET_PEER_CLOSED, zx::time::infinite(),
                               &pending);
      if (status != ZX_OK) {
        return fit::error(status);
      }
      if ((pending & ZX_SOCKET_WRITABLE) == 0) {
        return fit::error(ZX_ERR_PEER_CLOSED);
      }
      continue;
    }
    return fit::error(status);
  }
  return fit::ok();
}

// Adapts zxdump's offset-based write callback to stream level-1 zstd-compressed chunks into
// |destination|, zero-filling sparse offset gaps. Callers must call ResetOffset() between
// artifacts and call Finish() to flush the final frame.
class ZstdSocketWriter {
 public:
  explicit ZstdSocketWriter(zx::socket destination)
      : ctx_(ZSTD_createCStream()),
        buffer_(std::make_unique<std::byte[]>(ZSTD_CStreamOutSize())),
        destination_(std::move(destination)) {
    ZSTD_CCtx_setParameter(ctx_, ZSTD_c_compressionLevel, 1);
    ZSTD_CCtx_setParameter(ctx_, ZSTD_c_enableLongDistanceMatching, 1);
    const unsigned int workers = std::min(4u, std::thread::hardware_concurrency());
    ZSTD_CCtx_setParameter(ctx_, ZSTD_c_nbWorkers, static_cast<int>(workers));
  }

  ~ZstdSocketWriter() { ZSTD_freeCStream(ctx_); }

  ZstdSocketWriter(const ZstdSocketWriter&) = delete;
  ZstdSocketWriter& operator=(const ZstdSocketWriter&) = delete;

  auto WriteCallback() {
    return [this](size_t offset, zxdump::ByteView data) -> fit::result<zx_status_t> {
      return Write(offset, data);
    };
  }

  void ResetOffset() { offset_ = 0; }

  fit::result<zx_status_t> Finish() {
    size_t compress_result = 0;
    do {
      ZSTD_inBuffer in = {};
      ZSTD_outBuffer out = {
          .dst = buffer_.get(),
          .size = ZSTD_CStreamOutSize(),
          .pos = buffer_pos_,
      };
      compress_result = ZSTD_compressStream2(ctx_, &out, &in, ZSTD_e_end);
      buffer_pos_ = out.pos;
      if (ZSTD_isError(compress_result)) {
        FX_LOGS(ERROR) << "Zstd Finish failed: " << ZSTD_getErrorName(compress_result);
        return fit::error(ZX_ERR_IO);
      }
      if (auto flush = Flush(); flush.is_error()) {
        return flush.take_error();
      }
    } while (compress_result != 0);
    return fit::ok();
  }

 private:
  fit::result<zx_status_t> Flush() {
    zxdump::ByteView out{buffer_.get(), buffer_pos_};
    buffer_pos_ = 0;
    if (out.empty()) {
      return fit::ok();
    }
    return WriteAllToSocket(destination_, out);
  }

  fit::result<zx_status_t> CompressChunk(zxdump::ByteView data) {
    ZSTD_inBuffer in = {.src = data.data(), .size = data.size(), .pos = 0};
    while (in.pos < in.size) {
      ZSTD_outBuffer out = {
          .dst = buffer_.get(),
          .size = ZSTD_CStreamOutSize(),
          .pos = buffer_pos_,
      };
      size_t result = ZSTD_compressStream2(ctx_, &out, &in, ZSTD_e_continue);
      buffer_pos_ = out.pos;
      if (ZSTD_isError(result)) {
        FX_LOGS(ERROR) << "Zstd Write failed: " << ZSTD_getErrorName(result);
        return fit::error(ZX_ERR_IO);
      }
      if (in.pos < in.size) {
        if (auto flush = Flush(); flush.is_error()) {
          return flush.take_error();
        }
      }
    }
    offset_ += in.pos;
    return fit::ok();
  }

  fit::result<zx_status_t> Write(size_t offset, zxdump::ByteView data) {
    ZX_ASSERT(offset >= offset_);
    ZX_ASSERT(!data.empty());

    // Zero-fill any holes before |offset|.
    while (offset > offset_) {
      static constexpr std::byte kZero[32] = {};
      auto pad = zxdump::ByteView{kZero, sizeof(kZero)}.subspan(
          0, std::min(offset - offset_, sizeof(kZero)));
      if (auto result = CompressChunk(pad); result.is_error()) {
        return result.take_error();
      }
    }

    return CompressChunk(data);
  }

  ZSTD_CStream* ctx_ = nullptr;
  std::unique_ptr<std::byte[]> buffer_;
  size_t buffer_pos_ = 0;
  size_t offset_ = 0;
  zx::socket destination_;
};

// Appends stack pointers (and arm64 shadow call stack pointers x18) of every thread in |process|.
// When |restricted_state_addrs| is provided, also reads each thread's Starnix restricted-state VMO
// so restricted-mode stacks are retained even while the thread is suspended in normal mode.
void AppendThreadPointers(
    const zx::process& process, const AspaceLayout& layout, std::set<uint64_t>* sp_out,
    std::set<uint64_t>* scs_out,
    const std::unordered_map<zx_koid_t, uint64_t>* restricted_state_addrs = nullptr) {
  auto koids = debug_agent::zircon::GetInfoVector<zx_koid_t>(process, ZX_INFO_PROCESS_THREADS);
  if (koids.is_error()) {
    return;
  }
  for (zx_koid_t tid : *koids) {
    zx::thread thread;
    if (process.get_child(tid, ZX_RIGHT_SAME_RIGHTS, &thread) != ZX_OK) {
      continue;
    }
    zx_thread_state_general_regs_t regs = {};
    if (thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)) != ZX_OK) {
      continue;
    }
    if (sp_out) {
      sp_out->insert(GetStackPointer(regs));
    }
#ifdef __aarch64__
    // In restricted mode, regs.r[18] holds the Linux guest's x18 rather than Fuchsia's shadow
    // call stack pointer. Skip inserting it so guest writable mappings are not falsely pruned.
    const bool in_restricted_mode =
        layout.kind == AspaceKind::kSharedChild &&
        (regs.pc < layout.shared_base || regs.pc - layout.shared_base >= layout.shared_size);
    if (scs_out && !in_restricted_mode) {
      scs_out->insert(regs.r[18]);
    }
#endif
    if (sp_out && restricted_state_addrs) {
      if (auto it = restricted_state_addrs->find(tid); it != restricted_state_addrs->end()) {
        zx_restricted_state_t restricted = {};
        size_t actual = 0;
        if (process.read_memory(it->second, &restricted, sizeof(restricted), &actual) == ZX_OK &&
            actual == sizeof(restricted)) {
          if (const uint64_t restricted_sp = GetStackPointer(restricted); restricted_sp != 0) {
            sp_out->insert(restricted_sp);
          }
        }
      }
    }
  }
}

std::vector<ElfLoadSegment> ExtractLoadSegments(const zxdump::AnyElfPhdrsBuffer& phdrs_buffer) {
  return std::visit(
      [](const auto& buffer) {
        std::vector<ElfLoadSegment> result;
        for (const auto& phdr : *buffer) {
          using Phdr = std::decay_t<decltype(phdr)>;
          if (phdr.type == elfldltl::ElfPhdrType::kLoad && phdr.memsz > 0) {
            result.push_back({
                .vaddr = phdr.vaddr,
                .memsz = phdr.memsz,
                .execute = (phdr.flags & Phdr::kExecute) != 0,
            });
          }
        }
        return result;
      },
      phdrs_buffer);
}

// Segment pruning policy using SegmentDisposition::filesz only:
// - Unreadable mappings (guard pages) are elided.
// - Writable and non-executable RELRO mappings follow ShouldDumpWritableMapping.
// - Loaded read-only ELF mappings keep their leading pages up to the GNU build ID note.
// - Non-executable raw ELF file mappings and other read-only mappings are elided.
zxdump::SegmentCallback MakeSegmentPruner(zxdump::Process& process,
                                          std::vector<zx_info_maps_t> mappings, uint64_t page_size,
                                          const AspaceLayout& layout, ThreadPointers pointers) {
  return [&process, mappings = std::move(mappings), page_size, layout,
          pointers = std::move(pointers)](
             zxdump::SegmentDisposition segment, const zx_info_maps_t& mapping,
             const zx_info_vmo_t& vmo) -> fit::result<zxdump::Error, zxdump::SegmentDisposition> {
    if (segment.filesz == 0 || (mapping.u.mapping.mmu_flags & ZX_VM_PERM_READ) == 0) {
      segment.filesz = 0;
      return fit::ok(segment);
    }
    if ((mapping.u.mapping.mmu_flags & ZX_VM_PERM_WRITE) != 0 || IsRelroMapping(mapping)) {
      if (!ShouldDumpWritableMapping(mapping, vmo, layout, pointers, segment.filesz)) {
        segment.filesz = 0;
      }
      return fit::ok(segment);
    }
    if (zxdump::IsLikelyElfMapping(mapping)) {
      if (auto phdrs = zxdump::DetectElf(process, mapping);
          phdrs.is_ok() && !phdrs->empty() &&
          HasMatchingLoadMappings(mappings, mapping.base, ExtractLoadSegments(*phdrs), page_size)) {
        if (auto identity = zxdump::DetectElfIdentity(process, mapping, *phdrs);
            identity.is_ok() && identity->build_id.size > 0) {
          const zxdump::SegmentDisposition::Note& note = identity->build_id;
          if (note.vaddr >= mapping.base && note.vaddr - mapping.base <= segment.filesz &&
              note.size <= segment.filesz - (note.vaddr - mapping.base)) {
            segment.note = note;
            segment.filesz =
                std::min(segment.filesz,
                         fbl::round_up((segment.note->vaddr - mapping.base) + segment.note->size,
                                       page_size));
            return fit::ok(segment);
          }
        }
      }
    }
    segment.filesz = 0;
    return fit::ok(segment);
  };
}

zx::result<std::optional<size_t>> ValidateSharedOwner(
    const std::vector<SuspendedProcess>& processes) {
  std::vector<AspaceLayout> layouts;
  layouts.reserve(processes.size());
  for (const SuspendedProcess& proc : processes) {
    layouts.push_back(proc.layout);
  }
  auto owner = FindSharedOwner(layouts);
  if (owner.is_error()) {
    FX_LOGS(ERROR) << "A job has processes in a shared address space but not its owner";
    return owner.take_error();
  }
  return owner;
}

constexpr size_t kMaxArchiveMemberSize = 9'999'999'999ULL;

zx_status_t WriteProcessCore(ZstdSocketWriter& writer, zxdump::ProcessDump& dump) {
  writer.ResetOffset();
  if (auto headers = dump.DumpHeaders(writer.WriteCallback()); headers.is_error()) {
    return DumpErrorStatus(headers.error_value());
  }
  if (auto memory = dump.DumpMemory(writer.WriteCallback()); memory.is_error()) {
    return DumpErrorStatus(memory.error_value());
  }
  return ZX_OK;
}

zx_status_t WriteMemberHeader(ZstdSocketWriter& writer, std::string_view name, size_t size,
                              time_t date) {
  if (size > kMaxArchiveMemberSize) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  writer.ResetOffset();
  if (auto result = zxdump::JobDump::DumpMemberHeader(writer.WriteCallback(), 0, name, size, date);
      result.is_error()) {
    return DumpErrorStatus(result.error_value());
  }
  return ZX_OK;
}

// Collects and streams one already-suspended process using a fresh scoped TaskHolder so its
// map, VMO, and thread note buffers are released immediately after writing.
zx_status_t CollectAndWriteProcess(const SuspendedProcess& proc, uint64_t page_size, time_t now,
                                   ThreadPointers pointers, bool write_member_header,
                                   ZstdSocketWriter& writer) {
  zx::process dup;
  if (zx_status_t status = proc.handle.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup); status != ZX_OK) {
    return status;
  }
  zxdump::TaskHolder holder;
  auto inserted = holder.Insert(std::move(dup));
  if (inserted.is_error()) {
    return ErrorStatus(inserted.error_value());
  }
  auto& process = static_cast<zxdump::Process&>(inserted->get());
  zxdump::ProcessDump dump(process);
  dump.set_date(now);
  if (auto threads = dump.SuspendAndCollectThreads(); threads.is_error()) {
    FX_LOGS(ERROR) << "Cannot collect threads of process " << process.koid() << ": "
                   << threads.error_value().op_;
    return ErrorStatus(threads.error_value());
  }
  std::vector<zx_info_maps_t> mappings;
  if (auto maps = process.get_info<ZX_INFO_PROCESS_MAPS>(); maps.is_ok()) {
    for (const zx_info_maps_t& entry : *maps) {
      if (entry.type == ZX_INFO_MAPS_TYPE_MAPPING) {
        mappings.push_back(entry);
      }
    }
  }
  auto size = dump.CollectProcess(
      MakeSegmentPruner(process, std::move(mappings), page_size, proc.layout, std::move(pointers)));
  if (size.is_error()) {
    FX_LOGS(ERROR) << "Cannot collect process " << process.koid() << ": " << size.error_value().op_;
    return ErrorStatus(size.error_value());
  }
  if (write_member_header) {
    const std::string name = "core." + std::to_string(process.koid());
    if (zx_status_t status = WriteMemberHeader(writer, name, *size, now); status != ZX_OK) {
      return status;
    }
  }
  return WriteProcessCore(writer, dump);
}

// Scans |proc|'s shared address space for Starnix "restricted_state_vmo:<tid>" mappings.
std::unordered_map<zx_koid_t, uint64_t> ReadRestrictedStateAddrs(const SuspendedProcess& proc) {
  FX_CHECK(proc.layout.kind != AspaceKind::kNormal);
  if (auto maps =
          debug_agent::zircon::GetInfoVector<zx_info_maps_t>(proc.handle, ZX_INFO_PROCESS_MAPS);
      maps.is_ok()) {
    return ExtractRestrictedStateAddrs(*maps);
  }
  return {};
}

zx_status_t DumpSingleProcess(zx::process target, uint64_t page_size, ZstdSocketWriter& writer) {
  const time_t now = std::time(nullptr);
  auto suspended = ZxdumpSuspender::SuspendProcess(std::move(target));
  if (suspended.is_error()) {
    return suspended.status_value();
  }
  const SuspendedProcess& proc = suspended->processes().front();
  std::unordered_map<zx_koid_t, uint64_t> restricted_state_addrs;
  if (proc.layout.kind == AspaceKind::kSharedChild) {
    restricted_state_addrs = ReadRestrictedStateAddrs(proc);
  }
  ThreadPointers pointers;
  AppendThreadPointers(proc.handle, proc.layout, &pointers.stack_pointers, &pointers.scs_pointers,
                       restricted_state_addrs.empty() ? nullptr : &restricted_state_addrs);
  return CollectAndWriteProcess(proc, page_size, now, std::move(pointers), false, writer);
}

// Suspends and collects all direct processes of |root_job| in one single pass, then streams the
// job archive (!<arch>). Child jobs are not recursed into.
zx_status_t DumpJobArchive(zx::job root_job, uint64_t page_size, ZstdSocketWriter& writer) {
  const time_t now = std::time(nullptr);

  auto suspended = ZxdumpSuspender::SuspendJob(root_job);
  if (suspended.is_error()) {
    return suspended.status_value();
  }
  const std::vector<SuspendedProcess>& processes = suspended->processes();

  auto shared_owner_idx = ValidateSharedOwner(processes);
  if (shared_owner_idx.is_error()) {
    return shared_owner_idx.status_value();
  }

  ThreadPointers shared_pointers;
  std::vector<ThreadPointers> process_pointers(processes.size());
  size_t restricted_vmo_count = 0;
  {
    // All kSharedChild processes share the same shared address space as kSharedOwner, where
    // Starnix maps every restricted_state_vmo:<tid>. Scan kSharedOwner's maps once instead of per
    // child, keyed by thread KOID so each kSharedChild only reads its own threads' restricted SPs.
    std::unordered_map<zx_koid_t, uint64_t> restricted_state_addrs;
    if (const std::optional<size_t> owner_idx = *shared_owner_idx; owner_idx.has_value()) {
      restricted_state_addrs = ReadRestrictedStateAddrs(processes[*owner_idx]);
      restricted_vmo_count = restricted_state_addrs.size();
    }
    const auto* restricted_addrs =
        restricted_state_addrs.empty() ? nullptr : &restricted_state_addrs;

    for (size_t i = 0; i < processes.size(); ++i) {
      const SuspendedProcess& proc = processes[i];
      if (proc.layout.kind == AspaceKind::kSharedOwner) {
        AppendThreadPointers(proc.handle, proc.layout, &shared_pointers.stack_pointers,
                             &shared_pointers.scs_pointers);
      } else if (proc.layout.kind == AspaceKind::kSharedChild) {
        AppendThreadPointers(proc.handle, proc.layout, &process_pointers[i].stack_pointers,
                             &process_pointers[i].scs_pointers, restricted_addrs);
        // Merge only shared-aspace SPs (keeping restricted-mode SPs out of shared_pointers) and
        // normal-mode SCS pointers into shared_pointers for kSharedOwner.
        shared_pointers.stack_pointers.insert(
            process_pointers[i].stack_pointers.lower_bound(proc.layout.shared_base),
            process_pointers[i].stack_pointers.end());
        shared_pointers.scs_pointers.insert(process_pointers[i].scs_pointers.begin(),
                                            process_pointers[i].scs_pointers.end());
      } else {
        AppendThreadPointers(proc.handle, proc.layout, &process_pointers[i].stack_pointers,
                             &process_pointers[i].scs_pointers);
      }
    }
  }
  FX_LOGS(INFO) << "Found " << shared_pointers.stack_pointers.size() << " stack pointers, "
                << shared_pointers.scs_pointers.size() << " shadow call stack pointers, and "
                << restricted_vmo_count << " restricted state VMOs across shared-aspace processes";
  if (const std::optional<size_t> owner_idx = *shared_owner_idx; owner_idx.has_value()) {
    process_pointers[*owner_idx] = std::move(shared_pointers);
  }

  // Emit the job archive header (magic + name table + job notes).
  {
    zx::job dup_root;
    if (zx_status_t status = root_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_root); status != ZX_OK) {
      return status;
    }
    zxdump::TaskHolder root_holder;
    auto inserted = root_holder.Insert(std::move(dup_root));
    if (inserted.is_error()) {
      return ErrorStatus(inserted.error_value());
    }
    auto& job = static_cast<zxdump::Job&>(inserted->get());
    zxdump::JobDump root_dump(job);
    if (auto stub_size = root_dump.CollectJob(); stub_size.is_error()) {
      FX_LOGS(ERROR) << "Cannot collect job " << job.koid() << ": " << stub_size.error_value().op_;
      return ErrorStatus(stub_size.error_value());
    }
    writer.ResetOffset();
    if (auto headers = root_dump.DumpHeaders(writer.WriteCallback(), now); headers.is_error()) {
      return DumpErrorStatus(headers.error_value());
    }
  }

  // Stream each direct process core with its own scoped TaskHolder so collector RAM stays bounded.
  for (size_t i = 0; i < processes.size(); ++i) {
    if (zx_status_t status = CollectAndWriteProcess(processes[i], page_size, now,
                                                    std::move(process_pointers[i]), true, writer);
        status != ZX_OK) {
      return status;
    }
  }
  return ZX_OK;
}

}  // namespace

zx_status_t StreamZxdump(zx::handle task, zx::socket destination) {
  if (!task.is_valid() || !destination.is_valid()) {
    return ZX_ERR_BAD_HANDLE;
  }

  zx_info_handle_basic_t basic = {};
  if (zx_status_t status =
          task.get_info(ZX_INFO_HANDLE_BASIC, &basic, sizeof(basic), nullptr, nullptr);
      status != ZX_OK) {
    return status;
  }
  if (basic.type != ZX_OBJ_TYPE_PROCESS && basic.type != ZX_OBJ_TYPE_JOB) {
    return ZX_ERR_WRONG_TYPE;
  }
  const zx_koid_t self_koid = debug_agent::zircon::KoidForObject(*zx::process::self());
  if (basic.koid == self_koid) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  const uint64_t page_size = zx_system_get_page_size();
  ZstdSocketWriter writer(std::move(destination));
  zx_status_t status = basic.type == ZX_OBJ_TYPE_PROCESS
                           ? DumpSingleProcess(zx::process(task.release()), page_size, writer)
                           : DumpJobArchive(zx::job(task.release()), page_size, writer);
  if (status == ZX_OK) {
    if (auto finish = writer.Finish(); finish.is_error()) {
      status = finish.error_value();
    }
  }
  return status;
}

}  // namespace zxdump_collector
