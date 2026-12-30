// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_sym_stat.h"

#include <cstdint>
#include <utility>
#include <vector>

#include <dap/types.h>

#include "src/developer/debug/zxdb/client/download_manager.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/debug_adapter/context.h"
#include "src/developer/debug/zxdb/symbols/build_id_index.h"
#include "src/developer/debug/zxdb/symbols/module_symbol_status.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"
#include "src/developer/debug/zxdb/symbols/system_symbols.h"

namespace dap {

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbSymbolIndexStatus, "", DAP_FIELD(sourcePath, "sourcePath"),
                              DAP_FIELD(filesIndexed, "filesIndexed"),
                              DAP_FIELD(isFolder, "isFolder"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbModuleSymbolStatus, "", DAP_FIELD(name, "name"),
                              DAP_FIELD(base, "base"), DAP_FIELD(buildId, "buildId"),
                              DAP_FIELD(isDownloading, "isDownloading"),
                              DAP_FIELD(symbolsLoaded, "symbolsLoaded"),
                              DAP_FIELD(symbolFile, "symbolFile"),
                              DAP_FIELD(filesIndexed, "filesIndexed"),
                              DAP_FIELD(functionsIndexed, "functionsIndexed"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbSymStatResponse, "", DAP_FIELD(indexStatus, "indexStatus"),
                              DAP_FIELD(modules, "modules"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbSymStatRequest, "zxdb.SymStat", DAP_FIELD(processId, "processId"))

}  // namespace dap

namespace zxdb {

namespace {

void PopulateIndexStatus(SystemSymbols* system_symbols, dap::ZxdbSymStatResponse* response) {
  system_symbols->build_id_index().ClearCache();
  const BuildIDIndex::StatusList index_status = system_symbols->build_id_index().GetStatus();
  response->indexStatus.reserve(index_status.size());
  for (const auto& [source_path, count] : index_status) {
    dap::ZxdbSymbolIndexStatus status;
    status.sourcePath = source_path;
    if (count == BuildIDIndex::kStatusIsFolder) {
      status.isFolder = true;
      status.filesIndexed = 0;
    } else {
      status.isFolder = false;
      status.filesIndexed = count;
    }
    response->indexStatus.push_back(std::move(status));
  }
}

void PopulateProcessModules(const DownloadManager& download_manager, Process* process,
                            dap::ZxdbSymStatResponse* response) {
  const std::vector<ModuleSymbolStatus> modules = process->GetSymbols()->GetStatus();
  response->modules.reserve(modules.size());
  for (const auto& module : modules) {
    dap::ZxdbModuleSymbolStatus mod_status;
    mod_status.name = module.name;
    mod_status.base = static_cast<int64_t>(module.base);
    mod_status.buildId = module.build_id;
    mod_status.isDownloading = download_manager.HasDownload(module.build_id);
    mod_status.symbolsLoaded = module.symbols_loaded;
    mod_status.symbolFile = module.symbol_file;
    mod_status.filesIndexed = static_cast<int64_t>(module.files_indexed);
    mod_status.functionsIndexed = static_cast<int64_t>(module.functions_indexed);
    response->modules.push_back(std::move(mod_status));
  }
}

}  // namespace

dap::ResponseOrError<dap::ZxdbSymStatResponse> OnRequestZxdbSymStat(
    DebugAdapterContext* ctx, const dap::ZxdbSymStatRequest& req) {
  System& system = ctx->session()->system();
  Process* process = nullptr;
  if (req.processId) {
    if (*req.processId <= 0) {
      return dap::Error("PID must be positive");
    }
    process = system.ProcessFromKoid(static_cast<uint64_t>(*req.processId));
    if (!process) {
      return dap::Error("Process not found");
    }
  }

  dap::ZxdbSymStatResponse response = {};
  SystemSymbols* system_symbols = system.GetSymbols();
  DownloadManager* download_manager = system.GetDownloadManager();
  download_manager->ClearFailedDownloads();
  PopulateIndexStatus(system_symbols, &response);
  if (process) {
    PopulateProcessModules(*download_manager, process, &response);
  }
  return response;
}

}  // namespace zxdb
