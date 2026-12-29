// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_handles.h"

#include <zircon/types.h>

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <iterator>
#include <string>
#include <tuple>
#include <utility>
#include <vector>

#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/handle_info.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/debug_adapter/context.h"

namespace dap {

DAP_IMPLEMENT_STRUCT_TYPEINFO(
    ZxdbHandleVmoInfo, "", DAP_FIELD(name, "name"), DAP_FIELD(sizeBytes, "sizeBytes"),
    DAP_FIELD(parentKoid, "parentKoid"), DAP_FIELD(numChildren, "numChildren"),
    DAP_FIELD(numMappings, "numMappings"), DAP_FIELD(shareCount, "shareCount"),
    DAP_FIELD(flags, "flags"), DAP_FIELD(committedBytes, "committedBytes"),
    DAP_FIELD(cachePolicy, "cachePolicy"), DAP_FIELD(metadataBytes, "metadataBytes"),
    DAP_FIELD(committedChangeEvents, "committedChangeEvents"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbHandleInfo, "", DAP_FIELD(handleValue, "handleValue"),
                              DAP_FIELD(type, "type"), DAP_FIELD(koid, "koid"),
                              DAP_FIELD(relatedKoid, "relatedKoid"),
                              DAP_FIELD(peerOwnerKoid, "peerOwnerKoid"),
                              DAP_FIELD(rights, "rights"), DAP_FIELD(vmo, "vmo"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbHandlesResponse, "", DAP_FIELD(handles, "handles"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbHandlesRequest, "zxdb.Handles", DAP_FIELD(processId, "processId"),
                              DAP_FIELD(handleValue, "handleValue"), DAP_FIELD(koid, "koid"))

}  // namespace dap

namespace zxdb {

namespace {

std::string GetVmoName(const debug_ipc::InfoHandleVmo& vmo) {
  return std::string(vmo.name, strnlen(vmo.name, std::size(vmo.name)));
}

dap::ZxdbHandleVmoInfo VmoInfoToDap(const debug_ipc::InfoHandleVmo& vmo) {
  dap::ZxdbHandleVmoInfo info;
  info.name = GetVmoName(vmo);
  info.sizeBytes = static_cast<int64_t>(vmo.size_bytes);
  info.parentKoid = static_cast<int64_t>(vmo.parent_koid);
  info.numChildren = static_cast<int64_t>(vmo.num_children);
  info.numMappings = static_cast<int64_t>(vmo.num_mappings);
  info.shareCount = static_cast<int64_t>(vmo.share_count);
  info.flags = debug::VmoFlagsToStrings(vmo.flags);
  info.committedBytes = static_cast<int64_t>(vmo.committed_bytes);
  info.cachePolicy = debug::CachePolicyToString(vmo.cache_policy);
  info.metadataBytes = static_cast<int64_t>(vmo.metadata_bytes);
  info.committedChangeEvents = static_cast<int64_t>(vmo.committed_change_events);
  return info;
}

dap::ZxdbHandleInfo InfoHandleToDap(const debug_ipc::InfoHandle& handle) {
  dap::ZxdbHandleInfo info;
  info.handleValue = static_cast<int64_t>(handle.handle_value);
  info.type = debug::HandleTypeToString(handle.type);
  info.koid = static_cast<int64_t>(handle.koid);
  info.relatedKoid = static_cast<int64_t>(handle.related_koid);
  info.peerOwnerKoid = static_cast<int64_t>(handle.peer_owner_koid);
  info.rights = debug::HandleRightsToStrings(handle.rights);
  if (handle.type == ZX_OBJ_TYPE_VMO) {
    info.vmo = VmoInfoToDap(handle.ext.vmo);
  }
  return info;
}

}  // namespace

void OnRequestZxdbHandles(
    DebugAdapterContext* ctx, const dap::ZxdbHandlesRequest& req,
    fit::function<void(dap::ResponseOrError<dap::ZxdbHandlesResponse>)> callback) {
  if (req.processId <= 0) {
    callback(dap::Error("PID must be positive"));
    return;
  }

  if (req.handleValue && req.koid) {
    callback(dap::Error("Cannot specify both handleValue and koid"));
    return;
  }

  if (req.handleValue && *req.handleValue <= 0) {
    callback(dap::Error("Handle value must be positive"));
    return;
  }

  if (req.koid && *req.koid <= 0) {
    callback(dap::Error("KOID must be positive"));
    return;
  }

  Process* process = ctx->session()->system().ProcessFromKoid(static_cast<uint64_t>(req.processId));
  if (!process) {
    callback(dap::Error("Process not found"));
    return;
  }

  process->LoadInfoHandleTable([weak_ctx = ctx->GetWeakPtr(), weak_process = process->GetWeakPtr(),
                                handle_value = req.handleValue, koid = req.koid,
                                cb = std::move(callback)](
                                   ErrOr<std::vector<debug_ipc::InfoHandle>> handles) mutable {
    if (!weak_ctx) {
      return;
    }
    if (!weak_process) {
      cb(dap::Error("Process not found"));
      return;
    }
    if (handles.has_error()) {
      cb(dap::Error(handles.err().msg()));
      return;
    }

    std::vector<debug_ipc::InfoHandle> result;
    if (handle_value || koid) {
      for (const auto& handle : handles.value()) {
        if (handle_value &&
            std::cmp_not_equal(handle.handle_value, static_cast<int64_t>(*handle_value))) {
          continue;
        }
        if (koid && std::cmp_not_equal(handle.koid, static_cast<int64_t>(*koid))) {
          continue;
        }
        result.push_back(handle);
      }
    } else {
      result = handles.take_value();
    }
    std::ranges::sort(result, [](const debug_ipc::InfoHandle& a, const debug_ipc::InfoHandle& b) {
      return std::tie(a.handle_value, a.koid) < std::tie(b.handle_value, b.koid);
    });

    dap::ZxdbHandlesResponse response = {};
    response.handles.reserve(result.size());
    for (const auto& handle : result) {
      response.handles.push_back(InfoHandleToDap(handle));
    }
    cb(std::move(response));
  });
}

}  // namespace zxdb
