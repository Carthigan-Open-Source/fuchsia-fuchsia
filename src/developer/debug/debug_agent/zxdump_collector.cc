// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zxdump_collector.h"

#include <errno.h>
#include <lib/fdio/fd.h>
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
#include "src/developer/debug/shared/logging/logging.h"
namespace debug_agent {

namespace {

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
zxdump::SegmentCallback MakeSegmentPruner(zxdump::ProcessDump& dump, uint64_t page_size) {
  return [&dump, page_size](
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
      // Skip writable mappings that are guaranteed to read as all zeros:
      // - populated_bytes == 0: no pages have been written (neither in RAM nor compressed).
      // - parent_koid == ZX_KOID_INVALID: not a CoW child inheriting data from a parent VMO.
      // - !ZX_INFO_VMO_PAGER_BACKED: no backing store/file that can page in data on demand.
      if (mapping.u.mapping.populated_bytes == 0 && vmo.parent_koid == ZX_KOID_INVALID &&
          !(vmo.flags & ZX_INFO_VMO_PAGER_BACKED)) {  // NOLINT(bugprone-signed-bitwise)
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

struct CollectedProcess {
  CollectedProcess(zx_koid_t pid, zxdump::Process& process, time_t dump_date)
      : koid(pid), dump(process), date(dump_date) {}

  zx_koid_t koid = ZX_KOID_INVALID;
  zxdump::ProcessDump dump;
  size_t core_size = 0;
  time_t date = 0;
};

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
  writer.ResetOffset();
  if (auto result = zxdump::JobDump::DumpMemberHeader(writer.WriteCallback(), 0, name, size, date);
      result.is_error()) {
    return DumpErrorStatus(result.error_value());
  }
  return ZX_OK;
}

zx_status_t DumpSingleProcess(zxdump::Process& process, uint64_t page_size,
                              zxdump::ZstdWriter& writer) {
  zxdump::ProcessDump dump(process);
  dump.set_date(std::time(nullptr));
  if (auto result = dump.SuspendAndCollectThreads(); result.is_error()) {
    return result.error_value().status_ != ZX_OK ? result.error_value().status_ : ZX_ERR_INTERNAL;
  }
  if (auto result = dump.CollectProcess(MakeSegmentPruner(dump, page_size)); result.is_error()) {
    return result.error_value().status_ != ZX_OK ? result.error_value().status_ : ZX_ERR_INTERNAL;
  }
  return WriteProcessCore(writer, dump);
}

// Suspends and collects all direct processes of |job| in one single pass, then streams the job
// archive (!<arch>). Child jobs are not recursed into.
zx_status_t DumpJobArchive(zxdump::Job& job, uint64_t page_size, zx_koid_t self_koid,
                           zxdump::ZstdWriter& writer) {
  const time_t now = std::time(nullptr);
  zxdump::JobDump job_dump(job);
  if (auto stub_size = job_dump.CollectJob(); stub_size.is_error()) {
    LOGS(Warn) << "JobDump::CollectJob(" << job.koid()
               << ") failed: " << stub_size.error_value().op_;
    return ZX_ERR_INTERNAL;
  }

  std::vector<CollectedProcess> processes;
  if (auto procs = job_dump.CollectProcesses(); procs.is_ok()) {
    for (auto& [pid, process] : procs->get()) {
      if (pid == self_koid) {
        LOGS(Warn) << "Skipping self process " << pid << " during job dump";
        continue;
      }
      CollectedProcess collected(pid, process, now);
      collected.dump.set_date(now);
      if (auto suspend = collected.dump.SuspendAndCollectThreads(); suspend.is_error()) {
        LOGS(Warn) << "Skipping process " << pid
                   << " (SuspendAndCollectThreads: " << suspend.error_value().op_ << ")";
        continue;
      }
      auto size = collected.dump.CollectProcess(MakeSegmentPruner(collected.dump, page_size));
      if (size.is_error()) {
        LOGS(Warn) << "Skipping process " << pid << " (CollectProcess: " << size.error_value().op_
                   << ")";
        continue;
      }
      collected.core_size = *size;
      processes.push_back(std::move(collected));
    }
  } else {
    LOGS(Warn) << "JobDump::CollectProcesses(" << job.koid()
               << ") failed: " << procs.error_value().op_;
  }

  writer.ResetOffset();
  if (auto headers = job_dump.DumpHeaders(writer.AccumulateFragmentsCallback(), now);
      headers.is_error()) {
    return DumpErrorStatus(headers.error_value());
  }
  if (auto write = writer.WriteFragments(); write.is_error()) {
    return WriterErrorStatus(write.error_value().error_);
  }

  for (CollectedProcess& proc : processes) {
    const std::string name = "core." + std::to_string(proc.koid);
    if (zx_status_t status = WriteMemberHeader(writer, name, proc.core_size, proc.date);
        status != ZX_OK) {
      return status;
    }
    if (zx_status_t status = WriteProcessCore(writer, proc.dump); status != ZX_OK) {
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

  zxdump::TaskHolder holder;
  auto inserted = holder.Insert(std::move(task));
  if (inserted.is_error()) {
    return inserted.error_value().status_ != ZX_OK ? inserted.error_value().status_
                                                   : ZX_ERR_INTERNAL;
  }

  fbl::unique_fd fd;
  if (zx_status_t status = fdio_fd_create(destination.release(), fd.reset_and_get_address());
      status != ZX_OK) {
    return status;
  }

  const uint64_t page_size = zx_system_get_page_size();
  zxdump::ZstdWriter writer(std::move(fd));
  zx_status_t status =
      basic.type == ZX_OBJ_TYPE_PROCESS
          ? DumpSingleProcess(static_cast<zxdump::Process&>(inserted->get()), page_size, writer)
          : DumpJobArchive(static_cast<zxdump::Job&>(inserted->get()), page_size, self_koid,
                           writer);
  if (status == ZX_OK) {
    if (auto finish = writer.Finish(); finish.is_error()) {
      status = WriterErrorStatus(finish.error_value().error_);
    }
  }
  return status;
}

}  // namespace debug_agent
