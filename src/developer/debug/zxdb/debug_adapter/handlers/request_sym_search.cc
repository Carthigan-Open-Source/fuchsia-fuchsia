// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_sym_search.h"

#include <cstdint>
#include <optional>
#include <string>
#include <string_view>
#include <utility>

#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/debug_adapter/context.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"
#include "src/developer/debug/zxdb/symbols/symbol_search.h"

namespace dap {

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbModuleSymbolSearchResults, "",
                              DAP_FIELD(moduleName, "moduleName"),
                              DAP_FIELD(baseAddress, "baseAddress"), DAP_FIELD(matches, "matches"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbSymSearchResponse, "", DAP_FIELD(modules, "modules"),
                              DAP_FIELD(truncated, "truncated"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbSymSearchRequest, "zxdb.SymSearch",
                              DAP_FIELD(processId, "processId"), DAP_FIELD(pattern, "pattern"),
                              DAP_FIELD(all, "all"))

}  // namespace dap

namespace zxdb {

dap::ResponseOrError<dap::ZxdbSymSearchResponse> OnRequestZxdbSymSearch(
    DebugAdapterContext* ctx, const dap::ZxdbSymSearchRequest& req) {
  if (req.processId <= 0) {
    return dap::Error("Process ID must be positive");
  }

  Process* process = ctx->session()->system().ProcessFromKoid(static_cast<uint64_t>(req.processId));
  if (!process) {
    return dap::Error("Process not found");
  }

  std::string_view pattern =
      req.pattern.has_value() ? std::string_view(*req.pattern) : std::string_view();
  ErrOr<ProcessSymbolSearchResult> search_result = SearchSymbols(
      *process->GetSymbols(), pattern,
      req.all.value(false) ? std::nullopt : std::optional<size_t>(kSymSearchDefaultLimit));
  if (search_result.has_error()) {
    return dap::Error(search_result.err().msg());
  }

  dap::ZxdbSymSearchResponse response = {};
  response.modules.reserve(search_result.value().modules.size());
  for (auto& module_result : search_result.value().modules) {
    dap::ZxdbModuleSymbolSearchResults dap_module_result;
    dap_module_result.moduleName = std::move(module_result.module_name);
    dap_module_result.baseAddress = static_cast<int64_t>(module_result.base_address);
    dap_module_result.matches.reserve(module_result.matches.size());
    for (SymbolSearchMatch& match : module_result.matches) {
      dap_module_result.matches.push_back(std::move(match.name));
    }
    response.modules.push_back(std::move(dap_module_result));
  }
  response.truncated = search_result.value().truncated;
  return response;
}

}  // namespace zxdb
