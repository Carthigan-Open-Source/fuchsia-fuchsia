// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_ZXDUMP_LOADER_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_ZXDUMP_LOADER_H_

#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/arch.h"
#include "src/developer/debug/shared/register_info.h"
#include "src/developer/debug/zxdb/common/err_or.h"

namespace zxdb {

// One dumped process. Every call answers from the dump alone. It never uses symbols or local
// ELF files.
class DumpProcess {
 public:
  ~DumpProcess();

  DumpProcess(const DumpProcess&) = delete;
  DumpProcess& operator=(const DumpProcess&) = delete;

  uint64_t koid() const;
  std::string name();

  // Thread records with state kBlocked (kException) for excepted threads and kCoreDump otherwise.
  std::vector<debug_ipc::ThreadRecord> GetThreads();

  ErrOr<std::vector<debug::RegisterValue>> ReadRegisters(
      uint64_t thread_koid, const std::vector<debug::RegisterCategory>& categories);

  // Returns the exception the thread was handling at dump time (with |type| and |exception|
  // populated), if any.
  std::optional<debug_ipc::NotifyException> GetException(uint64_t thread_koid);

  // Modules found in the dump memory, with build IDs.
  std::vector<debug_ipc::Module> GetModules();

  // Valid and invalid blocks for [address, address + size).
  std::vector<debug_ipc::MemoryBlock> ReadMemory(uint64_t address, uint64_t size);

  // Mapping regions. When |address| is not 0, only the regions that hold it.
  std::vector<debug_ipc::AddressRegion> GetAddressSpace(uint64_t address);

  // The handle table of the process at dump time (ZX_INFO_HANDLE_TABLE). VMO entries also get
  // the VMO details from ZX_INFO_PROCESS_VMOS when the dump has them. Returns ErrType::kNotFound
  // when the dump has no handle table for the process.
  ErrOr<std::vector<debug_ipc::InfoHandle>> GetHandles();

  // Unwinds the thread from dump memory. When |forced_unwinder| is set, only that unwinder runs.
  ErrOr<std::vector<debug_ipc::StackFrame>> Unwind(
      uint64_t thread_koid, size_t max_depth,
      std::optional<debug_ipc::StackFrame::Trust> forced_unwinder);

 private:
  friend class Dump;
  class Impl;

  explicit DumpProcess(std::unique_ptr<Impl> impl);

  std::unique_ptr<Impl> impl_;
};

// An opened process dump or job archive.
class Dump {
 public:
  ~Dump();

  Dump(const Dump&) = delete;
  Dump& operator=(const Dump&) = delete;

  debug::Arch arch() const;
  uint64_t page_size() const;
  std::string system_version() const;
  uint32_t num_cpus() const;
  uint64_t physmem_bytes() const;

  // The dumped job tree. The root is a job record. Its koid is 0 when the dump holds no single
  // root job, for example for a single process dump.
  debug_ipc::ProcessTreeRecord GetProcessTree();

  // The koids of all dumped processes, in tree order.
  std::vector<uint64_t> GetProcessKoids();

  // Returns null when the dump has no process with this koid.
  DumpProcess* GetProcess(uint64_t koid);

 private:
  friend ErrOr<std::unique_ptr<Dump>> OpenDump(const std::string& path);
  class Impl;

  explicit Dump(std::unique_ptr<Impl> impl);

  std::unique_ptr<Impl> impl_;
};

// Opens a dump file. A zstd-compressed file is decompressed into an unlinked temporary file for
// the lifetime of the returned Dump (see PrepareDump).
ErrOr<std::unique_ptr<Dump>> OpenDump(const std::string& path);

// Returns the process to attach when a dump opens: the only process of a single-process dump.
// A single-process dump has no dumped job, so its tree root is the fake root job (koid 0) with
// exactly one process and no jobs. Returns nullopt for every other tree, for example a job
// archive, where the developer picks processes with "attach".
std::optional<uint64_t> DefaultAttachKoid(const debug_ipc::ProcessTreeRecord& tree);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_ZXDUMP_LOADER_H_
