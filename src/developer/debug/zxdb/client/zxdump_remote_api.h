// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_ZXDUMP_REMOTE_API_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_ZXDUMP_REMOTE_API_H_

#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string>

#include "src/developer/debug/zxdb/client/download_observer.h"
#include "src/developer/debug/zxdb/client/file_memory_region.h"
#include "src/developer/debug/zxdb/client/remote_api.h"
#include "src/lib/fxl/macros.h"

namespace zxdb {

class Dump;
class DumpProcess;
class Session;

// An implementation of RemoteAPI for Session that reads a Zircon core dump (a zxdump process dump
// or job archive) through zxdump_loader.h. The loader reads the dump without
// using zxdb symbols. When ReadMemory sees an invalid range from the loader (such as pager-backed
// .text and .rodata pages omitted by the collector), this class fills read-only (non-PF_W) PT_LOAD
// segments from the module binaries in BuildIDIndex, like MinidumpMemory. Dump bytes always win
// over file bytes, and writable segments stay invalid.
//
// Requests that need a live target (Pause, Resume, breakpoints, writes, Kill, launches) return an
// error. The console also refuses the verbs that run threads (continue, step, ...) on a dump,
// because the client drops Resume errors. Any process of the dump can be attached by koid.
//
// A request for a process or thread that is not in the dump succeeds with an empty reply (no
// threads, modules, registers, or frames), like MinidumpRemoteAPI. ReadMemory returns one invalid
// block, and Attach, Detach, and LoadInfoHandleTable set a kNotFound status in the reply. Errors
// from the loader for a known process (for example registers of a missing thread) are errors.
// NOLINTNEXTLINE(misc-multiple-inheritance)
class ZxdumpRemoteAPI : public RemoteAPI, public DownloadObserver {
 public:
  // The maximum number of frames that ThreadStatus unwinds.
  static constexpr size_t kMaxFrames = 256;

  explicit ZxdumpRemoteAPI(Session* session);
  ~ZxdumpRemoteAPI() override;

  // Opens the dump file. Compressed dumps are decompressed into an unlinked temporary file.
  Err Open(const std::string& path);

  // The process to attach when the dump opens: the only process of a single-process dump. A job
  // archive has none, and the developer runs "ps" and then "attach <koid>".
  std::optional<uint64_t> DefaultAttachKoid() const;

  // RemoteAPI implementation.
  void Hello(const debug_ipc::HelloRequest& request,
             fit::callback<void(const Err&, debug_ipc::HelloReply)> cb) override;
  void Status(const debug_ipc::StatusRequest& request,
              fit::callback<void(const Err&, debug_ipc::StatusReply)> cb) override;
  void ProcessTree(const debug_ipc::ProcessTreeRequest& request,
                   fit::callback<void(const Err&, debug_ipc::ProcessTreeReply)> cb) override;
  void Attach(const debug_ipc::AttachRequest& request,
              fit::callback<void(const Err&, debug_ipc::AttachReply)> cb) override;
  void Detach(const debug_ipc::DetachRequest& request,
              fit::callback<void(const Err&, debug_ipc::DetachReply)> cb) override;
  void Threads(const debug_ipc::ThreadsRequest& request,
               fit::callback<void(const Err&, debug_ipc::ThreadsReply)> cb) override;
  void ReadRegisters(const debug_ipc::ReadRegistersRequest& request,
                     fit::callback<void(const Err&, debug_ipc::ReadRegistersReply)> cb) override;
  void ReadMemory(const debug_ipc::ReadMemoryRequest& request,
                  fit::callback<void(const Err&, debug_ipc::ReadMemoryReply)> cb) override;
  void Modules(const debug_ipc::ModulesRequest& request,
               fit::callback<void(const Err&, debug_ipc::ModulesReply)> cb) override;
  void ThreadStatus(const debug_ipc::ThreadStatusRequest& request,
                    fit::callback<void(const Err&, debug_ipc::ThreadStatusReply)> cb) override;
  void AddressSpace(const debug_ipc::AddressSpaceRequest& request,
                    fit::callback<void(const Err&, debug_ipc::AddressSpaceReply)> cb) override;
  void SysInfo(const debug_ipc::SysInfoRequest& request,
               fit::callback<void(const Err&, debug_ipc::SysInfoReply)> cb) override;
  void LoadInfoHandleTable(
      const debug_ipc::LoadInfoHandleTableRequest& request,
      fit::callback<void(const Err&, debug_ipc::LoadInfoHandleTableReply)> cb) override;

  // Requests that need a live target. All return an error.
  void AddOrChangeBreakpoint(
      const debug_ipc::AddOrChangeBreakpointRequest& request,
      fit::callback<void(const Err&, debug_ipc::AddOrChangeBreakpointReply)> cb) override;
  void RemoveBreakpoint(
      const debug_ipc::RemoveBreakpointRequest& request,
      fit::callback<void(const Err&, debug_ipc::RemoveBreakpointReply)> cb) override;
  void UpdateFilter(const debug_ipc::UpdateFilterRequest& request,
                    fit::callback<void(const Err&, debug_ipc::UpdateFilterReply)> cb) override;
  void UpdateGlobalSettings(
      const debug_ipc::UpdateGlobalSettingsRequest& request,
      fit::callback<void(const Err&, debug_ipc::UpdateGlobalSettingsReply)> cb) override;
  void Kill(const debug_ipc::KillRequest& request,
            fit::callback<void(const Err&, debug_ipc::KillReply)> cb) override;
  void RunBinary(const debug_ipc::RunBinaryRequest& request,
                 fit::callback<void(const Err&, debug_ipc::RunBinaryReply)> cb) override;
  void RunComponent(const debug_ipc::RunComponentRequest& request,
                    fit::callback<void(const Err&, debug_ipc::RunComponentReply)> cb) override;
  void RunTest(const debug_ipc::RunTestRequest& request,
               fit::callback<void(const Err&, debug_ipc::RunTestReply)> cb) override;
  void Pause(const debug_ipc::PauseRequest& request,
             fit::callback<void(const Err&, debug_ipc::PauseReply)> cb) override;
  void Resume(const debug_ipc::ResumeRequest& request,
              fit::callback<void(const Err&, debug_ipc::ResumeReply)> cb) override;
  void WriteMemory(const debug_ipc::WriteMemoryRequest& request,
                   fit::callback<void(const Err&, debug_ipc::WriteMemoryReply)> cb) override;
  void WriteRegisters(const debug_ipc::WriteRegistersRequest& request,
                      fit::callback<void(const Err&, debug_ipc::WriteRegistersReply)> cb) override;
  void SaveMinidump(const debug_ipc::SaveMinidumpRequest& request,
                    fit::callback<void(const Err&, debug_ipc::SaveMinidumpReply)> cb) override;

  // DownloadObserver implementation.
  void OnDownloadsStopped(size_t num_succeeded, size_t num_failed) override;

 private:
  DumpProcess* GetProcess(uint64_t koid);
  const MemoryRegionList& GetModuleRegions(uint64_t koid, DumpProcess* process);
  const MemoryRegionList& CollectModuleRegions(uint64_t koid, DumpProcess* process);

  Session* session_;
  std::unique_ptr<Dump> dump_;
  std::set<uint64_t> attached_;
  ModuleFileCache module_files_;
  std::map<uint64_t, MemoryRegionList> module_regions_;

  FXL_DISALLOW_COPY_AND_ASSIGN(ZxdumpRemoteAPI);
};

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_ZXDUMP_REMOTE_API_H_
