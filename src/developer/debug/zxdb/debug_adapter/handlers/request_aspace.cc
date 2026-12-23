// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_aspace.h"

#include <cstdint>
#include <optional>
#include <utility>
#include <vector>

#include <dap/types.h>
#include <safemath/checked_math.h>

#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/platform.h"
#include "src/developer/debug/zxdb/client/arch_info.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/debug_adapter/context.h"

namespace dap {

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbAddressRegion, "", DAP_FIELD(name, "name"),
                              DAP_FIELD(base, "base"), DAP_FIELD(size, "size"),
                              DAP_FIELD(depth, "depth"), DAP_FIELD(mmuFlags, "mmuFlags"),
                              DAP_FIELD(vmoKoid, "vmoKoid"), DAP_FIELD(vmoOffset, "vmoOffset"),
                              DAP_FIELD(committedPages, "committedPages"),
                              DAP_FIELD(committedBytes, "committedBytes"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbAspaceResponse, "", DAP_FIELD(regions, "regions"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbAspaceRequest, "zxdb.Aspace", DAP_FIELD(processId, "processId"),
                              DAP_FIELD(address, "address"))

}  // namespace dap

namespace zxdb {

namespace {

dap::ZxdbAddressRegion RegionToInfo(const debug_ipc::AddressRegion& region, uint64_t page_size,
                                    bool has_shared) {
  dap::ZxdbAddressRegion info;
  info.name = region.name;
  info.base = static_cast<int64_t>(region.base);
  info.size = static_cast<int64_t>(region.size);
  info.depth = static_cast<int64_t>(region.depth);
  info.mmuFlags = FormatRegionMmuFlags(region, has_shared);
  info.vmoKoid = static_cast<int64_t>(region.vmo_koid);
  info.vmoOffset = static_cast<int64_t>(region.vmo_offset);
  info.committedPages = static_cast<int64_t>(GetRegionCommittedPages(region, page_size));
  info.committedBytes = static_cast<int64_t>(region.committed_bytes);
  return info;
}

}  // namespace

void OnRequestZxdbAspace(
    DebugAdapterContext* ctx, const dap::ZxdbAspaceRequest& req,
    fit::function<void(dap::ResponseOrError<dap::ZxdbAspaceResponse>)> callback) {
  if (req.processId <= 0) {
    callback(dap::Error("PID must be positive"));
    return;
  }

  if (req.address && *req.address < 0) {
    callback(dap::Error("Address must be non-negative"));
    return;
  }

  uint64_t pid = static_cast<uint64_t>(req.processId);
  Process* process = ctx->session()->system().ProcessFromKoid(pid);
  if (!process) {
    callback(dap::Error("Process not found"));
    return;
  }

  std::optional<uint64_t> filter_address;
  if (req.address) {
    filter_address = static_cast<uint64_t>(*req.address);
  }
  process->GetAspace(
      filter_address.value_or(0),
      [weak_ctx = ctx->GetWeakPtr(), filter_address, cb = std::move(callback)](
          const Err& err, const std::vector<debug_ipc::AddressRegion>& map) mutable {
        if (!weak_ctx) {
          return;
        }
        if (err.has_error()) {
          cb(dap::Error(err.msg()));
          return;
        }

        const uint64_t page_size = weak_ctx->session()->arch_info().page_size();
        const bool has_shared = weak_ctx->session()->platform() == debug::Platform::kLinux;

        dap::ZxdbAspaceResponse response = {};
        for (const auto& region : map) {
          // `Process::GetAspace` treats `0` as unfiltered and returns all regions. Re-filter here
          // to deliberately distinguish an omitted address from an explicit `0` and enforce
          // half-open `[base, base + size)` bounds.
          // TODO(https://fxbug.dev/599966608): Align the `aspace` console verb with this behavior.
          if (filter_address) {
            uint64_t region_end = 0;
            const bool has_end =
                safemath::CheckAdd(region.base, region.size).AssignIfValid(&region_end);
            if (*filter_address < region.base || (has_end && *filter_address >= region_end)) {
              continue;
            }
          }
          response.regions.push_back(RegionToInfo(region, page_size, has_shared));
        }
        cb(std::move(response));
      });
}

}  // namespace zxdb
