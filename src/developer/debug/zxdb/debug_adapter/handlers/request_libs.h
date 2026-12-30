// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_LIBS_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_LIBS_H_

#include <lib/fit/function.h>

#include <dap/protocol.h>
#include <dap/session.h>
#include <dap/typeof.h>
#include <dap/types.h>

namespace dap {

struct ZxdbModuleInfo {
  integer loadAddress = 0;
  string name;
  string buildId;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbModuleInfo);

struct ZxdbLibsResponse : public Response {
  array<ZxdbModuleInfo> modules;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbLibsResponse);

struct ZxdbLibsRequest : public Request {
  using Response = ZxdbLibsResponse;
  integer processId = 0;
  optional<boolean> reload;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbLibsRequest);

}  // namespace dap

namespace zxdb {

class DebugAdapterContext;

void OnRequestZxdbLibs(DebugAdapterContext* ctx, const dap::ZxdbLibsRequest& req,
                       fit::function<void(dap::ResponseOrError<dap::ZxdbLibsResponse>)> callback);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_LIBS_H_
