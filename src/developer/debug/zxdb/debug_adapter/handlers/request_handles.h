// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_HANDLES_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_HANDLES_H_

#include <lib/fit/function.h>

#include <dap/protocol.h>
#include <dap/session.h>
#include <dap/typeof.h>
#include <dap/types.h>

namespace dap {

struct ZxdbHandleVmoInfo {
  string name;
  integer sizeBytes = 0;
  integer parentKoid = 0;
  integer numChildren = 0;
  integer numMappings = 0;
  integer shareCount = 0;
  array<string> flags;
  integer committedBytes = 0;
  string cachePolicy;
  integer metadataBytes = 0;
  integer committedChangeEvents = 0;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbHandleVmoInfo);

struct ZxdbHandleInfo {
  integer handleValue = 0;
  string type;
  integer koid = 0;
  integer relatedKoid = 0;
  integer peerOwnerKoid = 0;
  array<string> rights;
  optional<ZxdbHandleVmoInfo> vmo;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbHandleInfo);

struct ZxdbHandlesResponse : public Response {
  array<ZxdbHandleInfo> handles;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbHandlesResponse);

struct ZxdbHandlesRequest : public Request {
  using Response = ZxdbHandlesResponse;
  integer processId = 0;
  optional<integer> handleValue;
  optional<integer> koid;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbHandlesRequest);

}  // namespace dap

namespace zxdb {

class DebugAdapterContext;

void OnRequestZxdbHandles(
    DebugAdapterContext* ctx, const dap::ZxdbHandlesRequest& req,
    fit::function<void(dap::ResponseOrError<dap::ZxdbHandlesResponse>)> callback);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_HANDLES_H_
