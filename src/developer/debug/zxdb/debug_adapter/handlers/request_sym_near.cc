// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_sym_near.h"

#include <lib/syslog/cpp/macros.h>

#include <cstdint>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "src/developer/debug/zxdb/client/client_eval_context_impl.h"
#include "src/developer/debug/zxdb/client/frame.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/client/thread.h"
#include "src/developer/debug/zxdb/common/address_range.h"
#include "src/developer/debug/zxdb/common/string_util.h"
#include "src/developer/debug/zxdb/debug_adapter/context.h"
#include "src/developer/debug/zxdb/expr/eval_context.h"
#include "src/developer/debug/zxdb/expr/expr.h"
#include "src/developer/debug/zxdb/symbols/elf_symbol.h"
#include "src/developer/debug/zxdb/symbols/function.h"
#include "src/developer/debug/zxdb/symbols/input_location.h"
#include "src/developer/debug/zxdb/symbols/location.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"
#include "src/developer/debug/zxdb/symbols/symbol.h"

namespace dap {

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbSymNearResponse, "", DAP_FIELD(address, "address"),
                              DAP_FIELD(symbolName, "symbolName"),
                              DAP_FIELD(symbolOffset, "symbolOffset"), DAP_FIELD(file, "file"),
                              DAP_FIELD(line, "line"), DAP_FIELD(column, "column"))

DAP_IMPLEMENT_STRUCT_TYPEINFO(ZxdbSymNearRequest, "zxdb.SymNear", DAP_FIELD(processId, "processId"),
                              DAP_FIELD(expression, "expression"), DAP_FIELD(frameId, "frameId"))

}  // namespace dap

namespace zxdb {

namespace {

void PopulateSymbolDetails(const Location& loc, dap::ZxdbSymNearResponse* response) {
  if (loc.symbol()) {
    const Symbol* symbol = loc.symbol().Get();
    const std::string& full_name = symbol->GetFullName();
    if (!full_name.empty()) {
      response->symbolName = full_name;
    }
    if (const Function* func = symbol->As<Function>()) {
      AddressRange func_range = func->GetFullRange(loc.symbol_context());
      if (func_range.InRange(loc.address())) {
        response->symbolOffset = to_hex_string(loc.address() - func_range.begin());
      }
    } else if (const ElfSymbol* elf_symbol = symbol->As<ElfSymbol>()) {
      uint64_t sym_addr = loc.symbol_context().RelativeToAbsolute(elf_symbol->relative_address());
      if (loc.address() >= sym_addr) {
        response->symbolOffset = to_hex_string(loc.address() - sym_addr);
      }
    }
  }

  if (loc.file_line().is_valid()) {
    response->file = loc.file_line().file();
    response->line = static_cast<dap::integer>(loc.file_line().line());
    if (loc.column() > 0) {
      response->column = static_cast<dap::integer>(loc.column());
    }
  }
}

dap::ZxdbSymNearResponse BuildSymNearResponse(Process* process, uint64_t resolved_address) {
  const ProcessSymbols* symbols = process->GetSymbols();
  Location loc(Location::State::kSymbolized, resolved_address);
  if (symbols) {
    std::vector<Location> locations =
        symbols->ResolveInputLocation(InputLocation(resolved_address));
    FX_DCHECK(locations.size() == 1u);
    if (!locations.empty()) {
      loc = std::move(locations[0]);
    }
  }

  dap::ZxdbSymNearResponse response;
  response.address = static_cast<int64_t>(loc.address());
  PopulateSymbolDetails(loc, &response);
  return response;
}

}  // namespace

void OnRequestZxdbSymNear(
    DebugAdapterContext* ctx, const dap::ZxdbSymNearRequest& req,
    fit::function<void(dap::ResponseOrError<dap::ZxdbSymNearResponse>)> callback) {
  if (req.processId.has_value() == req.frameId.has_value()) {
    callback(dap::Error("Specify exactly one of processId or frameId"));
    return;
  }
  if (req.expression.find_first_not_of(" \t\n\r") == std::string::npos) {
    callback(dap::Error("Address expression is required"));
    return;
  }

  Process* process = nullptr;
  fxl::RefPtr<EvalContext> eval_context;
  if (req.frameId.has_value()) {
    // Frame scope allows locals and registers, so the thread must be stopped.
    Frame* frame = ctx->FrameforId(*req.frameId);
    if (!frame) {
      callback(dap::Error("Invalid frame ID"));
      return;
    }
    Thread* thread = frame->GetThread();
    if (Err err = DebugAdapterContext::CheckStoppedThread(thread); err.has_error()) {
      callback(dap::Error(err.msg()));
      return;
    }
    process = thread->GetProcess();
    eval_context = frame->GetEvalContext();
  } else {
    // Process scope allows numbers and global symbols. No thread needs to be stopped.
    process = ctx->session()->system().ProcessFromKoid(static_cast<uint64_t>(*req.processId));
    if (!process) {
      callback(dap::Error("Process not found"));
      return;
    }
    eval_context = fxl::MakeRefCounted<ClientEvalContextImpl>(process->GetTarget(), std::nullopt);
  }

  EvalExpression(req.expression, eval_context, /*follow_references=*/true,
                 [weak_ctx = ctx->GetWeakPtr(), weak_process = process->GetWeakPtr(), eval_context,
                  cb = std::move(callback)](ErrOrValue value) mutable {
                   if (!weak_ctx) {
                     return;
                   }
                   if (!weak_process) {
                     cb(dap::Error("Process not found"));
                     return;
                   }
                   if (value.has_error()) {
                     cb(dap::Error(value.err().msg()));
                     return;
                   }
                   if (!value.value().type()) {
                     cb(dap::Error("Expression did not produce a value."));
                     return;
                   }

                   uint64_t resolved_address = 0;
                   std::optional<uint32_t> size;
                   Err err =
                       ValueToAddressAndSize(eval_context, value.value(), &resolved_address, &size);
                   if (err.has_error()) {
                     cb(dap::Error(err.msg()));
                     return;
                   }

                   cb(BuildSymNearResponse(weak_process.get(), resolved_address));
                 });
}

}  // namespace zxdb
