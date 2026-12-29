// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_ASPACE_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_ASPACE_H_

#include <lib/fit/function.h>

#include <dap/protocol.h>
#include <dap/session.h>
#include <dap/typeof.h>
#include <dap/types.h>

namespace dap {

struct ZxdbAddressRegion {
  string name;
  integer base = 0;
  integer size = 0;
  integer depth = 0;
  string mmuFlags;
  integer vmoKoid = 0;
  integer vmoOffset = 0;
  integer committedPages = 0;
  integer committedBytes = 0;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbAddressRegion);

struct ZxdbAspaceResponse : public Response {
  array<ZxdbAddressRegion> regions;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbAspaceResponse);

struct ZxdbAspaceRequest : public Request {
  using Response = ZxdbAspaceResponse;
  integer processId = 0;
  optional<integer> address;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbAspaceRequest);

}  // namespace dap

namespace zxdb {

class DebugAdapterContext;

void OnRequestZxdbAspace(
    DebugAdapterContext* ctx, const dap::ZxdbAspaceRequest& req,
    fit::function<void(dap::ResponseOrError<dap::ZxdbAspaceResponse>)> callback);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_ASPACE_H_
