// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/zxdump_loader.h"

#include <lib/zxdump/elf-search.h>
#include <lib/zxdump/task.h>
#include <zircon/syscalls/object.h>

#include <cstdio>
#include <cstring>
#include <map>
#include <optional>
#include <span>
#include <string_view>

#include <fbl/unique_fd.h>

#include "src/developer/debug/ipc/unwinder_support.h"
#include "src/developer/debug/shared/logging/logging.h"
#include "src/developer/debug/shared/zx_status.h"
#include "src/developer/debug/zxdb/client/zxdump_memory.h"
#include "src/developer/debug/zxdb/client/zxdump_preparer.h"
#include "src/developer/debug/zxdb/client/zxdump_thread_state.h"
#include "src/lib/unwinder/cfi_unwinder.h"
#include "src/lib/unwinder/elf_module_cache.h"
#include "src/lib/unwinder/fp_unwinder.h"
#include "src/lib/unwinder/plt_unwinder.h"
#include "src/lib/unwinder/scs_unwinder.h"
#include "src/lib/unwinder/sigreturn_unwinder.h"
#include "src/lib/unwinder/unwind.h"

namespace zxdb {

namespace {

constexpr char kOnlyArm64[] = "This dump loader supports only arm64 thread state.";

std::string ErrorString(const zxdump::Error& error) {
  return std::string(error.op_) + ": " + debug::ZxStatusToString(error.status_);
}

template <class ObjectType>
std::string ObjectName(ObjectType& object) {
  auto name = object.template get_property<ZX_PROP_NAME>();
  if (name.is_error()) {
    return std::string();
  }
  return std::string(name->data(), strnlen(name->data(), name->size()));
}

debug::Arch ArchFromMachine(elfldltl::ElfMachine machine) {
  switch (machine) {
    case elfldltl::ElfMachine::kAarch64:
      return debug::Arch::kArm64;
    case elfldltl::ElfMachine::kX86_64:
      return debug::Arch::kX64;
    case elfldltl::ElfMachine::kRiscv:
      return debug::Arch::kRiscv64;
    default:
      return debug::Arch::kUnknown;
  }
}

std::string BuildIdToHex(std::span<const uint8_t> bytes) {
  std::string result;
  result.reserve(bytes.size() * 2);
  for (uint8_t byte : bytes) {
    char hex[3];
    snprintf(hex, sizeof(hex), "%02x", byte);
    result.append(hex);
  }
  return result;
}

std::string ReadBuildId(zxdump::Process& process, const zxdump::ElfIdentity& identity) {
  if (identity.build_id.size <= zxdump::ElfIdentity::kBuildIdOffset) {
    return {};
  }
  auto nhdr = process.read_memory<zxdump::Elf::Nhdr>(identity.build_id.vaddr);
  if (nhdr.is_error()) {
    return {};
  }
  const uint32_t descsz = nhdr->descsz;
  if (descsz == 0 || identity.build_id.size - zxdump::ElfIdentity::kBuildIdOffset < descsz) {
    return {};
  }
  auto bytes = process.read_memory<uint8_t>(
      identity.build_id.vaddr + zxdump::ElfIdentity::kBuildIdOffset, descsz);
  if (bytes.is_error()) {
    return {};
  }
  return BuildIdToHex(**bytes);
}

// TODO(https://fxbug.dev/595498138): Remove this loader-side filter once debug_agent and
// zxdump_collector verify PT_LOAD segments against ZX_INFO_PROCESS_MAPS and exclude non-executable
// raw ELF file mappings from live module lists and zxdump memory.
//
// Returns false when |phdrs_buffer| declares an executable PT_LOAD segment, yet no mapping in
// |maps| covering that segment's loaded virtual address has ZX_VM_PERM_EXECUTE.
//
// This filters out raw read-only file mappings of an executable or shared library that happen to
// start with an ELF header. In practice, this occurs in two common cases:
//   1. Panicking Fuchsia Rust binaries: Rust's libstd panic backtrace handler (`library/backtrace`)
//      calls `mmap(..., PROT_READ, ...)` on `std::env::current_exe()` to symbolize frames and keeps
//      the mapping cached until `abort()`, leaving a second non-executable copy of the main ELF in
//      the crash dump.
//   2. Starnix/Android processes: processes such as `system_server` and `starnix_mlock_pins` map
//      `.oat`/`.odex` ELF files read-only alongside their loaded executable copies.
//
// Reporting both mappings with the same build ID breaks symbol resolution in zxdb:
// `ProcessSymbols::GetLoadedForModuleSymbols()` scans `modules_` in ascending base-address order
// and returns the lowest-address match. Whenever ASLR places the raw read-only copy below the
// loaded executable, zxdb resolves DWARF location lists against the wrong load address and reports
// frame locals as `<Unavailable>`.
bool HasExecutableLoadMapping(std::span<const zx_info_maps_t> maps, const zx_info_maps_t& elf_map,
                              const zxdump::AnyElfPhdrsBuffer& phdrs_buffer, uint64_t page_size) {
  const uint64_t page_mask =
      (page_size > 1 && (page_size & (page_size - 1)) == 0) ? ~(page_size - 1) : ~uint64_t{0};
  return std::visit(
      [&](const auto& buffer) -> bool {
        std::optional<uint64_t> first_load_vaddr;
        bool has_exec_phdr = false;
        for (const auto& phdr : *buffer) {
          using Phdr = std::decay_t<decltype(phdr)>;
          if (phdr.type != elfldltl::ElfPhdrType::kLoad) {
            continue;
          }
          const uint64_t vaddr = phdr.vaddr;
          if (!first_load_vaddr) {
            first_load_vaddr = vaddr & page_mask;
          }
          if ((phdr.flags & Phdr::kExecute) == 0) {
            continue;
          }
          has_exec_phdr = true;
          if (vaddr < *first_load_vaddr) {
            continue;
          }
          const uint64_t offset = vaddr - *first_load_vaddr;
          if (offset > UINT64_MAX - elf_map.base) {
            continue;
          }
          const uint64_t exec_addr = elf_map.base + offset;
          for (const zx_info_maps_t& candidate : maps) {
            if (candidate.type != ZX_INFO_MAPS_TYPE_MAPPING) {
              continue;
            }
            if (exec_addr >= candidate.base && exec_addr - candidate.base < candidate.size) {
              if ((candidate.u.mapping.mmu_flags & ZX_VM_PERM_EXECUTE) != 0) {
                return true;
              }
              break;
            }
          }
        }
        return !has_exec_phdr;
      },
      phdrs_buffer);
}

std::optional<debug_ipc::Module> TryReadModule(zxdump::Process& elf_source,
                                               const zx_info_maps_t& map,
                                               std::span<const zx_info_maps_t> maps,
                                               uint64_t page_size) {
  // TODO(https://fxbug.dev/591014760): Remove the Ehdr precheck once DetectElf() handles elided
  // (p_filesz == 0) segments without dereferencing an empty buffer.
  if (elf_source.read_memory<zxdump::Elf::Ehdr>(map.base).is_error()) {
    return std::nullopt;
  }
  auto phdrs = zxdump::DetectElf(elf_source, map);
  if (phdrs.is_error() || phdrs->empty()) {
    return std::nullopt;
  }
  if (!HasExecutableLoadMapping(maps, map, *phdrs, page_size)) {
    return std::nullopt;
  }
  auto identity = zxdump::DetectElfIdentity(elf_source, map, *phdrs);
  if (identity.is_error()) {
    return std::nullopt;
  }

  debug_ipc::Module module;
  module.base = map.base;
  module.build_id = ReadBuildId(elf_source, *identity);
  if (identity->soname.size > 0) {
    auto soname = elf_source.read_memory<char, std::string_view>(identity->soname.vaddr,
                                                                 identity->soname.size);
    if (soname.is_ok() && !soname->empty()) {
      module.name = std::string(**soname);
    }
  }
  if (module.name.empty()) {
    module.name = std::string(map.name, strnlen(map.name, sizeof(map.name)));
  }
  return module;
}

std::vector<debug_ipc::Module> FindModules(zxdump::Process& process,
                                           SharedAspaceOwner shared_owner) {
  std::vector<debug_ipc::Module> modules;
  auto maps = process.get_info<ZX_INFO_PROCESS_MAPS>();
  if (maps.is_error()) {
    return modules;
  }

  // Use DetectElf() + DetectElfIdentity() instead of zxdump::ElfSearch() so partially dumped
  // module mappings are still discovered.
  const uint64_t page_size = process.dump_page_size();
  for (const zx_info_maps_t& map : *maps) {
    if (!zxdump::IsLikelyElfMapping(map)) {
      continue;
    }
    zxdump::Process* owner = (shared_owner.process && map.base >= shared_owner.shared_base &&
                              map.base < shared_owner.shared_end)
                                 ? shared_owner.process
                                 : nullptr;
    // Try reading ELF metadata from the process first. For mappings inside the shared address
    // space, fall back to the shared owner process when the child's copy was deduplicated or
    // partially elided.
    std::optional<debug_ipc::Module> module = TryReadModule(process, map, *maps, page_size);
    if (owner && (!module || module->build_id.empty())) {
      if (auto owner_module = TryReadModule(*owner, map, *maps, page_size)) {
        if (!module || !owner_module->build_id.empty()) {
          module = std::move(owner_module);
        }
      }
    }
    if (module) {
      modules.push_back(std::move(*module));
    }
  }
  return modules;
}

// Runs only the requested unwinder, like debug_agent does for forced unwinders.
ErrOr<std::vector<unwinder::Frame>> UnwindWithOnly(unwinder::Frame::Trust trust,
                                                   unwinder::Memory* memory,
                                                   const std::vector<uint64_t>& module_bases,
                                                   const unwinder::Registers& registers,
                                                   size_t max_frames) {
  std::vector<unwinder::Module> modules;
  modules.reserve(module_bases.size());
  for (uint64_t base : module_bases) {
    modules.emplace_back(base, memory, unwinder::Module::AddressMode::kProcess);
  }
  unwinder::ElfModuleCache module_cache(modules);

  switch (trust) {
    case unwinder::Frame::Trust::kCFI:
      return unwinder::CfiUnwinder(module_cache).Unwind(memory, registers, max_frames);
    case unwinder::Frame::Trust::kFP:
      return unwinder::FramePointerUnwinder(module_cache).Unwind(memory, registers, max_frames);
    case unwinder::Frame::Trust::kSCS:
      return unwinder::ShadowCallStackUnwinder(module_cache).Unwind(memory, registers, max_frames);
    case unwinder::Frame::Trust::kPLT:
      return unwinder::PltUnwinder(module_cache).Unwind(memory, registers, max_frames);
    case unwinder::Frame::Trust::kSigReturn:
      return unwinder::SigReturnUnwinder(module_cache).Unwind(memory, registers, max_frames);
    case unwinder::Frame::Trust::kScan:
    case unwinder::Frame::Trust::kContext:
      return Err(ErrType::kInput, "Unsupported forced unwinder.");
  }
}

ErrOr<std::vector<debug_ipc::StackFrame>> UnwindFromDump(
    ZxdumpMemory& memory, const std::vector<uint64_t>& module_bases,
    const unwinder::Registers& registers, size_t max_depth,
    const std::vector<debug::RegisterValue>& thread_regs,
    std::optional<unwinder::Frame::Trust> forced_unwinder) {
  // Request one more frame for the CFA of the last frame, as the debug_agent does.
  std::vector<unwinder::Frame> frames;
  if (forced_unwinder) {
    auto unwound =
        UnwindWithOnly(*forced_unwinder, &memory, module_bases, registers, max_depth + 1);
    if (unwound.has_error()) {
      return unwound.err();
    }
    frames = std::move(unwound.value());
  } else {
    frames = unwinder::Unwind(&memory, module_bases, registers, max_depth + 1);
  }
  if (!frames.empty() && frames.back().fatal_error) {
    DEBUG_LOG(Thread) << "Unwinder aborted: " << frames.back().error.msg();
  }

  std::vector<debug_ipc::StackFrame> result = debug_ipc::ConvertFrames(frames);
  if (result.size() > max_depth) {
    result.resize(max_depth);
  }
  for (auto& frame : result) {
    frame.regs.insert(frame.regs.end(), thread_regs.begin(), thread_regs.end());
  }
  return result;
}

}  // namespace

class DumpProcess::Impl {
 public:
  // |process| and |shared_owner.process| (if non-null) must outlive this object.
  explicit Impl(zxdump::Process& process, SharedAspaceOwner shared_owner = {})
      : process_(process),
        shared_owner_(shared_owner),
        source_(process, shared_owner),
        memory_(source_) {}

  uint64_t koid() const { return process_.koid(); }
  std::string name() { return ObjectName(process_); }

  std::vector<debug_ipc::ThreadRecord> GetThreads() {
    std::vector<debug_ipc::ThreadRecord> records;
    auto threads = process_.threads();
    if (threads.is_error()) {
      return records;
    }
    for (auto& [thread_koid, thread] : threads->get()) {
      auto& record = records.emplace_back();
      record.id = {.process = koid(), .thread = thread_koid};
      record.name = ObjectName(thread);
      if (GetException(thread_koid)) {
        record.state = debug_ipc::ThreadRecord::State::kBlocked;
        record.blocked_reason = debug_ipc::ThreadRecord::BlockedReason::kException;
      } else {
        record.state = debug_ipc::ThreadRecord::State::kCoreDump;
      }
    }
    return records;
  }

  ErrOr<std::vector<debug::RegisterValue>> ReadRegisters(
      uint64_t thread_koid, const std::vector<debug::RegisterCategory>& categories) {
    auto thread = GetThread(thread_koid);
    if (thread.has_error()) {
      return thread.err();
    }
    if (process_.dump_machine() != elfldltl::ElfMachine::kAarch64) {
      return Err(ErrType::kNotSupported, kOnlyArm64);
    }

    std::vector<debug::RegisterValue> regs;
    for (debug::RegisterCategory category : categories) {
      switch (category) {
        case debug::RegisterCategory::kGeneral:
          if (auto state = thread.value()->read_state<zx_arm64_thread_state_general_regs_t>();
              state.is_ok()) {
            AppendArm64GeneralRegisters(*state, &regs);
          }
          break;
        case debug::RegisterCategory::kVector:
          if (auto bytes = thread.value()->read_state(ZX_THREAD_STATE_VECTOR_REGS); bytes.is_ok()) {
            if (auto state = DecodeArm64VectorRegs(*bytes)) {
              AppendArm64VectorRegisters(*state, &regs);
            }
          }
          break;
        case debug::RegisterCategory::kDebug:
          if (auto state = thread.value()->read_state<zx_arm64_thread_state_debug_regs_t>();
              state.is_ok()) {
            AppendArm64DebugRegisters(*state, &regs);
          }
          break;
        default:
          // arm64 has no separate floating point state: the vector state holds it.
          break;
      }
    }
    return regs;
  }

  std::optional<debug_ipc::NotifyException> GetException(uint64_t thread_koid) {
    auto thread = GetThread(thread_koid);
    if (thread.has_error() || process_.dump_machine() != elfldltl::ElfMachine::kAarch64) {
      return std::nullopt;
    }
    auto report = thread.value()->get_info<ZX_INFO_THREAD_EXCEPTION_REPORT>();
    if (report.is_error() || report->header.size == 0) {
      return std::nullopt;
    }
    return DecodeArm64ExceptionReport(*report);
  }

  std::vector<debug_ipc::Module> GetModules() {
    if (!modules_) {
      modules_ = FindModules(process_, shared_owner_);
    }
    return *modules_;
  }

  std::vector<debug_ipc::MemoryBlock> ReadMemory(uint64_t address, uint64_t size) {
    return memory_.ReadMemoryBlocks(address, size);
  }

  std::vector<debug_ipc::AddressRegion> GetAddressSpace(uint64_t address) {
    if (address == 0) {
      return memory_.regions();
    }
    std::vector<debug_ipc::AddressRegion> result;
    for (const debug_ipc::AddressRegion& region : memory_.regions()) {
      if (address >= region.base && address - region.base < region.size) {
        result.push_back(region);
      }
    }
    return result;
  }

  ErrOr<std::vector<debug_ipc::InfoHandle>> GetHandles() {
    auto table = process_.get_info<ZX_INFO_HANDLE_TABLE>();
    if (table.is_error()) {
      return Err(ErrType::kNotFound,
                 "The dump has no handle table (ZX_INFO_HANDLE_TABLE) for process " +
                     std::to_string(koid()) + ".");
    }
    std::map<uint64_t, const zx_info_vmo_t*> vmos;
    auto vmo_infos = process_.get_info<ZX_INFO_PROCESS_VMOS>();
    if (vmo_infos.is_ok()) {
      for (const zx_info_vmo_t& vmo : *vmo_infos) {
        vmos.emplace(vmo.koid, &vmo);
      }
    }
    std::vector<debug_ipc::InfoHandle> handles;
    for (const zx_info_handle_extended_t& entry : *table) {
      auto& handle = handles.emplace_back();
      handle.type = entry.type;
      handle.handle_value = entry.handle_value;
      handle.rights = entry.rights;
      handle.koid = entry.koid;
      handle.related_koid = entry.related_koid;
      handle.peer_owner_koid = entry.peer_owner_koid;
      if (entry.type != ZX_OBJ_TYPE_VMO) {
        continue;
      }
      if (auto found = vmos.find(entry.koid); found != vmos.end()) {
        const zx_info_vmo_t& vmo = *found->second;
        static_assert(sizeof(handle.ext.vmo.name) == sizeof(vmo.name));
        memcpy(handle.ext.vmo.name, vmo.name, sizeof(vmo.name));
        handle.ext.vmo.size_bytes = vmo.size_bytes;
        handle.ext.vmo.parent_koid = vmo.parent_koid;
        handle.ext.vmo.num_children = vmo.num_children;
        handle.ext.vmo.num_mappings = vmo.num_mappings;
        handle.ext.vmo.share_count = vmo.share_count;
        handle.ext.vmo.flags = vmo.flags;
        handle.ext.vmo.committed_bytes = vmo.committed_bytes;
        handle.ext.vmo.cache_policy = vmo.cache_policy;
        handle.ext.vmo.metadata_bytes = vmo.metadata_bytes;
        handle.ext.vmo.committed_change_events = vmo.committed_change_events;
      }
    }
    return handles;
  }

  ErrOr<std::vector<debug_ipc::StackFrame>> Unwind(
      uint64_t thread_koid, size_t max_depth,
      std::optional<debug_ipc::StackFrame::Trust> forced_unwinder) {
    auto thread = GetThread(thread_koid);
    if (thread.has_error()) {
      return thread.err();
    }
    if (process_.dump_machine() != elfldltl::ElfMachine::kAarch64) {
      return Err(ErrType::kNotSupported, kOnlyArm64);
    }
    auto general = thread.value()->read_state<zx_arm64_thread_state_general_regs_t>();
    if (general.is_error()) {
      return Err("No registers for thread " + std::to_string(thread_koid) + ": " +
                 ErrorString(general.error_value()));
    }

    std::vector<uint64_t> module_bases;
    for (const auto& module : GetModules()) {
      module_bases.push_back(module.base);
    }
    std::vector<debug::RegisterValue> thread_regs = {
        debug::RegisterValue(debug::RegisterID::kARMv8_tpidr, general->tpidr),
    };
    std::optional<unwinder::Frame::Trust> trust;
    if (forced_unwinder) {
      trust = debug_ipc::ConvertTrust(*forced_unwinder);
    }
    return UnwindFromDump(memory_, module_bases, Arm64UnwinderRegisters(*general), max_depth,
                          thread_regs, trust);
  }

 private:
  ErrOr<zxdump::Thread*> GetThread(uint64_t thread_koid) {
    auto threads = process_.threads();
    if (threads.is_error()) {
      return Err(ErrorString(threads.error_value()));
    }
    auto found = threads->get().find(thread_koid);
    if (found == threads->get().end()) {
      return Err(ErrType::kNotFound,
                 "Thread " + std::to_string(thread_koid) + " is not in the dump.");
    }
    return &found->second;
  }

  zxdump::Process& process_;
  SharedAspaceOwner shared_owner_;
  ZxdumpProcessSource source_;
  ZxdumpMemory memory_;
  std::optional<std::vector<debug_ipc::Module>> modules_;
};

DumpProcess::DumpProcess(std::unique_ptr<Impl> impl) : impl_(std::move(impl)) {}
DumpProcess::~DumpProcess() = default;

uint64_t DumpProcess::koid() const { return impl_->koid(); }
std::string DumpProcess::name() { return impl_->name(); }
std::vector<debug_ipc::ThreadRecord> DumpProcess::GetThreads() { return impl_->GetThreads(); }
ErrOr<std::vector<debug::RegisterValue>> DumpProcess::ReadRegisters(
    uint64_t thread_koid, const std::vector<debug::RegisterCategory>& categories) {
  return impl_->ReadRegisters(thread_koid, categories);
}
std::optional<debug_ipc::NotifyException> DumpProcess::GetException(uint64_t thread_koid) {
  return impl_->GetException(thread_koid);
}
std::vector<debug_ipc::Module> DumpProcess::GetModules() { return impl_->GetModules(); }
std::vector<debug_ipc::MemoryBlock> DumpProcess::ReadMemory(uint64_t address, uint64_t size) {
  return impl_->ReadMemory(address, size);
}
std::vector<debug_ipc::AddressRegion> DumpProcess::GetAddressSpace(uint64_t address) {
  return impl_->GetAddressSpace(address);
}
ErrOr<std::vector<debug_ipc::InfoHandle>> DumpProcess::GetHandles() { return impl_->GetHandles(); }
ErrOr<std::vector<debug_ipc::StackFrame>> DumpProcess::Unwind(
    uint64_t thread_koid, size_t max_depth,
    std::optional<debug_ipc::StackFrame::Trust> forced_unwinder) {
  return impl_->Unwind(thread_koid, max_depth, forced_unwinder);
}

class Dump::Impl {
 public:
  // TaskHolder is held by pointer: its move operations need the private JobTree definition.
  explicit Impl(std::unique_ptr<zxdump::TaskHolder> holder) : holder_(std::move(holder)) {
    CollectProcesses(holder_->root_job());
    std::vector<zxdump::Process*> all_processes;
    all_processes.reserve(processes_.size());
    for (auto& [koid, process] : processes_) {
      all_processes.push_back(process);
      if (arch_ == debug::Arch::kUnknown) {
        arch_ = ArchFromMachine(process->dump_machine());
      }
      if (page_size_ == 0 && process->dump_page_size() > 1) {
        page_size_ = process->dump_page_size();
      }
    }
    shared_owner_ = FindSharedAspaceOwner(all_processes);
    if (uint64_t system_page_size = holder_->system_get_page_size(); system_page_size > 0) {
      page_size_ = system_page_size;
    }
    if (page_size_ == 0) {
      page_size_ = 4096;
    }
  }

  debug::Arch arch() const { return arch_; }
  uint64_t page_size() const { return page_size_; }
  std::string system_version() const { return std::string(holder_->system_get_version_string()); }
  uint32_t num_cpus() const { return holder_->system_get_num_cpus(); }
  uint64_t physmem_bytes() const { return holder_->system_get_physmem(); }

  debug_ipc::ProcessTreeRecord GetProcessTree() { return JobRecord(holder_->root_job()); }

  std::vector<uint64_t> GetProcessKoids() { return process_order_; }

  DumpProcess* GetProcess(uint64_t koid) {
    if (auto found = dump_processes_.find(koid); found != dump_processes_.end()) {
      return found->second.get();
    }
    auto process = processes_.find(koid);
    if (process == processes_.end()) {
      return nullptr;
    }
    SharedAspaceOwner shared_owner;
    if (IsSharedAspaceChild(*process->second, shared_owner_)) {
      shared_owner = shared_owner_;
    }
    auto dump_process = std::unique_ptr<DumpProcess>(
        new DumpProcess(std::make_unique<DumpProcess::Impl>(*process->second, shared_owner)));
    auto inserted = dump_processes_.emplace(koid, std::move(dump_process));
    return inserted.first->second.get();
  }

 private:
  void CollectProcesses(zxdump::Job& job) {  // NOLINT(misc-no-recursion)
    if (auto procs = job.processes(); procs.is_ok()) {
      for (auto& [koid, process] : procs->get()) {
        if (processes_.emplace(koid, &process).second) {
          process_order_.push_back(koid);
        }
      }
    }
    if (auto children = job.children(); children.is_ok()) {
      for (auto& [koid, child] : children->get()) {
        CollectProcesses(child);
      }
    }
  }

  debug_ipc::ProcessTreeRecord JobRecord(zxdump::Job& job) {  // NOLINT(misc-no-recursion)
    debug_ipc::ProcessTreeRecord record;
    record.type = debug_ipc::TaskType::kJob;
    record.koid = job.koid();
    record.name = record.koid == 0 ? "<dump>" : ObjectName(job);
    if (auto children = job.children(); children.is_ok()) {
      for (auto& [koid, child] : children->get()) {
        record.children.push_back(JobRecord(child));
      }
    }
    if (auto procs = job.processes(); procs.is_ok()) {
      for (auto& [koid, process] : procs->get()) {
        auto& child = record.children.emplace_back();
        child.type = debug_ipc::TaskType::kProcess;
        child.koid = koid;
        child.name = ObjectName(process);
      }
    }
    return record;
  }

  std::unique_ptr<zxdump::TaskHolder> holder_;
  debug::Arch arch_ = debug::Arch::kUnknown;
  uint64_t page_size_ = 0;

  // Raw pointers into |holder_|, which owns the processes.
  std::map<uint64_t, zxdump::Process*> processes_;
  std::vector<uint64_t> process_order_;
  SharedAspaceOwner shared_owner_;
  std::map<uint64_t, std::unique_ptr<DumpProcess>> dump_processes_;
};

Dump::Dump(std::unique_ptr<Impl> impl) : impl_(std::move(impl)) {}
Dump::~Dump() = default;

debug::Arch Dump::arch() const { return impl_->arch(); }
uint64_t Dump::page_size() const { return impl_->page_size(); }
std::string Dump::system_version() const { return impl_->system_version(); }
uint32_t Dump::num_cpus() const { return impl_->num_cpus(); }
uint64_t Dump::physmem_bytes() const { return impl_->physmem_bytes(); }
debug_ipc::ProcessTreeRecord Dump::GetProcessTree() { return impl_->GetProcessTree(); }
std::vector<uint64_t> Dump::GetProcessKoids() { return impl_->GetProcessKoids(); }
DumpProcess* Dump::GetProcess(uint64_t koid) { return impl_->GetProcess(koid); }

ErrOr<std::unique_ptr<Dump>> OpenDump(const std::string& path) {
  auto fd_or = PrepareDump(path);
  if (fd_or.has_error()) {
    return fd_or.err();
  }

  auto holder = std::make_unique<zxdump::TaskHolder>();
  if (auto result = holder->Insert(fd_or.take_value()); result.is_error()) {
    return Err("Could not read the dump " + path + ": " + ErrorString(result.error_value()));
  }

  auto impl = std::make_unique<Dump::Impl>(std::move(holder));
  if (impl->GetProcessKoids().empty()) {
    return Err("The dump " + path + " holds no processes.");
  }
  return std::unique_ptr<Dump>(new Dump(std::move(impl)));
}

std::optional<uint64_t> DefaultAttachKoid(const debug_ipc::ProcessTreeRecord& tree) {
  if (tree.type != debug_ipc::TaskType::kJob || tree.koid != 0 || tree.children.size() != 1) {
    return std::nullopt;
  }
  const debug_ipc::ProcessTreeRecord& only = tree.children[0];
  if (only.type != debug_ipc::TaskType::kProcess || only.koid == 0) {
    return std::nullopt;
  }
  return only.koid;
}

}  // namespace zxdb
