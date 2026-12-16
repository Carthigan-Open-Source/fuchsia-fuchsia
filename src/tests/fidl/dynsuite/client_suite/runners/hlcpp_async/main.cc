// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/clientsuite/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/async/default.h>
#include <lib/fidl/cpp/binding.h>
#include <lib/fidl/cpp/binding_set.h>
#include <lib/sys/cpp/component_context.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/syscalls/object.h>

#include <cstdint>
#include <iostream>
#include <map>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include "lib/fidl/cpp/unknown_interactions_hlcpp.h"
#include "lib/fit/function.h"
#include "src/tests/fidl/dynsuite/client_suite/runners/hlcpp_util/error_util.h"

template <typename Client, typename Functype>
class SharedCallbackAndClient {};

template <typename Client, typename Result, typename... Args>
class SharedCallbackAndClient<Client, Result(Args...)> {
 public:
  explicit SharedCallbackAndClient(Client&& client, fit::function<Result(Args...)>&& function) {
    shared_ =
        std::make_shared<Shared>(std::move(client), [function = std::move(function)](Args... args) {
          return function(std::forward<Args>(args)...);
        });
  }
  SharedCallbackAndClient(SharedCallbackAndClient&) = default;
  SharedCallbackAndClient& operator=(SharedCallbackAndClient const&) = default;
  SharedCallbackAndClient(SharedCallbackAndClient&&) noexcept = default;
  SharedCallbackAndClient& operator=(SharedCallbackAndClient&&) noexcept = default;

  Client& client() { return shared_->client; }

  explicit operator bool() const { return shared_->callback != nullptr; }

  Result operator()(Args... args) const {
    ZX_ASSERT_MSG(shared_->callback, "Callback already called");
    // Make sure the client is discarded when the callback is run.
    auto client = std::move(shared_->client);
    return shared_->callback(std::forward<Args>(args)...);
  }

 private:
  struct Shared {
    explicit Shared(Client&& client, fit::callback<Result(Args...)>&& callback)
        : client(std::move(client)), callback(std::move(callback)) {}

    Client client;
    fit::callback<Result(Args...)> callback;
  };
  std::shared_ptr<Shared> shared_;
};

template <typename Client, typename Functype>
SharedCallbackAndClient(Client&& client, fit::function<Functype>&& function)
    -> SharedCallbackAndClient<Client, Functype>;

template <typename Client, typename Reporter>
class SharedClientAndReporter {
 public:
  SharedClientAndReporter(Client&& client, Reporter&& reporter) {
    shared_ = std::make_shared<Shared>(std::move(client), std::move(reporter));
  }

  Client& client() { return shared_->client; }
  const Client& client() const { return shared_->client; }
  Reporter& reporter() { return shared_->reporter; }
  const Reporter& reporter() const { return shared_->reporter; }

  explicit operator bool() const { return reporter().is_bound(); }

  void Close() {
    if (*this) {
      auto take_client = std::move(client());
      auto take_reporter = std::move(reporter());
    }
  }

 private:
  struct Shared {
    Shared(Client&& client, Reporter&& reporter)
        : client(std::move(client)), reporter(std::move(reporter)) {}

    Client client;
    Reporter reporter;
  };
  std::shared_ptr<Shared> shared_;
};

class ClosedClientSessionImpl : public fidl::clientsuite::ClosedClientSession {
 public:
  ClosedClientSessionImpl(
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTargetEventReporter> reporter) {
    client_ = target.Bind();
    if (reporter.is_valid()) {
      reporter_ = reporter.Bind();
      reporter_.set_error_handler([this](zx_status_t) { reporter_.Unbind(); });
      client_.events().OnEventNoPayload = [this]() {
        if (reporter_.is_bound()) {
          reporter_->ReportEvent(
              fidl::clientsuite::ClosedTargetEventReport::WithOnEventNoPayload({}));
        }
      };
      client_.events().OnEventStructPayload = [this](int32_t some_field) {
        if (reporter_.is_bound()) {
          reporter_->ReportEvent(
              fidl::clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(
                  fidl::clientsuite::NonEmptyPayload{some_field}));
        }
      };
      client_.events().OnEventTablePayload = [this](fidl::clientsuite::TablePayload payload) {
        if (reporter_.is_bound()) {
          reporter_->ReportEvent(
              fidl::clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(
                  std::move(payload)));
        }
      };
      client_.events().OnEventUnionPayload = [this](fidl::clientsuite::UnionPayload payload) {
        if (reporter_.is_bound()) {
          reporter_->ReportEvent(
              fidl::clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(
                  std::move(payload)));
        }
      };
      client_.events().OnEventSignalableEvent = [this](zx::event handle) {
        if (reporter_.is_bound()) {
          zx_info_handle_basic_t info;
          ZX_ASSERT(ZX_OK ==
                    handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
          reporter_->ReportEvent(
              fidl::clientsuite::ClosedTargetEventReport::WithOnEventSignalableEvent(
                  static_cast<zx_rights_t>(info.rights)));
        }
      };
    }
    client_.set_error_handler([this](zx_status_t status) {
      if (active_one_way_error_ != nullptr) {
        *active_one_way_error_ = status;
      }
      terminal_error_ = status;
      auto pending = std::move(pending_calls_);
      pending_calls_.clear();
      for (auto& [id, fail_cb] : pending) {
        fail_cb(status);
      }
      if (reporter_.is_bound()) {
        reporter_->ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::ClosedTargetEventReport>(
                status));
      }
    });
  }

  void CallTwoWayNoPayload(CallTwoWayNoPayloadCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
                *terminal_error_));
      } else {
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    auto shared_cb = std::make_shared<CallTwoWayNoPayloadCallback>(std::move(callback));
    uint64_t id = next_pending_id_++;
    pending_calls_.emplace(id, [shared_cb](zx_status_t status) {
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
            status));
      }
    });
    client_->TwoWayNoPayload([this, id, shared_cb]() {
      pending_calls_.erase(id);
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
      }
    });
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(clienttest_util::ClassifyErrorOrEpitaph<
                 fidl::clientsuite::NonEmptyResultClassification>(*terminal_error_));
      } else {
        callback(fidl::clientsuite::NonEmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    auto shared_cb = std::make_shared<CallTwoWayStructPayloadCallback>(std::move(callback));
    uint64_t id = next_pending_id_++;
    pending_calls_.emplace(id, [shared_cb](zx_status_t status) {
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
            status));
      }
    });
    client_->TwoWayStructPayload([this, id, shared_cb](int32_t some_field) {
      pending_calls_.erase(id);
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
            fidl::clientsuite::NonEmptyPayload{some_field}));
      }
    });
  }

  void CallOneWayNoRequest(CallOneWayNoRequestCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
                *terminal_error_));
      } else {
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    std::optional<zx_status_t> call_error;
    active_one_way_error_ = &call_error;
    client_->OneWayNoRequest();
    active_one_way_error_ = nullptr;
    if (call_error.has_value()) {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              *call_error));
    } else {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallSendNByteVector(uint32_t n, CallSendNByteVectorCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
                *terminal_error_));
      } else {
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    auto shared_cb = std::make_shared<CallSendNByteVectorCallback>(std::move(callback));
    uint64_t id = next_pending_id_++;
    pending_calls_.emplace(id, [shared_cb](zx_status_t status) {
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
            status));
      }
    });
    std::vector<uint8_t> bytes(n, 0);
    client_->SendByteVector(std::move(bytes), [this, id, shared_cb]() {
      pending_calls_.erase(id);
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
      }
    });
  }

  void Close(CloseCallback callback) override {
    client_.Unbind();
    reporter_.Unbind();
    auto pending = std::move(pending_calls_);
    pending_calls_.clear();
    for (auto& [id, fail_cb] : pending) {
      fail_cb(ZX_ERR_CANCELED);
    }
    callback();
  }

 private:
  std::optional<zx_status_t> terminal_error_;
  std::optional<zx_status_t>* active_one_way_error_ = nullptr;
  uint64_t next_pending_id_ = 1;
  std::map<uint64_t, fit::callback<void(zx_status_t)>> pending_calls_;
  fidl::InterfacePtr<fidl::clientsuite::ClosedTargetEventReporter> reporter_;
  fidl::InterfacePtr<fidl::clientsuite::ClosedTarget> client_;
};

class OpenClientSessionImpl : public fidl::clientsuite::OpenClientSession {
 public:
  OpenClientSessionImpl(
      fidl::InterfaceHandle<fidl::clientsuite::OpenTarget> target,
      fidl::InterfaceHandle<fidl::clientsuite::OpenTargetEventReporter> reporter) {
    client_ = target.Bind();
    if (reporter.is_valid()) {
      reporter_ = reporter.Bind();
      reporter_.set_error_handler([this](zx_status_t) { reporter_.Unbind(); });
      client_.events().handle_unknown_event = [this](uint64_t ordinal) {
        if (reporter_.is_bound()) {
          reporter_->ReportEvent(
              fidl::clientsuite::OpenTargetEventReport::WithUnknownEvent({.ordinal = ordinal}));
        }
      };
      client_.events().StrictEvent = [this]() {
        if (reporter_.is_bound()) {
          reporter_->ReportEvent(fidl::clientsuite::OpenTargetEventReport::WithStrictEvent({}));
        }
      };
      client_.events().FlexibleEvent = [this]() {
        if (reporter_.is_bound()) {
          reporter_->ReportEvent(fidl::clientsuite::OpenTargetEventReport::WithFlexibleEvent({}));
        }
      };
    } else {
      client_.events().handle_unknown_event = [](uint64_t) {};
    }
    client_.set_error_handler([this](zx_status_t status) {
      if (active_one_way_error_ != nullptr) {
        *active_one_way_error_ = status;
      }
      terminal_error_ = status;
      auto pending = std::move(pending_calls_);
      pending_calls_.clear();
      for (auto& [id, fail_cb] : pending) {
        fail_cb(status);
      }
      if (reporter_.is_bound()) {
        reporter_->ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::OpenTargetEventReport>(
                status));
      }
    });
  }

  void CallStrictTwoWay(CallStrictTwoWayCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
                *terminal_error_));
      } else {
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    auto shared_cb = std::make_shared<CallStrictTwoWayCallback>(std::move(callback));
    uint64_t id = next_pending_id_++;
    pending_calls_.emplace(id, [shared_cb](zx_status_t status) {
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
            status));
      }
    });
    client_->StrictTwoWay([this, id, shared_cb]() {
      pending_calls_.erase(id);
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
      }
    });
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
                *terminal_error_));
      } else {
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    auto shared_cb = std::make_shared<CallFlexibleTwoWayCallback>(std::move(callback));
    uint64_t id = next_pending_id_++;
    pending_calls_.emplace(id, [shared_cb](zx_status_t status) {
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        cb(clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
            status));
      }
    });
    client_->FlexibleTwoWay([this, id, shared_cb](auto result) {
      pending_calls_.erase(id);
      if (*shared_cb) {
        auto cb = std::move(*shared_cb);
        if (result.is_response()) {
          cb(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
        } else if (result.is_framework_err()) {
          ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
          cb(fidl::clientsuite::EmptyResultClassification::WithFidlError(
              fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
        } else {
          ZX_PANIC("invalid tag");
        }
      }
    });
  }

  void CallStrictOneWay(CallStrictOneWayCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
                *terminal_error_));
      } else {
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    std::optional<zx_status_t> call_error;
    active_one_way_error_ = &call_error;
    client_->StrictOneWay();
    active_one_way_error_ = nullptr;
    if (call_error.has_value()) {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              *call_error));
    } else {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallFlexibleOneWay(CallFlexibleOneWayCallback callback) override {
    if (!client_.is_bound() || terminal_error_.has_value()) {
      if (terminal_error_.has_value()) {
        callback(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
                *terminal_error_));
      } else {
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      }
      return;
    }

    std::optional<zx_status_t> call_error;
    active_one_way_error_ = &call_error;
    client_->FlexibleOneWay();
    active_one_way_error_ = nullptr;
    if (call_error.has_value()) {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              *call_error));
    } else {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void Close(CloseCallback callback) override {
    client_.Unbind();
    reporter_.Unbind();
    auto pending = std::move(pending_calls_);
    pending_calls_.clear();
    for (auto& [id, fail_cb] : pending) {
      fail_cb(ZX_ERR_CANCELED);
    }
    callback();
  }

 private:
  std::optional<zx_status_t> terminal_error_;
  std::optional<zx_status_t>* active_one_way_error_ = nullptr;
  uint64_t next_pending_id_ = 1;
  std::map<uint64_t, fit::callback<void(zx_status_t)>> pending_calls_;
  fidl::InterfacePtr<fidl::clientsuite::OpenTargetEventReporter> reporter_;
  fidl::InterfacePtr<fidl::clientsuite::OpenTarget> client_;
};

class RunnerServer : public fidl::clientsuite::Runner {
 public:
  RunnerServer() = default;

  void GetVersion(GetVersionCallback callback) override {
    callback(fidl::clientsuite::CLIENT_SUITE_VERSION);
  }

  void IsTestEnabled(fidl::clientsuite::Test test, IsTestEnabledCallback callback) override {
    switch (test) {
      // TODO(https://fxbug.dev/42082198): HLCPP should validate header even when there's no
      // payload.
      case fidl::clientsuite::Test::V1_TWO_WAY_NO_PAYLOAD:
      case fidl::clientsuite::Test::V1_EVENT_NO_PAYLOAD:
      // TODO(https://fxbug.dev/42067516): HLCPP bindings should reject responses with the
      // wrong ordinal.
      case fidl::clientsuite::Test::RECEIVE_RESPONSE_WRONG_ORDINAL_KNOWN:
      case fidl::clientsuite::Test::RECEIVE_RESPONSE_WRONG_ORDINAL_UNKNOWN:
      case fidl::clientsuite::Test::ASYNC_CLIENT_CLOSES_CHANNEL_ON_WRONG_ORDINAL:
      // TODO(https://fxbug.dev/42083366): Should reject flexible unknown-method response with
      // strict dynamic flag.
      case fidl::clientsuite::Test::
          TWO_WAY_FLEXIBLE_SEND_MISMATCHED_STRICTNESS_UNKNOWN_METHOD_RESPONSE:
      case fidl::clientsuite::Test::
          TWO_WAY_FLEXIBLE_ERROR_SYNTAX_SEND_MISMATCHED_STRICTNESS_UNKNOWN_METHOD_RESPONSE:
      // HLCPP MessageReader only validates epitaph magic number and byte length (24); it does not
      // validate txid == 0, 0 handles, zero padding, or the V2 at-rest flag.
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_NON_ZERO_TXID:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_WITH_HANDLE:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_NON_ZERO_PADDING:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_V1:
      // HLCPPIncomingMessage::has_only_header() only checks byte count (not handle count == 0),
      // and empty event dispatch does not call it.
      case fidl::clientsuite::Test::RECEIVE_RESPONSE_NO_PAYLOAD_EXTRA_HANDLE:
      case fidl::clientsuite::Test::RECEIVE_EVENT_NO_PAYLOAD_EXTRA_BYTES:
      case fidl::clientsuite::Test::RECEIVE_EVENT_NO_PAYLOAD_EXTRA_HANDLE:
      // HLCPP MessageReader::NotifyError unbinds client_ on epitaph, so subsequent one-way calls
      // cannot hide peer closure through the unbound InterfacePtr.
      case fidl::clientsuite::Test::ONE_WAY_CALL_AFTER_EPITAPH:
        callback(false);
        return;
      default:
        callback(true);
        return;
    }
  }

  void CheckAlive(CheckAliveCallback callback) override { callback(); }

  void GetBindingsProperties(GetBindingsPropertiesCallback callback) override {
    fidl::clientsuite::BindingsProperties properties;
    properties.set_io_style(fidl::clientsuite::IoStyle::ASYNC);
    callback(std::move(properties));
  }

  void CallTwoWayNoPayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                           CallTwoWayNoPayloadCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->TwoWayNoPayload([client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallTwoWayStructPayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                               CallTwoWayStructPayloadCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    });
    client_callback.client()->TwoWayStructPayload([client_callback](auto result) {
      client_callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
          fidl::clientsuite::NonEmptyPayload(result)));
    });
  }

  void CallTwoWayTablePayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              CallTwoWayTablePayloadCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::TableResultClassification>(
              status));
    });
    client_callback.client()->TwoWayTablePayload([client_callback](auto result) {
      client_callback(fidl::clientsuite::TableResultClassification::WithSuccess(std::move(result)));
    });
  }

  void CallTwoWayUnionPayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              CallTwoWayUnionPayloadCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::UnionResultClassification>(
              status));
    });
    client_callback.client()->TwoWayUnionPayload([client_callback](auto result) {
      client_callback(fidl::clientsuite::UnionResultClassification::WithSuccess(std::move(result)));
    });
  }

  void CallTwoWayStructPayloadErr(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                                  CallTwoWayStructPayloadErrCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl::clientsuite::NonEmptyResultWithErrorClassification>(status));
    });
    client_callback.client()->TwoWayStructPayloadErr([client_callback](auto result) {
      if (result.is_response()) {
        client_callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
            std::move(result.response())));
      } else {
        ZX_ASSERT(result.is_err());
        client_callback(
            fidl::clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
                std::move(result.err())));
      }
    });
  }

  void CallTwoWayStructRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                               fidl::clientsuite::NonEmptyPayload request,
                               CallTwoWayStructRequestCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->TwoWayStructRequest(request.some_field, [client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallTwoWayTableRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::TablePayload request,
                              CallTwoWayTableRequestCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->TwoWayTableRequest(std::move(request), [client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallTwoWayUnionRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::UnionPayload request,
                              CallTwoWayUnionRequestCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->TwoWayUnionRequest(std::move(request), [client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallOneWayNoRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                           CallOneWayNoRequestCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->OneWayNoRequest();
    if (client_callback) {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallOneWayStructRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                               fidl::clientsuite::NonEmptyPayload request,
                               CallOneWayStructRequestCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->OneWayStructRequest(request.some_field);
    if (client_callback) {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallOneWayTableRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::TablePayload request,
                              CallOneWayTableRequestCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->OneWayTableRequest(std::move(request));
    if (client_callback) {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallOneWayUnionRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::UnionPayload request,
                              CallOneWayUnionRequestCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->OneWayUnionRequest(std::move(request));
    if (client_callback) {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallReceivePlainHandle(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              CallReceivePlainHandleCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::RightsResultClassification>(
              status));
    });
    client_callback.client()->ReceivePlainHandle([client_callback](zx::handle handle) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK ==
                handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
      client_callback(fidl::clientsuite::RightsResultClassification::WithSuccess(
          static_cast<zx_rights_t>(info.rights)));
    });
  }

  void CallReceiveSignalableEvent(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                                  CallReceiveSignalableEventCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::RightsResultClassification>(
              status));
    });
    client_callback.client()->ReceiveSignalableEvent([client_callback](zx::event handle) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK ==
                handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
      client_callback(fidl::clientsuite::RightsResultClassification::WithSuccess(
          static_cast<zx_rights_t>(info.rights)));
    });
  }

  void CallSendTransferableSignalableEvent(
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target, zx::handle handle,
      CallSendTransferableSignalableEventCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      // zx_channel_write_etc returns ZX_ERR_INVALID_ARGS when outgoing handle rights are missing;
      // HLCPP only exposes raw zx_status_t, so map that write failure to OTHER_ERROR.
      if (status == ZX_ERR_INVALID_ARGS) {
        client_callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
        return;
      }
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->SendTransferableSignalableEvent(
        zx::event(handle.release()), [client_callback]() {
          client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
        });
  }

  void CallSendNByteVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                           uint32_t n, CallSendNByteVectorCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    std::vector<uint8_t> bytes(n, 0);
    client_callback.client()->SendByteVector(std::move(bytes), [client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallSendNHandleVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                             uint32_t n, CallSendNHandleVectorCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    std::vector<zx::event> handles(n);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    client_callback.client()->SendHandleVector(std::move(handles), [client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallReceiveByteVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                             CallReceiveByteVectorCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::CountResultClassification>(
              status));
    });
    client_callback.client()->ReceiveByteVector([client_callback](std::vector<uint8_t> vec) {
      client_callback(fidl::clientsuite::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(vec.size())));
    });
  }

  void CallReceiveHandleVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                               CallReceiveHandleVectorCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::CountResultClassification>(
              status));
    });
    client_callback.client()->ReceiveHandleVector([client_callback](std::vector<zx::event> vec) {
      client_callback(fidl::clientsuite::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(vec.size())));
    });
  }

  void CallSendNByteAndMHandleVectors(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                                      uint32_t n_bytes, uint32_t n_handles,
                                      CallSendNByteAndMHandleVectorsCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    std::vector<uint8_t> bytes(n_bytes, 0);
    std::vector<zx::event> handles(n_handles);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    client_callback.client()->SendByteAndHandleVectors(
        std::move(bytes), std::move(handles), [client_callback]() {
          client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
        });
  }

  void CallReceiveByteAndHandleVectors(
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
      CallReceiveByteAndHandleVectorsCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl::clientsuite::ByteAndHandleCountResultClassification>(status));
    });
    client_callback.client()->ReceiveByteAndHandleVectors(
        [client_callback](std::vector<uint8_t> bytes, std::vector<zx::event> handles) {
          client_callback(fidl::clientsuite::ByteAndHandleCountResultClassification::WithSuccess({
              .byte_count = static_cast<uint32_t>(bytes.size()),
              .handle_count = static_cast<uint32_t>(handles.size()),
          }));
        });
  }

  void CallPipelinedChild(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target, int32_t v,
                          CallPipelinedChildCallback callback) override {
    struct PipelinedState {
      fidl::InterfacePtr<fidl::clientsuite::ClosedTarget> target;
      fidl::InterfacePtr<fidl::clientsuite::ChildTarget> child;
      CallPipelinedChildCallback callback;

      void Complete(fidl::clientsuite::NonEmptyResultClassification result) {
        if (!callback) {
          return;
        }
        auto cb = std::move(callback);
        {
          auto take_child = std::move(child);
          auto take_target = std::move(target);
        }
        cb(std::move(result));
      }
    };

    auto state = std::make_shared<PipelinedState>();
    state->callback = std::move(callback);
    state->target = target.Bind();
    state->target.set_error_handler([state](zx_status_t status) {
      state->Complete(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    });

    auto child_request = state->child.NewRequest();
    state->target->OpenChild(std::move(child_request));
    if (!state->callback) {
      return;
    }
    // OpenChild succeeded; ignore subsequent parent closure while child Echo is in-flight.
    state->target.set_error_handler(nullptr);

    state->child.set_error_handler([state](zx_status_t status) {
      state->Complete(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    });
    state->child->Echo(v, [state](int32_t out_v) {
      state->Complete(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
          fidl::clientsuite::NonEmptyPayload{out_v}));
    });
  }

  void CallAjarStrictTwoWay(fidl::InterfaceHandle<fidl::clientsuite::AjarTarget> target,
                            CallAjarStrictTwoWayCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->StrictTwoWay([client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallStrictOneWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                        CallStrictOneWayCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->StrictOneWay();
    if (client_callback) {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallFlexibleOneWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                          CallFlexibleOneWayCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->FlexibleOneWay();
    if (client_callback) {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    }
  }

  void CallStrictTwoWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                        CallStrictTwoWayCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->StrictTwoWay([client_callback]() {
      client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    });
  }

  void CallStrictTwoWayFields(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                              CallStrictTwoWayFieldsCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    });
    client_callback.client()->StrictTwoWayFields([client_callback](auto result) {
      client_callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
          fidl::clientsuite::NonEmptyPayload(result)));
    });
  }

  void CallStrictTwoWayErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                           CallStrictTwoWayErrCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl::clientsuite::EmptyResultWithErrorClassification>(status));
    });
    client_callback.client()->StrictTwoWayErr([client_callback](auto result) {
      if (result.is_response()) {
        client_callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithSuccess({}));
      } else if (result.is_err()) {
        client_callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithApplicationError(
            std::move(result.err())));
      } else {
        ZX_PANIC("invalid tag");
      }
    });
  }

  void CallStrictTwoWayFieldsErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                                 CallStrictTwoWayFieldsErrCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl::clientsuite::NonEmptyResultWithErrorClassification>(status));
    });
    client_callback.client()->StrictTwoWayFieldsErr([client_callback](auto result) {
      if (result.is_response()) {
        client_callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
            std::move(result.response())));
      } else if (result.is_err()) {
        client_callback(
            fidl::clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
                std::move(result.err())));
      } else {
        ZX_PANIC("invalid tag");
      }
    });
  }

  void CallFlexibleTwoWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                          CallFlexibleTwoWayCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    });
    client_callback.client()->FlexibleTwoWay([client_callback](auto result) {
      if (result.is_response()) {
        client_callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        client_callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    });
  }

  void CallFlexibleTwoWayFields(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                                CallFlexibleTwoWayFieldsCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    });
    client_callback.client()->FlexibleTwoWayFields([client_callback](auto result) {
      if (result.is_response()) {
        client_callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
            std::move(result.response())));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        client_callback(fidl::clientsuite::NonEmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    });
  }

  void CallFlexibleTwoWayErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                             CallFlexibleTwoWayErrCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl::clientsuite::EmptyResultWithErrorClassification>(status));
    });
    client_callback.client()->FlexibleTwoWayErr([client_callback](auto result) {
      if (result.is_response()) {
        client_callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithSuccess({}));
      } else if (result.is_err()) {
        client_callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithApplicationError(
            std::move(result.err())));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        client_callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    });
  }

  void CallFlexibleTwoWayFieldsErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                                   CallFlexibleTwoWayFieldsErrCallback callback) override {
    SharedCallbackAndClient client_callback(target.Bind(), std::move(callback));
    client_callback.client().set_error_handler([client_callback](auto status) {
      client_callback(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl::clientsuite::NonEmptyResultWithErrorClassification>(status));
    });
    client_callback.client()->FlexibleTwoWayFieldsErr([client_callback](auto result) {
      if (result.is_response()) {
        client_callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
            std::move(result.response())));
      } else if (result.is_err()) {
        client_callback(
            fidl::clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
                std::move(result.err())));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        client_callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    });
  }

  void ReceiveClosedEvents(
      ::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTarget> target,
      ::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTargetEventReporter> reporter,
      ReceiveClosedEventsCallback callback) override {
    SharedClientAndReporter client_reporter(target.Bind(), reporter.Bind());
    client_reporter.reporter().set_error_handler([client_reporter](auto status) mutable {
      client_reporter.Close();
      ZX_ASSERT_MSG(status == ZX_OK || status == ZX_ERR_PEER_CLOSED,
                    "Unexpected status from reporter: %d", status);
    });
    client_reporter.client().set_error_handler([client_reporter](auto status) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::ClosedTargetEventReport>(
                status));
      }
    });
    client_reporter.client().events().OnEventNoPayload = [client_reporter]() {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::ClosedTargetEventReport::WithOnEventNoPayload({}));
      }
    };
    client_reporter.client().events().OnEventStructPayload = [client_reporter](int some_field) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(
                fidl::clientsuite::NonEmptyPayload(some_field)));
      }
    };
    client_reporter.client().events().OnEventTablePayload = [client_reporter](auto payload) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(
                std::move(payload)));
      }
    };
    client_reporter.client().events().OnEventUnionPayload = [client_reporter](auto payload) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(
                std::move(payload)));
      }
    };
    client_reporter.client().events().OnEventSignalableEvent = [client_reporter](zx::event handle) {
      if (client_reporter) {
        zx_info_handle_basic_t info;
        ZX_ASSERT(ZX_OK ==
                  handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::ClosedTargetEventReport::WithOnEventSignalableEvent(
                static_cast<zx_rights_t>(info.rights)));
      }
    };
    callback();
  }

  void ReceiveAjarEvents(
      ::fidl::InterfaceHandle<::fidl::clientsuite::AjarTarget> target,
      ::fidl::InterfaceHandle<::fidl::clientsuite::AjarTargetEventReporter> reporter,
      ReceiveAjarEventsCallback callback) override {
    SharedClientAndReporter client_reporter(target.Bind(), reporter.Bind());
    client_reporter.reporter().set_error_handler([client_reporter](auto status) mutable {
      client_reporter.Close();
      ZX_ASSERT_MSG(status == ZX_OK || status == ZX_ERR_PEER_CLOSED,
                    "Unexpected status from reporter: %d", status);
    });
    client_reporter.client().set_error_handler([client_reporter](auto status) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::AjarTargetEventReport>(
                status));
      }
    });
    client_reporter.client().events().handle_unknown_event = [client_reporter](auto ordinal) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::AjarTargetEventReport::WithUnknownEvent({.ordinal = ordinal}));
      }
    };
    client_reporter.client().events().StrictEvent = [client_reporter]() {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::AjarTargetEventReport::WithStrictEvent({}));
      }
    };
    client_reporter.client().events().FlexibleEvent = [client_reporter]() {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::AjarTargetEventReport::WithFlexibleEvent({}));
      }
    };
    callback();
  }

  void ReceiveOpenEvents(
      ::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
      ::fidl::InterfaceHandle<::fidl::clientsuite::OpenTargetEventReporter> reporter,
      ReceiveOpenEventsCallback callback) override {
    SharedClientAndReporter client_reporter(target.Bind(), reporter.Bind());
    client_reporter.reporter().set_error_handler([client_reporter](auto status) mutable {
      client_reporter.Close();
      ZX_ASSERT_MSG(status == ZX_OK || status == ZX_ERR_PEER_CLOSED,
                    "Unexpected status from reporter: %d", status);
    });
    client_reporter.client().set_error_handler([client_reporter](auto status) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::OpenTargetEventReport>(
                status));
      }
    });
    client_reporter.client().events().handle_unknown_event = [client_reporter](auto ordinal) {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::OpenTargetEventReport::WithUnknownEvent({.ordinal = ordinal}));
      }
    };
    client_reporter.client().events().StrictEvent = [client_reporter]() {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::OpenTargetEventReport::WithStrictEvent({}));
      }
    };
    client_reporter.client().events().FlexibleEvent = [client_reporter]() {
      if (client_reporter) {
        client_reporter.reporter()->ReportEvent(
            fidl::clientsuite::OpenTargetEventReport::WithFlexibleEvent({}));
      }
    };
    callback();
  }

  void CreateClosedClientSession(
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTargetEventReporter> reporter,
      fidl::InterfaceRequest<fidl::clientsuite::ClosedClientSession> session,
      CreateClosedClientSessionCallback callback) override {
    closed_sessions_.AddBinding(
        std::make_unique<ClosedClientSessionImpl>(std::move(target), std::move(reporter)),
        std::move(session));
    callback();
  }

  void CreateOpenClientSession(
      fidl::InterfaceHandle<fidl::clientsuite::OpenTarget> target,
      fidl::InterfaceHandle<fidl::clientsuite::OpenTargetEventReporter> reporter,
      fidl::InterfaceRequest<fidl::clientsuite::OpenClientSession> session,
      CreateOpenClientSessionCallback callback) override {
    open_sessions_.AddBinding(
        std::make_unique<OpenClientSessionImpl>(std::move(target), std::move(reporter)),
        std::move(session));
    callback();
  }

 private:
  fidl::BindingSet<fidl::clientsuite::ClosedClientSession, std::unique_ptr<ClosedClientSessionImpl>>
      closed_sessions_;
  fidl::BindingSet<fidl::clientsuite::OpenClientSession, std::unique_ptr<OpenClientSessionImpl>>
      open_sessions_;
};

int main(int argc, const char** argv) {
  std::cout << "HLCPP async client: main" << std::endl;
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);

  RunnerServer server;
  fidl::Binding<fidl::clientsuite::Runner> binding(&server);
  fidl::InterfaceRequestHandler<fidl::clientsuite::Runner> handler =
      [&](fidl::InterfaceRequest<fidl::clientsuite::Runner> server_end) {
        binding.Bind(std::move(server_end));
      };
  auto context = sys::ComponentContext::CreateAndServeOutgoingDirectory();
  context->outgoing()->AddPublicService(std::move(handler));

  std::cout << "HLCPP async client: ready!" << std::endl;
  return loop.Run();
}
