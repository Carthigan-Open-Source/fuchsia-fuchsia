// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_SEARCH_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_SEARCH_H_

#include <cstddef>

#include <dap/protocol.h>
#include <dap/session.h>
#include <dap/typeof.h>
#include <dap/types.h>

namespace dap {

struct ZxdbModuleSymbolSearchResults {
  string moduleName;
  integer baseAddress = 0;
  array<string> matches;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbModuleSymbolSearchResults);

struct ZxdbSymSearchResponse : public Response {
  array<ZxdbModuleSymbolSearchResults> modules;
  boolean truncated = false;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbSymSearchResponse);

struct ZxdbSymSearchRequest : public Request {
  using Response = ZxdbSymSearchResponse;
  integer processId = 0;
  optional<string> pattern;
  optional<boolean> all;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbSymSearchRequest);

}  // namespace dap

namespace zxdb {

class DebugAdapterContext;

// Maximum number of matches returned unless the request sets `all`.
inline constexpr size_t kSymSearchDefaultLimit = 200;

dap::ResponseOrError<dap::ZxdbSymSearchResponse> OnRequestZxdbSymSearch(
    DebugAdapterContext* ctx, const dap::ZxdbSymSearchRequest& req);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_SEARCH_H_
