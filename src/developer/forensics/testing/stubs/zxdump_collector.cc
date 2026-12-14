// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/testing/stubs/zxdump_collector.h"

#include <lib/syslog/cpp/macros.h>
#include <lib/zx/vmo.h>
#include <zircon/errors.h>
#include <zircon/rights.h>

#include <utility>

namespace forensics::stubs {
namespace {

using fuchsia_debugger_internal::DumpTarget;
using fuchsia_debugger_internal::ZxdumpCollectorCollectResponse;

zx::vmo MakeReadOnlyDumpVmo(const std::string& data) {
  zx::vmo vmo;
  FX_CHECK(zx::vmo::create(data.size(), /*options=*/0, &vmo) == ZX_OK);
  if (!data.empty()) {
    FX_CHECK(vmo.write(data.data(), /*offset=*/0, data.size()) == ZX_OK);
  }
  FX_CHECK(vmo.set_prop_content_size(data.size()) == ZX_OK);

  zx::vmo read_only;
  const zx_rights_t rights = ZX_RIGHTS_BASIC | ZX_RIGHT_READ | ZX_RIGHT_MAP | ZX_RIGHT_GET_PROPERTY;
  FX_CHECK(vmo.duplicate(rights, &read_only) == ZX_OK);
  return read_only;
}

ZxdumpCollectorCollectResponse MakeResponse(const std::optional<std::string>& data) {
  ZxdumpCollectorCollectResponse response;
  if (data.has_value()) {
    response.dump(MakeReadOnlyDumpVmo(*data));
  }
  return response;
}

}  // namespace

void ZxdumpCollector::Collect(CollectRequest& request, CollectCompleter::Sync& completer) {
  ++collect_calls_;
  const std::optional<DumpTarget>& target = request.target();
  last_is_starnix_target_ =
      target.has_value() && target.value().Which() == DumpTarget::Tag::kStarnix;
  const std::optional<fuchsia_debugger_internal::CollectOptions>& options = request.options();
  last_mode_ = options.has_value() ? options.value().mode() : std::nullopt;

  if (hold_completer_) {
    held_completers_.push_back(completer.ToAsync());
    return;
  }

  if (close_on_collect_status_.has_value()) {
    completer.Close(*close_on_collect_status_);
    return;
  }

  if (error_.has_value()) {
    completer.Reply(fit::error(*error_));
    return;
  }

  completer.Reply(fit::ok(MakeResponse(dump_data_)));
}

std::unique_ptr<vfs::Service> ZxdumpCollector::GetService(async_dispatcher_t* dispatcher) {
  return std::make_unique<vfs::Service>([this, dispatcher](zx::channel channel,
                                                           async_dispatcher_t* /*unused*/) {
    ++connections_;
    if (close_on_connect_status_.has_value()) {
      fidl::ServerBindingRef<fuchsia_debugger_internal::ZxdumpCollector> ref = fidl::BindServer(
          dispatcher,
          fidl::ServerEnd<fuchsia_debugger_internal::ZxdumpCollector>(std::move(channel)), this);
      ref.Close(*close_on_connect_status_);
      return;
    }
    ++active_bindings_;
    bindings_.AddBinding(
        dispatcher, fidl::ServerEnd<fuchsia_debugger_internal::ZxdumpCollector>(std::move(channel)),
        this, [this](fidl::UnbindInfo) { --active_bindings_; });
  });
}

void ZxdumpCollector::SetDumpData(std::optional<std::string> data) {
  dump_data_ = std::move(data);
  error_ = std::nullopt;
}

void ZxdumpCollector::SetError(fuchsia_debugger_internal::CollectError error) { error_ = error; }

void ZxdumpCollector::SetHoldCompleter(bool hold) { hold_completer_ = hold; }

void ZxdumpCollector::SetCloseOnConnect(zx_status_t status) { close_on_connect_status_ = status; }

void ZxdumpCollector::SetCloseOnCollect(zx_status_t status) { close_on_collect_status_ = status; }

void ZxdumpCollector::CompleteHeld(size_t index, const std::optional<std::string>& data) {
  FX_CHECK(index < held_completers_.size());
  held_completers_[index].Reply(fit::ok(MakeResponse(data)));
}

}  // namespace forensics::stubs
