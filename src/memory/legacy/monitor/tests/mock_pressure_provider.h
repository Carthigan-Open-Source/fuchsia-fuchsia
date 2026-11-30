// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEMORY_LEGACY_MONITOR_TESTS_MOCK_PRESSURE_PROVIDER_H_
#define SRC_MEMORY_LEGACY_MONITOR_TESTS_MOCK_PRESSURE_PROVIDER_H_

#include <fidl/fuchsia.memorypressure/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>
#include <zircon/assert.h>

#include <optional>
#include <utility>

namespace monitor::test {

// Serves fuchsia.memorypressure.Provider and lets a test choose the memory
// pressure level reported to the watcher registered through it.
class MockPressureProvider : public fidl::Server<fuchsia_memorypressure::Provider> {
 public:
  using NotifyResult = fidl::Result<fuchsia_memorypressure::Watcher::OnLevelChanged>;

  explicit MockPressureProvider(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  // Returns a handler that binds incoming connections to this provider.
  fidl::ProtocolHandler<fuchsia_memorypressure::Provider> CreateHandler() {
    return bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure);
  }

  void RegisterWatcher(RegisterWatcherRequest& request,
                       RegisterWatcherCompleter::Sync& completer) override {
    watcher_.emplace(std::move(request.watcher()), dispatcher_);
  }

  bool has_watcher() const { return watcher_.has_value(); }

  // Reports |level| to the registered watcher. |on_result| receives the outcome
  // once the watcher has acknowledged the change or its channel has closed. It
  // is not called if this object is destroyed first.
  void NotifyPressure(
      fuchsia_memorypressure::Level level,
      fit::callback<void(NotifyResult&)> on_result = [](NotifyResult&) {}) {
    ZX_ASSERT_MSG(watcher_.has_value(), "No memory pressure watcher is registered");
    (*watcher_)
        ->OnLevelChanged({{.level = level}})
        .Then([on_result = std::move(on_result)](NotifyResult& result) mutable {
          on_result(result);
        });
  }

 private:
  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingGroup<fuchsia_memorypressure::Provider> bindings_;
  std::optional<fidl::Client<fuchsia_memorypressure::Watcher>> watcher_;
};

}  // namespace monitor::test

#endif  // SRC_MEMORY_LEGACY_MONITOR_TESTS_MOCK_PRESSURE_PROVIDER_H_
