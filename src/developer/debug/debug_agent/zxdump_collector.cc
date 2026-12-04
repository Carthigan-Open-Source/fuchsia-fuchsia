// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zxdump_collector.h"

#include <errno.h>
#include <lib/fdio/fd.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zxdump/dump.h>
#include <lib/zxdump/elf-search.h>
#include <lib/zxdump/task.h>
#include <lib/zxdump/zstd-writer.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <cstring>
#include <ctime>
#include <string>
#include <string_view>
#include <vector>

#include <fbl/algorithm.h>
#include <fbl/unique_fd.h>

#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/debug_agent/zxdump_suspender.h"
#include "src/developer/debug/shared/logging/logging.h"

namespace debug_agent {

AspaceLayout ClassifyAspaces(std::span<const zx_info_maps_t> maps) {
  auto info = zircon::FindSharedAspace(maps);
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

bool ShouldDumpWritableMapping(const zx_info_maps_t& mapping, const zx_info_vmo_t& vmo,
                               const AspaceLayout& layout) {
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
  return true;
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

namespace {

template <typename ZxdumpError>
zx_status_t ErrorStatus(const ZxdumpError& error) {
  return error.status_ != ZX_OK ? error.status_ : ZX_ERR_INTERNAL;
}

zx_status_t WriterErrorStatus(int error) {
  if (error == EPIPE || error == ECONNRESET) {
    return ZX_ERR_PEER_CLOSED;
  }
  return ZX_ERR_IO;
}

template <typename DumpError>
zx_status_t DumpErrorStatus(const DumpError& error) {
  if (error.dump_error_) {
    return WriterErrorStatus(error.dump_error_->error_);
  }
  return error.status_ != ZX_OK ? error.status_ : ZX_ERR_IO;
}

// Segment pruning policy:
// - Unreadable mappings (guard pages) are elided.
// - Writable mappings (stacks, heaps, data, BSS) are dumped in full.
// - Read-only ELF mappings keep their leading pages up to the GNU build ID note so the debugger
//   can identify the module and read its ELF headers while eliding the rest of .text/.rodata.
// - Other read-only mappings are elided.
zxdump::SegmentCallback MakeSegmentPruner(zxdump::ProcessDump& dump, uint64_t page_size,
                                          const AspaceLayout& layout) {
  return [&dump, page_size, layout](
             zxdump::SegmentDisposition segment, const zx_info_maps_t& mapping,
             const zx_info_vmo_t& vmo) -> fit::result<zxdump::Error, zxdump::SegmentDisposition> {
    if (segment.filesz == 0 ||
        (mapping.u.mapping.mmu_flags & ZX_VM_PERM_READ) == 0) {  // NOLINT(bugprone-signed-bitwise)
      segment.filesz = 0;
      return fit::ok(segment);
    }
    if ((mapping.u.mapping.mmu_flags & ZX_VM_PERM_WRITE) != 0) {  // NOLINT(bugprone-signed-bitwise)
      // Sanitizer shadow VMOs span terabytes of virtual space once touched.
      const std::string_view vmo_name(vmo.name, strnlen(vmo.name, sizeof(vmo.name)));
      if (vmo_name == "asan-shadow" || vmo_name == "hwasan-shadow") {
        segment.filesz = 0;
        return fit::ok(segment);
      }
      if (!ShouldDumpWritableMapping(mapping, vmo, layout)) {
        segment.filesz = 0;
      }
      return fit::ok(segment);
    }
    if (zxdump::IsLikelyElfMapping(mapping)) {
      if (auto note = dump.FindBuildIdNote(mapping); note.is_ok() && *note) {
        if (note->vaddr >= mapping.base && note->vaddr - mapping.base <= segment.filesz &&
            note->size <= segment.filesz - (note->vaddr - mapping.base)) {
          segment.note = *note;
          segment.filesz = std::min(
              segment.filesz,
              fbl::round_up((segment.note->vaddr - mapping.base) + segment.note->size, page_size));
          return fit::ok(segment);
        }
      }
    }
    segment.filesz = 0;
    return fit::ok(segment);
  };
}

zx_status_t ValidateSharedOwner(const std::vector<SuspendedProcess>& processes) {
  std::vector<AspaceLayout> layouts;
  layouts.reserve(processes.size());
  for (const SuspendedProcess& proc : processes) {
    layouts.push_back(proc.layout);
  }
  if (auto owner = FindSharedOwner(layouts); owner.is_error()) {
    LOGS(Error) << "A job has processes in a shared address space but not its owner";
    return owner.status_value();
  }
  return ZX_OK;
}

constexpr size_t kMaxArchiveMemberSize = 9'999'999'999ULL;

zx_status_t WriteProcessCore(zxdump::ZstdWriter& writer, zxdump::ProcessDump& dump) {
  writer.ResetOffset();
  if (auto headers = dump.DumpHeaders(writer.AccumulateFragmentsCallback()); headers.is_error()) {
    return DumpErrorStatus(headers.error_value());
  }
  if (auto write = writer.WriteFragments(); write.is_error()) {
    return WriterErrorStatus(write.error_value().error_);
  }
  if (auto memory = dump.DumpMemory(writer.WriteCallback()); memory.is_error()) {
    return DumpErrorStatus(memory.error_value());
  }
  return ZX_OK;
}

zx_status_t WriteMemberHeader(zxdump::ZstdWriter& writer, std::string_view name, size_t size,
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
                                   bool write_member_header, zxdump::ZstdWriter& writer) {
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
    LOGS(Error) << "Cannot collect threads of process " << process.koid() << ": "
                << threads.error_value().op_;
    return ErrorStatus(threads.error_value());
  }
  auto size = dump.CollectProcess(MakeSegmentPruner(dump, page_size, proc.layout));
  if (size.is_error()) {
    LOGS(Error) << "Cannot collect process " << process.koid() << ": " << size.error_value().op_;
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

zx_status_t DumpSingleProcess(zx::process target, uint64_t page_size, zxdump::ZstdWriter& writer) {
  const time_t now = std::time(nullptr);
  auto suspended = ZxdumpSuspender::SuspendProcess(std::move(target));
  if (suspended.is_error()) {
    return suspended.status_value();
  }
  return CollectAndWriteProcess(suspended->processes().front(), page_size, now, false, writer);
}

// Suspends and collects all direct processes of |root_job| in one single pass, then streams the
// job archive (!<arch>). Child jobs are not recursed into.
zx_status_t DumpJobArchive(zx::job root_job, uint64_t page_size, zxdump::ZstdWriter& writer) {
  const time_t now = std::time(nullptr);
  auto suspended = ZxdumpSuspender::SuspendJob(root_job);
  if (suspended.is_error()) {
    return suspended.status_value();
  }
  const std::vector<SuspendedProcess>& processes = suspended->processes();

  if (zx_status_t status = ValidateSharedOwner(processes); status != ZX_OK) {
    return status;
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
      LOGS(Error) << "Cannot collect job " << job.koid() << ": " << stub_size.error_value().op_;
      return ErrorStatus(stub_size.error_value());
    }
    writer.ResetOffset();
    if (auto headers = root_dump.DumpHeaders(writer.AccumulateFragmentsCallback(), now);
        headers.is_error()) {
      return DumpErrorStatus(headers.error_value());
    }
    if (auto write = writer.WriteFragments(); write.is_error()) {
      return WriterErrorStatus(write.error_value().error_);
    }
  }

  // Stream each direct process core with its own scoped TaskHolder so collector RAM stays bounded.
  for (const SuspendedProcess& proc : processes) {
    if (zx_status_t status = CollectAndWriteProcess(proc, page_size, now, true, writer);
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
  const zx_koid_t self_koid = zircon::KoidForObject(*zx::process::self());
  if (basic.koid == self_koid) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  fbl::unique_fd fd;
  if (zx_status_t status = fdio_fd_create(destination.release(), fd.reset_and_get_address());
      status != ZX_OK) {
    return status;
  }

  const uint64_t page_size = zx_system_get_page_size();
  zxdump::ZstdWriter writer(std::move(fd));
  zx_status_t status = basic.type == ZX_OBJ_TYPE_PROCESS
                           ? DumpSingleProcess(zx::process(task.release()), page_size, writer)
                           : DumpJobArchive(zx::job(task.release()), page_size, writer);
  if (status == ZX_OK) {
    if (auto finish = writer.Finish(); finish.is_error()) {
      status = WriterErrorStatus(finish.error_value().error_);
    }
  }
  return status;
}

}  // namespace debug_agent
