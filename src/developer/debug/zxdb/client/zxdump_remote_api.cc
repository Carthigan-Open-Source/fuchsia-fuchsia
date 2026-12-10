// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/zxdump_remote_api.h"

#include <algorithm>
#include <optional>
#include <utility>
#include <vector>

#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/shared/message_loop.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/client/zxdump_loader.h"
#include "src/developer/debug/zxdb/common/err.h"
#include "src/developer/debug/zxdb/symbols/build_id_index.h"
#include "src/developer/debug/zxdb/symbols/system_symbols.h"

namespace zxdb {

namespace {

Err ErrNoLive() {
  return Err(ErrType::kNoConnection, "This operation needs a live target. A dump file is open.");
}

Err ErrNoDump() { return Err("No dump file is open."); }

// The number of frames in thread records outside ThreadStatus. Like the debug_agent, send the top
// frames so that a stopped thread always has a current frame.
constexpr size_t kMinimalFrames = 2;

// Returns the records of the threads of |process| with their top frames.
std::vector<debug_ipc::ThreadRecord> ThreadsWithTopFrames(DumpProcess* process) {
  std::vector<debug_ipc::ThreadRecord> threads = process->GetThreads();
  for (debug_ipc::ThreadRecord& thread : threads) {
    auto frames = process->Unwind(thread.id.thread, kMinimalFrames, std::nullopt);
    if (frames.ok()) {
      thread.stack_amount = debug_ipc::ThreadRecord::StackAmount::kMinimal;
      thread.frames = frames.take_value();
    }
  }
  return threads;
}

template <typename ReplyType>
void Reply(fit::callback<void(const Err&, ReplyType)> cb, const Err& err, ReplyType reply) {
  debug::MessageLoop::Current()->PostTask(
      FROM_HERE,
      [cb = std::move(cb), err, reply = std::move(reply)] mutable { cb(err, std::move(reply)); });
}

template <typename ReplyType>
void Succeed(fit::callback<void(const Err&, ReplyType)> cb, ReplyType reply) {
  Reply(std::move(cb), Err(), std::move(reply));
}

template <typename ReplyType>
void Fail(fit::callback<void(const Err&, ReplyType)> cb, const Err& err) {
  Reply(std::move(cb), err, ReplyType());
}

// Returns true when |dump| is open. Otherwise replies to |cb| with an error and returns false.
template <typename ReplyType>
bool RequireDump(const Dump* dump, fit::callback<void(const Err&, ReplyType)>& cb) {
  if (dump) {
    return true;
  }
  Fail(std::move(cb), ErrNoDump());
  return false;
}

// Returns the record of the thread |thread_koid| of |process|, or nullopt when there is none.
std::optional<debug_ipc::ThreadRecord> FindThreadRecord(DumpProcess* process,
                                                        uint64_t thread_koid) {
  for (debug_ipc::ThreadRecord& thread : process->GetThreads()) {
    if (thread.id.thread == thread_koid) {
      return std::move(thread);
    }
  }
  return std::nullopt;
}

}  // namespace

ZxdumpRemoteAPI::ZxdumpRemoteAPI(Session* session) : session_(session) {
  session_->AddDownloadObserver(this);
}

ZxdumpRemoteAPI::~ZxdumpRemoteAPI() { session_->RemoveDownloadObserver(this); }

void ZxdumpRemoteAPI::OnDownloadsStopped(size_t num_succeeded, size_t num_failed) {
  if (!dump_) {
    return;
  }
  std::set<uint64_t> koids = attached_;
  for (const auto& [koid, _] : module_regions_) {
    koids.insert(koid);
  }
  module_regions_.clear();
  module_files_.clear();
  for (uint64_t koid : koids) {
    if (DumpProcess* process = GetProcess(koid)) {
      CollectModuleRegions(koid, process);
    }
  }
}

Err ZxdumpRemoteAPI::Open(const std::string& path) {
  if (dump_) {
    return Err("Dump already open.");
  }
  auto result = OpenDump(path);
  if (result.has_error()) {
    return result.err();
  }
  dump_ = result.take_value();
  module_regions_.clear();
  module_files_.clear();
  return Err();
}

std::optional<uint64_t> ZxdumpRemoteAPI::DefaultAttachKoid() const {
  if (!dump_) {
    return std::nullopt;
  }
  return ::zxdb::DefaultAttachKoid(dump_->GetProcessTree());
}

DumpProcess* ZxdumpRemoteAPI::GetProcess(uint64_t koid) {
  if (!dump_ || koid == 0) {
    return nullptr;
  }
  return dump_->GetProcess(koid);
}

const MemoryRegionList& ZxdumpRemoteAPI::GetModuleRegions(uint64_t koid, DumpProcess* process) {
  if (auto found = module_regions_.find(koid); found != module_regions_.end()) {
    return found->second;
  }
  return CollectModuleRegions(koid, process);
}

const MemoryRegionList& ZxdumpRemoteAPI::CollectModuleRegions(uint64_t koid, DumpProcess* process) {
  MemoryRegionList regions;
  BuildIDIndex& build_id_index = session_->system().GetSymbols()->build_id_index();
  for (const debug_ipc::Module& mod : process->GetModules()) {
    auto entry = build_id_index.EntryForBuildID(mod.build_id);
    AppendReadOnlyModuleRegions(mod.base, entry.binary, &regions, &module_files_);
  }
  std::ranges::sort(regions);

  MemoryRegionList& stored = module_regions_[koid];
  stored.clear();
  uint64_t last_end = 0;
  for (auto& [start, end, mem] : regions) {
    uint64_t clamped_start = std::max(start, last_end);
    if (clamped_start < end) {
      stored.emplace_back(clamped_start, end, std::move(mem));
      last_end = end;
    }
  }
  return stored;
}

void ZxdumpRemoteAPI::Hello(const debug_ipc::HelloRequest& request,
                            fit::callback<void(const Err&, debug_ipc::HelloReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::HelloReply reply;
  reply.version = debug_ipc::kCurrentProtocolVersion;
  reply.arch = dump_->arch();
  reply.page_size = dump_->page_size();
  reply.platform = debug::Platform::kFuchsia;
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::Status(const debug_ipc::StatusRequest& request,
                             fit::callback<void(const Err&, debug_ipc::StatusReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  // Session attaches processes explicitly after it opens a dump, so there are no previously
  // connected processes to report.
  Succeed(std::move(cb), debug_ipc::StatusReply());
}

void ZxdumpRemoteAPI::ProcessTree(const debug_ipc::ProcessTreeRequest& request,
                                  fit::callback<void(const Err&, debug_ipc::ProcessTreeReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  Succeed(std::move(cb), debug_ipc::ProcessTreeReply{.root = dump_->GetProcessTree()});
}

void ZxdumpRemoteAPI::Attach(const debug_ipc::AttachRequest& request,
                             fit::callback<void(const Err&, debug_ipc::AttachReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }

  debug_ipc::AttachReply reply;
  reply.koid = request.koid;

  DumpProcess* process = GetProcess(request.koid);
  if (!process) {
    reply.status =
        debug::Status(debug::Status::kNotFound,
                      "Process " + std::to_string(request.koid) + " is not in this dump.");
    Succeed(std::move(cb), reply);
    return;
  }
  if (attached_.contains(request.koid)) {
    reply.status =
        debug::Status(debug::Status::kAlreadyExists,
                      "Process " + std::to_string(request.koid) + " is already attached.");
    Succeed(std::move(cb), reply);
    return;
  }

  attached_.insert(request.koid);
  reply.name = process->name();

  // Like MinidumpRemoteAPI, send the thread, module, and exception notifications after the reply
  // so the client has created the process object.
  std::vector<debug_ipc::NotifyThreadStarting> thread_notifications;
  std::vector<debug_ipc::NotifyException> exception_notifications;
  for (const debug_ipc::ThreadRecord& thread : ThreadsWithTopFrames(process)) {
    thread_notifications.push_back(debug_ipc::NotifyThreadStarting{.record = thread});
    if (auto notification = process->GetException(thread.id.thread)) {
      notification->thread = thread;
      exception_notifications.push_back(std::move(*notification));
    }
  }
  debug_ipc::NotifyModules modules_notification{
      .process_koid = request.koid,
      .modules = process->GetModules(),
  };

  fit::callback<void(const Err&, debug_ipc::AttachReply)> notify_after =
      [cb = std::move(cb), session = session_->GetWeakPtr(),
       thread_notifications = std::move(thread_notifications),
       modules_notification = std::move(modules_notification),
       exception_notifications = std::move(exception_notifications)](
          const Err& err, debug_ipc::AttachReply reply) mutable {
        cb(err, std::move(reply));
        // Session asserts on exceptions for unknown threads. Only notify when the reply created
        // the process, which is the case for attaches through Target.
        if (!session || !session->system().ProcessFromKoid(modules_notification.process_koid)) {
          return;
        }
        for (const auto& notification : thread_notifications) {
          session->DispatchNotifyThreadStarting(notification);
        }
        session->DispatchNotifyModules(modules_notification);
        for (const auto& notification : exception_notifications) {
          session->DispatchNotifyException(notification);
        }
      };
  Succeed(std::move(notify_after), reply);
}

void ZxdumpRemoteAPI::Detach(const debug_ipc::DetachRequest& request,
                             fit::callback<void(const Err&, debug_ipc::DetachReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::DetachReply reply;
  module_regions_.erase(request.koid);
  if (attached_.erase(request.koid) == 0) {
    reply.status = debug::Status(debug::Status::kNotFound,
                                 "Process " + std::to_string(request.koid) + " is not attached.");
  }
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::Threads(const debug_ipc::ThreadsRequest& request,
                              fit::callback<void(const Err&, debug_ipc::ThreadsReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::ThreadsReply reply;
  if (DumpProcess* process = GetProcess(request.process_koid)) {
    reply.threads = ThreadsWithTopFrames(process);
  }
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::ReadRegisters(
    const debug_ipc::ReadRegistersRequest& request,
    fit::callback<void(const Err&, debug_ipc::ReadRegistersReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::ReadRegistersReply reply;
  DumpProcess* process = GetProcess(request.id.process);
  if (!process) {
    Succeed(std::move(cb), reply);
    return;
  }
  auto regs = process->ReadRegisters(request.id.thread, request.categories);
  if (regs.has_error()) {
    Fail(std::move(cb), regs.err());
    return;
  }
  reply.registers = regs.take_value();
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::ReadMemory(const debug_ipc::ReadMemoryRequest& request,
                                 fit::callback<void(const Err&, debug_ipc::ReadMemoryReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::ReadMemoryReply reply;
  if (DumpProcess* process = GetProcess(request.process_koid)) {
    std::vector<debug_ipc::MemoryBlock> dump_blocks =
        process->ReadMemory(request.address, request.size);
    const MemoryRegionList& module_regions = GetModuleRegions(request.process_koid, process);
    for (debug_ipc::MemoryBlock& block : dump_blocks) {
      if (block.valid || block.size == 0 || module_regions.empty()) {
        reply.blocks.push_back(std::move(block));
        continue;
      }
      for (debug_ipc::MemoryBlock& filled :
           ReadMemoryRegions(module_regions, block.address, block.size)) {
        reply.blocks.push_back(std::move(filled));
      }
    }
  } else if (request.size > 0) {
    auto& block = reply.blocks.emplace_back();
    block.address = request.address;
    block.size = request.size;
    block.valid = false;
  }
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::Modules(const debug_ipc::ModulesRequest& request,
                              fit::callback<void(const Err&, debug_ipc::ModulesReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::ModulesReply reply;
  if (DumpProcess* process = GetProcess(request.process_koid)) {
    reply.modules = process->GetModules();
  }
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::ThreadStatus(
    const debug_ipc::ThreadStatusRequest& request,
    fit::callback<void(const Err&, debug_ipc::ThreadStatusReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::ThreadStatusReply reply;
  DumpProcess* process = GetProcess(request.id.process);
  if (!process) {
    Succeed(std::move(cb), reply);
    return;
  }
  std::optional<debug_ipc::ThreadRecord> record = FindThreadRecord(process, request.id.thread);
  if (!record) {
    Succeed(std::move(cb), reply);
    return;
  }
  reply.record = std::move(*record);

  // Deliberately unwind from dump memory alone to keep DumpProcess decoupled from BuildIDIndex.
  // Normal backtraces run host-side through RemoteUnwinder (using BuildIDIndex local ELFs and
  // ReadMemory), so adding local ELF lookup here would not provide any more information. Because
  // zxdump is unlikely to include read-only unwind data such as .eh_frame, callers should not fall
  // back here on host unwinding errors (which may lose deeper frames). Callers can reconsider
  // falling back if zxdump ever starts preserving those sections. This path is only for explicit
  // remote unwinding (e.g. `bt -r`).
  auto frames = process->Unwind(request.id.thread, kMaxFrames, request.forced_unwinder);
  if (frames.has_error()) {
    Fail(std::move(cb), frames.err());
    return;
  }
  reply.record.stack_amount = debug_ipc::ThreadRecord::StackAmount::kFull;
  reply.record.frames = frames.take_value();
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::AddressSpace(
    const debug_ipc::AddressSpaceRequest& request,
    fit::callback<void(const Err&, debug_ipc::AddressSpaceReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::AddressSpaceReply reply;
  if (DumpProcess* process = GetProcess(request.process_koid)) {
    reply.map = process->GetAddressSpace(request.address);
  }
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::SysInfo(const debug_ipc::SysInfoRequest& request,
                              fit::callback<void(const Err&, debug_ipc::SysInfoReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::SysInfoReply reply;
  reply.version = dump_->system_version();
  reply.num_cpus = dump_->num_cpus();
  reply.memory_mb = static_cast<uint32_t>(dump_->physmem_bytes() / (uint64_t{1024} * 1024));
  reply.hw_breakpoint_count = 0;
  reply.hw_watchpoint_count = 0;
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::LoadInfoHandleTable(
    const debug_ipc::LoadInfoHandleTableRequest& request,
    fit::callback<void(const Err&, debug_ipc::LoadInfoHandleTableReply)> cb) {
  if (!RequireDump(dump_.get(), cb)) {
    return;
  }
  debug_ipc::LoadInfoHandleTableReply reply;
  DumpProcess* process = GetProcess(request.process_koid);
  if (!process) {
    reply.status =
        debug::Status(debug::Status::kNotFound,
                      "The dump has no process " + std::to_string(request.process_koid) + ".");
    Succeed(std::move(cb), reply);
    return;
  }
  // The loader reads the ZX_INFO_HANDLE_TABLE note. A process without the note (for example a
  // process that the collector did not fully dump) gives an error status that names the note.
  auto handles = process->GetHandles();
  if (handles.has_error()) {
    debug::Status::Type status_type = handles.err().type() == ErrType::kNotFound
                                          ? debug::Status::kNotFound
                                          : debug::Status::kNotSupported;
    reply.status = debug::Status(status_type, handles.err().msg());
  } else {
    reply.handles = handles.take_value();
  }
  Succeed(std::move(cb), reply);
}

void ZxdumpRemoteAPI::AddOrChangeBreakpoint(
    const debug_ipc::AddOrChangeBreakpointRequest& request,
    fit::callback<void(const Err&, debug_ipc::AddOrChangeBreakpointReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::RemoveBreakpoint(
    const debug_ipc::RemoveBreakpointRequest& request,
    fit::callback<void(const Err&, debug_ipc::RemoveBreakpointReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::UpdateFilter(
    const debug_ipc::UpdateFilterRequest& request,
    fit::callback<void(const Err&, debug_ipc::UpdateFilterReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::UpdateGlobalSettings(
    const debug_ipc::UpdateGlobalSettingsRequest& request,
    fit::callback<void(const Err&, debug_ipc::UpdateGlobalSettingsReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::Kill(const debug_ipc::KillRequest& request,
                           fit::callback<void(const Err&, debug_ipc::KillReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::RunBinary(const debug_ipc::RunBinaryRequest& request,
                                fit::callback<void(const Err&, debug_ipc::RunBinaryReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::RunComponent(
    const debug_ipc::RunComponentRequest& request,
    fit::callback<void(const Err&, debug_ipc::RunComponentReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::RunTest(const debug_ipc::RunTestRequest& request,
                              fit::callback<void(const Err&, debug_ipc::RunTestReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::Pause(const debug_ipc::PauseRequest& request,
                            fit::callback<void(const Err&, debug_ipc::PauseReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::Resume(const debug_ipc::ResumeRequest& request,
                             fit::callback<void(const Err&, debug_ipc::ResumeReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::WriteMemory(const debug_ipc::WriteMemoryRequest& request,
                                  fit::callback<void(const Err&, debug_ipc::WriteMemoryReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::WriteRegisters(
    const debug_ipc::WriteRegistersRequest& request,
    fit::callback<void(const Err&, debug_ipc::WriteRegistersReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

void ZxdumpRemoteAPI::SaveMinidump(
    const debug_ipc::SaveMinidumpRequest& request,
    fit::callback<void(const Err&, debug_ipc::SaveMinidumpReply)> cb) {
  Fail(std::move(cb), ErrNoLive());
}

}  // namespace zxdb
