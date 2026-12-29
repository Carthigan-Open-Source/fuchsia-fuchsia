// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_libs.h"

#include <algorithm>
#include <cstdint>
#include <utility>
#include <vector>

#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/debug_adapter/context.h"

namespace dap {

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbModuleInfo, "", DAP_FIELD(loadAddress, "loadAddress"),
                              DAP_FIELD(name, "name"), DAP_FIELD(buildId, "buildId"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbLibsResponse, "", DAP_FIELD(modules, "modules"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbLibsRequest, "zxdb.Libs", DAP_FIELD(processId, "processId"),
                              DAP_FIELD(reload, "reload"))

}  // namespace dap

namespace zxdb {

void OnRequestZxdbLibs(DebugAdapterContext* ctx, const dap::ZxdbLibsRequest& req,
                       fit::function<void(dap::ResponseOrError<dap::ZxdbLibsResponse>)> callback) {
  if (req.processId <= 0) {
    callback(dap::Error("Process ID must be positive"));
    return;
  }

  Process* process = ctx->session()->system().ProcessFromKoid(static_cast<uint64_t>(req.processId));
  if (!process) {
    callback(dap::Error("Process not found"));
    return;
  }

  bool force_reload = req.reload.value(false);
  process->GetModules(
      force_reload,
      [weak_ctx = ctx->GetWeakPtr(), weak_process = process->GetWeakPtr(),
       cb = std::move(callback)](const Err& err, std::vector<debug_ipc::Module> modules) mutable {
        if (!weak_ctx) {
          return;
        }
        if (!weak_process) {
          cb(dap::Error("Process not found"));
          return;
        }
        if (err.has_error()) {
          cb(dap::Error(err.msg()));
          return;
        }

        std::ranges::sort(modules, {}, &debug_ipc::Module::base);

        dap::ZxdbLibsResponse response;
        response.modules.reserve(modules.size());
        for (auto& mod : modules) {
          dap::ZxdbModuleInfo info;
          info.loadAddress = static_cast<int64_t>(mod.base);
          info.name = std::move(mod.name);
          info.buildId = std::move(mod.build_id);
          response.modules.push_back(std::move(info));
        }
        cb(std::move(response));
      });
}

}  // namespace zxdb
