// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_TESTING_STUBS_ZXDUMP_COLLECTOR_H_
#define SRC_DEVELOPER_FORENSICS_TESTING_STUBS_ZXDUMP_COLLECTOR_H_

#include <fidl/fuchsia.debugger.internal/cpp/fidl.h>
#include <fidl/fuchsia.debugger.internal/cpp/test_base.h>
#include <lib/async/dispatcher.h>
#include <lib/vfs/cpp/service.h>
#include <zircon/types.h>

#include <cstddef>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include "src/developer/forensics/testing/stubs/fidl_server.h"

namespace forensics::stubs {

class ZxdumpCollector : public FidlServer<fuchsia_debugger_internal::ZxdumpCollector> {
 public:
  void Collect(CollectRequest& request, CollectCompleter::Sync& completer) override;

  std::unique_ptr<vfs::Service> GetService(async_dispatcher_t* dispatcher) override;

  void SetDumpData(std::optional<std::string> data);
  void SetError(fuchsia_debugger_internal::CollectError error);
  void SetHoldCompleter(bool hold);
  void SetCloseOnConnect(zx_status_t status);
  void SetCloseOnCollect(zx_status_t status);
  void CompleteHeld(size_t index, const std::optional<std::string>& data);

  size_t connections() const { return connections_; }
  size_t active_bindings() const { return active_bindings_; }
  size_t collect_calls() const { return collect_calls_; }
  bool last_is_starnix_target() const { return last_is_starnix_target_; }
  std::optional<fuchsia_debugger_internal::DumpMode> last_mode() const { return last_mode_; }

 private:
  fidl::ServerBindingGroup<fuchsia_debugger_internal::ZxdumpCollector> bindings_;
  std::optional<std::string> dump_data_;
  std::optional<fuchsia_debugger_internal::CollectError> error_;
  std::optional<zx_status_t> close_on_connect_status_;
  std::optional<zx_status_t> close_on_collect_status_;
  bool hold_completer_ = false;
  std::vector<CollectCompleter::Async> held_completers_;

  size_t connections_ = 0;
  size_t active_bindings_ = 0;
  size_t collect_calls_ = 0;
  bool last_is_starnix_target_ = false;
  std::optional<fuchsia_debugger_internal::DumpMode> last_mode_;
};

}  // namespace forensics::stubs

#endif  // SRC_DEVELOPER_FORENSICS_TESTING_STUBS_ZXDUMP_COLLECTOR_H_
