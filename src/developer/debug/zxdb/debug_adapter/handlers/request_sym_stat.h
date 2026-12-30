// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_STAT_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_STAT_H_

#include <dap/protocol.h>
#include <dap/session.h>
#include <dap/typeof.h>
#include <dap/types.h>

namespace dap {

struct ZxdbSymbolIndexStatus {
  string sourcePath;
  integer filesIndexed = 0;
  boolean isFolder = false;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbSymbolIndexStatus);

struct ZxdbModuleSymbolStatus {
  string name;
  integer base = 0;
  string buildId;
  boolean isDownloading = false;
  boolean symbolsLoaded = false;
  string symbolFile;
  integer filesIndexed = 0;
  integer functionsIndexed = 0;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbModuleSymbolStatus);

struct ZxdbSymStatResponse : public Response {
  array<ZxdbSymbolIndexStatus> indexStatus;
  array<ZxdbModuleSymbolStatus> modules;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbSymStatResponse);

struct ZxdbSymStatRequest : public Request {
  using Response = ZxdbSymStatResponse;
  optional<integer> processId;
};

DAP_DECLARE_STRUCT_TYPEINFO(ZxdbSymStatRequest);

}  // namespace dap

namespace zxdb {

class DebugAdapterContext;

dap::ResponseOrError<dap::ZxdbSymStatResponse> OnRequestZxdbSymStat(
    DebugAdapterContext* ctx, const dap::ZxdbSymStatRequest& req);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_HANDLERS_REQUEST_SYM_STAT_H_
