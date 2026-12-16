
// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_MOCK_EXCEPTION_HANDLE_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_MOCK_EXCEPTION_HANDLE_H_

#include <zircon/status.h>

#include <functional>
#include <memory>
#include <optional>
#include <utility>

#include "sdk/lib/syslog/cpp/macros.h"
#include "src/developer/debug/debug_agent/exception_handle.h"
#include "src/developer/debug/debug_agent/mock_process_handle.h"
#include "src/developer/debug/debug_agent/mock_thread_handle.h"
#include "src/lib/fxl/macros.h"

namespace debug_agent {

// ExceptionHandle abstracts zx::exception, allowing for a more straightforward
// implementation in tests in overrides of this class.
class MockExceptionHandle : public ExceptionHandle {
 public:
  // std::function and not fit::, as it is more convenient for test logic to
  // have MockExceptionHandle as copyable.
  using SetStateCallback = std::function<void(Resolution)>;
  using SetStrategyCallback = std::function<void(debug_ipc::ExceptionStrategy)>;

  struct TrackedState {
    Resolution resolution = Resolution::kTryNext;
    debug_ipc::ExceptionStrategy strategy = debug_ipc::ExceptionStrategy::kNone;
    bool strategy_set = false;
  };

  static std::pair<std::unique_ptr<MockExceptionHandle>, std::shared_ptr<TrackedState>>
  CreateTracked(debug_ipc::ExceptionType type, debug_ipc::ExceptionStrategy initial_strategy =
                                                   debug_ipc::ExceptionStrategy::kFirstChance) {
    auto state = std::make_shared<TrackedState>();
    auto exception = std::make_unique<MockExceptionHandle>(
        [state](Resolution new_res) { state->resolution = new_res; },
        [state](debug_ipc::ExceptionStrategy new_strategy) {
          state->strategy = new_strategy;
          state->strategy_set = true;
        });
    exception->set_type(type);
    exception->SetStrategy(initial_strategy);
    *state = TrackedState{};
    return {std::move(exception), std::move(state)};
  }

  MockExceptionHandle() = default;

  explicit MockExceptionHandle(uint64_t process_koid, uint64_t thread_koid,
                               debug_ipc::ExceptionType type = debug_ipc::ExceptionType::kGeneral)
      : process_koid_(process_koid), thread_koid_(thread_koid), type_(type) {}

  explicit MockExceptionHandle(uint64_t process_koid, MockThreadHandle thread_handle,
                               debug_ipc::ExceptionType type = debug_ipc::ExceptionType::kGeneral)
      : process_koid_(process_koid),
        thread_koid_(thread_handle.GetKoid()),
        thread_handle_(std::move(thread_handle)),
        type_(type) {}

  explicit MockExceptionHandle(uint64_t thread_koid,
                               debug_ipc::ExceptionType type = debug_ipc::ExceptionType::kGeneral)
      : thread_koid_(thread_koid), type_(type) {}

  MockExceptionHandle(SetStateCallback on_state_change, SetStrategyCallback on_strategy_change)
      : on_state_change_(std::move(on_state_change)),
        on_strategy_change_(std::move(on_strategy_change)) {}

  ~MockExceptionHandle() = default;

  void set_process_handle(MockProcessHandle handle) { process_handle_ = std::move(handle); }
  bool has_process_handle() const { return process_handle_.has_value(); }

  std::unique_ptr<ProcessHandle> GetProcessHandle() const override {
    if (process_handle_) {
      return std::make_unique<MockProcessHandle>(*process_handle_);
    }
    return nullptr;
  }

  std::unique_ptr<ThreadHandle> GetThreadHandle() const override {
    if (thread_handle_) {
      return std::make_unique<MockThreadHandle>(*thread_handle_);
    }
    return std::make_unique<MockThreadHandle>(thread_koid_);
  }

  debug_ipc::ExceptionType GetType(const ThreadHandle& thread) const override { return type_; }

  void set_type(debug_ipc::ExceptionType type) { type_ = type; }

  fit::result<debug::Status, Resolution> GetResolution() const override {
    return fit::ok(resolution_);
  }

  void set_set_resolution_status(debug::Status s) { set_resolution_status_ = std::move(s); }

  debug::Status SetResolution(Resolution resolution) override {
    if (set_resolution_status_.has_error()) {
      return set_resolution_status_;
    }
    resolution_ = resolution;
    on_state_change_(resolution);
    return debug::Status();
  }

  void set_get_strategy_status(debug::Status s) { get_strategy_status_ = std::move(s); }
  void set_set_strategy_status(debug::Status s) { set_strategy_status_ = std::move(s); }

  fit::result<debug::Status, debug_ipc::ExceptionStrategy> GetStrategy() const override {
    if (get_strategy_status_.has_error()) {
      return fit::error(get_strategy_status_);
    }
    return fit::ok(strategy_);
  }

  debug::Status SetStrategy(debug_ipc::ExceptionStrategy strategy) override {
    if (set_strategy_status_.has_error()) {
      return set_strategy_status_;
    }
    strategy_ = strategy;
    on_strategy_change_(strategy);
    return debug::Status();
  }

  debug_ipc::ExceptionRecord GetRecord() const override { return debug_ipc::ExceptionRecord(); }

  void set_koid(uint64_t koid) { koid_ = koid; }

  uint64_t GetPid() const override { return process_koid_; }
  uint64_t GetTid() const override { return thread_koid_; }
  uint64_t GetKoid() const override { return koid_; }

  void set_is_backtrace_request(bool val) { is_backtrace_request_ = val; }
  void set_cleanup_backtrace_request_status(debug::Status s) {
    cleanup_backtrace_request_status_ = std::move(s);
  }
  fit::result<debug::Status, bool> HandleBacktraceRequest(bool consume) override {
    if (!is_backtrace_request_) {
      return fit::ok(false);
    }
    if (!consume) {
      return fit::ok(true);
    }
    if (cleanup_backtrace_request_status_.has_error()) {
      return fit::error(cleanup_backtrace_request_status_);
    }
    if (debug::Status status = SetResolution(Resolution::kHandled); status.has_error()) {
      return fit::error(std::move(status));
    }
    return fit::ok(true);
  }

 private:
  uint64_t process_koid_ = ZX_KOID_INVALID;
  uint64_t thread_koid_ = ZX_KOID_INVALID;
  uint64_t koid_ = ZX_KOID_INVALID;
  std::optional<MockProcessHandle> process_handle_;
  std::optional<MockThreadHandle> thread_handle_;
  debug_ipc::ExceptionType type_ = debug_ipc::ExceptionType::kGeneral;
  Resolution resolution_ = Resolution::kTryNext;
  debug_ipc::ExceptionStrategy strategy_ = debug_ipc::ExceptionStrategy::kFirstChance;
  bool is_backtrace_request_ = false;
  SetStateCallback on_state_change_ = [](Resolution) {};
  SetStrategyCallback on_strategy_change_ = [](debug_ipc::ExceptionStrategy) {};
  debug::Status set_resolution_status_;
  debug::Status get_strategy_status_;
  debug::Status set_strategy_status_;
  debug::Status cleanup_backtrace_request_status_;
};

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_MOCK_EXCEPTION_HANDLE_H_
