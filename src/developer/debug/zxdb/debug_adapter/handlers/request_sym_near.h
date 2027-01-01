// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_NEAR_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_NEAR_H_

#include <lib/fit/function.h>

#include <dap/protocol.h>
#include <dap/session.h>
#include <dap/typeof.h>
#include <dap/types.h>

namespace dap {

struct ZxdbSymNearResponse : public Response {
  integer address = 0;
  optional<string> symbolName;
  optional<string> symbolOffset;
  optional<string> file;
  optional<integer> line;
  optional<integer> column;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbSymNearResponse);

struct ZxdbSymNearRequest : public Request {
  using Response = ZxdbSymNearResponse;
  optional<integer> processId;
  // Address expression, for example "0x1234", "main", or "$reg(pc)". Numeric literals are parsed
  // with the zxdb expression rules, the same as the console sym-near verb.
  string expression;
  optional<integer> frameId;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbSymNearRequest);

}  // namespace dap

namespace zxdb {

class DebugAdapterContext;

void OnRequestZxdbSymNear(
    DebugAdapterContext* ctx, const dap::ZxdbSymNearRequest& req,
    fit::function<void(dap::ResponseOrError<dap::ZxdbSymNearResponse>)> callback);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_NEAR_H_
