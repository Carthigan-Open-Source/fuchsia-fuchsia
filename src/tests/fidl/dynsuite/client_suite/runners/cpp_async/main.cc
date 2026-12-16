// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/fidl.h>
#include <fidl/fidl.clientsuite/cpp/markers.h>
#include <fidl/fidl.clientsuite/cpp/natural_types.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/wait.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fidl/cpp/client.h>
#include <lib/fidl/cpp/wire/internal/transport.h>
#include <lib/fidl/cpp/wire/internal/transport_channel.h>
#include <lib/fidl/cpp/wire/status.h>
#include <zircon/assert.h>
#include <zircon/types.h>

#include <iostream>
#include <memory>
#include <vector>

#include "src/tests/fidl/dynsuite/client_suite/runners/cpp_util/error_util.h"

namespace {

class ClosedClientSessionServer : public fidl::Server<fidl_clientsuite::ClosedClientSession> {
 public:
  ClosedClientSessionServer(async_dispatcher_t* dispatcher,
                            fidl::ClientEnd<fidl_clientsuite::ClosedTarget> target,
                            fidl::ClientEnd<fidl_clientsuite::ClosedTargetEventReporter> reporter) {
    if (reporter.is_valid()) {
      auto handler = std::make_unique<EventHandler>(std::move(reporter));
      auto* handler_ptr = handler.get();
      client_.Bind(
          std::move(target), dispatcher, handler_ptr,
          fidl::ObserveTeardown([state = teardown_state_, handler = std::move(handler)]() mutable {
            state->OnTeardown();
          }));
    } else {
      client_.Bind(std::move(target), dispatcher,
                   fidl::ObserveTeardown([state = teardown_state_]() { state->OnTeardown(); }));
    }
  }

  ~ClosedClientSessionServer() override {
    if (!teardown_initiated_ && client_.is_valid()) {
      teardown_initiated_ = true;
      client_.AsyncTeardown();
    }
  }

  void CallTwoWayNoPayload(CallTwoWayNoPayloadCompleter::Sync& completer) override {
    client_->TwoWayNoPayload().ThenExactlyOnce([completer = completer.ToAsync(),
                                                client = client_.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadCompleter::Sync& completer) override {
    client_->TwoWayStructPayload().ThenExactlyOnce([completer = completer.ToAsync(),
                                                    client =
                                                        client_.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallOneWayNoRequest(CallOneWayNoRequestCompleter::Sync& completer) override {
    auto result = client_->OneWayNoRequest();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallSendNByteVector(CallSendNByteVectorRequest& request,
                           CallSendNByteVectorCompleter::Sync& completer) override {
    std::vector<uint8_t> bytes(request.n(), 0);
    client_->SendByteVector({{.vec = std::move(bytes)}})
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client_.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void Close(CloseCompleter::Sync& completer) override {
    if (teardown_state_->torn_down) {
      completer.Reply();
      return;
    }
    teardown_state_->close_completers.push_back(completer.ToAsync());
    if (!teardown_initiated_) {
      teardown_initiated_ = true;
      client_.AsyncTeardown();
    }
  }

 private:
  struct TeardownState {
    bool torn_down = false;
    std::vector<CloseCompleter::Async> close_completers;

    void OnTeardown() {
      torn_down = true;
      for (auto& completer : close_completers) {
        completer.Reply();
      }
      close_completers.clear();
    }
  };

  class EventHandler : public fidl::AsyncEventHandler<fidl_clientsuite::ClosedTarget> {
   public:
    explicit EventHandler(fidl::ClientEnd<fidl_clientsuite::ClosedTargetEventReporter> reporter)
        : reporter_(std::move(reporter)) {}

    void ReportEvent(const fidl_clientsuite::ClosedTargetEventReport& event) {
      // Ignore send errors if the harness already closed the reporter during teardown.
      (void)reporter_->ReportEvent(event);
    }

    void OnEventNoPayload() override {
      ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventNoPayload({}));
    }
    void OnEventStructPayload(
        fidl::Event<fidl_clientsuite::ClosedTarget::OnEventStructPayload>& event) override {
      ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(event));
    }
    void OnEventTablePayload(
        fidl::Event<fidl_clientsuite::ClosedTarget::OnEventTablePayload>& event) override {
      ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(event));
    }
    void OnEventUnionPayload(
        fidl::Event<fidl_clientsuite::ClosedTarget::OnEventUnionPayload>& event) override {
      ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(event));
    }
    void OnEventSignalableEvent(
        fidl::Event<fidl_clientsuite::ClosedTarget::OnEventSignalableEvent>& event) override {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK == event.handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                                 nullptr));
      ReportEvent(
          fidl_clientsuite::ClosedTargetEventReport::WithOnEventSignalableEvent(info.rights));
    }

    void on_fidl_error(fidl::UnbindInfo error) override {
      ReportEvent(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::ClosedTargetEventReport>(
              error.ToError()));
    }

   private:
    fidl::SyncClient<fidl_clientsuite::ClosedTargetEventReporter> reporter_;
  };

  std::shared_ptr<TeardownState> teardown_state_ = std::make_shared<TeardownState>();
  bool teardown_initiated_ = false;
  fidl::SharedClient<fidl_clientsuite::ClosedTarget> client_;
};

class OpenClientSessionServer : public fidl::Server<fidl_clientsuite::OpenClientSession> {
 public:
  OpenClientSessionServer(async_dispatcher_t* dispatcher,
                          fidl::ClientEnd<fidl_clientsuite::OpenTarget> target,
                          fidl::ClientEnd<fidl_clientsuite::OpenTargetEventReporter> reporter) {
    if (reporter.is_valid()) {
      auto handler = std::make_unique<EventHandler>(std::move(reporter));
      auto* handler_ptr = handler.get();
      client_.Bind(
          std::move(target), dispatcher, handler_ptr,
          fidl::ObserveTeardown([state = teardown_state_, handler = std::move(handler)]() mutable {
            state->OnTeardown();
          }));
    } else {
      client_.Bind(std::move(target), dispatcher,
                   fidl::ObserveTeardown([state = teardown_state_]() { state->OnTeardown(); }));
    }
  }

  ~OpenClientSessionServer() override {
    if (!teardown_initiated_ && client_.is_valid()) {
      teardown_initiated_ = true;
      client_.AsyncTeardown();
    }
  }

  void CallStrictTwoWay(CallStrictTwoWayCompleter::Sync& completer) override {
    client_->StrictTwoWay().ThenExactlyOnce([completer = completer.ToAsync(),
                                             client = client_.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayCompleter::Sync& completer) override {
    client_->FlexibleTwoWay().ThenExactlyOnce([completer = completer.ToAsync(),
                                               client = client_.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallStrictOneWay(CallStrictOneWayCompleter::Sync& completer) override {
    auto result = client_->StrictOneWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallFlexibleOneWay(CallFlexibleOneWayCompleter::Sync& completer) override {
    auto result = client_->FlexibleOneWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void Close(CloseCompleter::Sync& completer) override {
    if (teardown_state_->torn_down) {
      completer.Reply();
      return;
    }
    teardown_state_->close_completers.push_back(completer.ToAsync());
    if (!teardown_initiated_) {
      teardown_initiated_ = true;
      client_.AsyncTeardown();
    }
  }

 private:
  struct TeardownState {
    bool torn_down = false;
    std::vector<CloseCompleter::Async> close_completers;

    void OnTeardown() {
      torn_down = true;
      for (auto& completer : close_completers) {
        completer.Reply();
      }
      close_completers.clear();
    }
  };

  class EventHandler : public fidl::AsyncEventHandler<fidl_clientsuite::OpenTarget> {
   public:
    explicit EventHandler(fidl::ClientEnd<fidl_clientsuite::OpenTargetEventReporter> reporter)
        : reporter_(std::move(reporter)) {}

    void ReportEvent(const fidl_clientsuite::OpenTargetEventReport& event) {
      // Ignore send errors if the harness already closed the reporter during teardown.
      (void)reporter_->ReportEvent(event);
    }

    void StrictEvent() override {
      ReportEvent(fidl_clientsuite::OpenTargetEventReport::WithStrictEvent({}));
    }

    void FlexibleEvent() override {
      ReportEvent(fidl_clientsuite::OpenTargetEventReport::WithFlexibleEvent({}));
    }

    void handle_unknown_event(
        fidl::UnknownEventMetadata<fidl_clientsuite::OpenTarget> metadata) override {
      ReportEvent(fidl_clientsuite::OpenTargetEventReport::WithUnknownEvent(
          {{.ordinal = metadata.event_ordinal}}));
    }

    void on_fidl_error(fidl::UnbindInfo error) override {
      ReportEvent(clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::OpenTargetEventReport>(
          error.ToError()));
    }

   private:
    fidl::SyncClient<fidl_clientsuite::OpenTargetEventReporter> reporter_;
  };

  std::shared_ptr<TeardownState> teardown_state_ = std::make_shared<TeardownState>();
  bool teardown_initiated_ = false;
  fidl::SharedClient<fidl_clientsuite::OpenTarget> client_;
};

}  // namespace

class RunnerServer : public fidl::Server<fidl_clientsuite::Runner> {
 public:
  explicit RunnerServer(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void GetVersion(GetVersionCompleter::Sync& completer) override {
    completer.Reply(fidl_clientsuite::kClientSuiteVersion);
  }

  void IsTestEnabled(IsTestEnabledRequest& request,
                     IsTestEnabledCompleter::Sync& completer) override {
    switch (request.test()) {
      // TODO(https://fxbug.dev/42067516): Should validate response ordinal matches.
      case fidl_clientsuite::Test::kReceiveResponseWrongOrdinalKnown:
      case fidl_clientsuite::Test::kReceiveResponseWrongOrdinalUnknown:
      case fidl_clientsuite::Test::kAsyncClientClosesChannelOnWrongOrdinal:
      // TODO(https://fxbug.dev/42083366): Should reject flexible unknown-method response with
      // strict dynamic flag.
      case fidl_clientsuite::Test::kTwoWayFlexibleSendMismatchedStrictnessUnknownMethodResponse:
      case fidl_clientsuite::Test::
          kTwoWayFlexibleErrorSyntaxSendMismatchedStrictnessUnknownMethodResponse:
      // C++ async bindings hit ZX_DEBUG_ASSERT(failure.status() != ZX_OK) in
      // IncomingHeaderAndMessage when delivering a ZX_OK epitaph to a two-way call.
      case fidl_clientsuite::Test::kReceiveEpitaphDuringTwoWayCallOk:
      // C++ IncomingHeaderAndMessage only validates epitaph txid == 0 and magic number; it does
      // not validate byte length (24), 0 handles, zero padding, or the V2 at-rest flag.
      case fidl_clientsuite::Test::kReceiveEpitaphTooShort:
      case fidl_clientsuite::Test::kReceiveEpitaphExtraBytes:
      case fidl_clientsuite::Test::kReceiveEpitaphWithHandle:
      case fidl_clientsuite::Test::kReceiveEpitaphNonZeroPadding:
      case fidl_clientsuite::Test::kReceiveEpitaphV1:
        completer.Reply(false);
        return;
      default:
        completer.Reply(true);
        return;
    }
  }

  void CheckAlive(CheckAliveCompleter::Sync& completer) override { completer.Reply(); }

  void GetBindingsProperties(GetBindingsPropertiesCompleter::Sync& completer) override {
    completer.Reply(
        fidl_clientsuite::BindingsProperties().io_style(fidl_clientsuite::IoStyle::kAsync));
  }

  void CallTwoWayNoPayload(CallTwoWayNoPayloadRequest& request,
                           CallTwoWayNoPayloadCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayNoPayload().ThenExactlyOnce([completer = completer.ToAsync(),
                                               client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadRequest& request,
                               CallTwoWayStructPayloadCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayStructPayload().ThenExactlyOnce([completer = completer.ToAsync(),
                                                   client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallTwoWayTablePayload(CallTwoWayTablePayloadRequest& request,
                              CallTwoWayTablePayloadCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayTablePayload().ThenExactlyOnce([completer = completer.ToAsync(),
                                                  client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(fidl_clientsuite::TableResultClassification::WithSuccess(result.value()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::TableResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallTwoWayUnionPayload(CallTwoWayUnionPayloadRequest& request,
                              CallTwoWayUnionPayloadCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayUnionPayload().ThenExactlyOnce([completer = completer.ToAsync(),
                                                  client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(fidl_clientsuite::UnionResultClassification::WithSuccess(result.value()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::UnionResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallTwoWayStructPayloadErr(CallTwoWayStructPayloadErrRequest& request,
                                  CallTwoWayStructPayloadErrCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayStructPayloadErr().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (result.is_ok()) {
            completer.Reply(fidl_clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
                result.value()));
          } else if (result.error_value().is_domain_error()) {
            completer.Reply(
                fidl_clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
                    result.error_value().domain_error()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::NonEmptyResultWithErrorClassification>(
                result.error_value().framework_error()));
          }
        });
  }

  void CallTwoWayStructRequest(CallTwoWayStructRequestRequest& request,
                               CallTwoWayStructRequestCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayStructRequest(request.request())
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void CallTwoWayTableRequest(CallTwoWayTableRequestRequest& request,
                              CallTwoWayTableRequestCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayTableRequest(request.request())
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void CallTwoWayUnionRequest(CallTwoWayUnionRequestRequest& request,
                              CallTwoWayUnionRequestCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->TwoWayUnionRequest(request.request())
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void CallOneWayNoRequest(CallOneWayNoRequestRequest& request,
                           CallOneWayNoRequestCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    auto result = client->OneWayNoRequest();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallOneWayStructRequest(CallOneWayStructRequestRequest& request,
                               CallOneWayStructRequestCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    auto result = client->OneWayStructRequest(request.request());
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallOneWayTableRequest(CallOneWayTableRequestRequest& request,
                              CallOneWayTableRequestCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    auto result = client->OneWayTableRequest(request.request());
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallOneWayUnionRequest(CallOneWayUnionRequestRequest& request,
                              CallOneWayUnionRequestCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    auto result = client->OneWayUnionRequest(request.request());
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallReceivePlainHandle(CallReceivePlainHandleRequest& request,
                              CallReceivePlainHandleCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->ReceivePlainHandle().ThenExactlyOnce([completer = completer.ToAsync(),
                                                  client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        zx_info_handle_basic_t info;
        ZX_ASSERT(ZX_OK == result.value().handle().get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                            sizeof(info), nullptr, nullptr));
        completer.Reply(fidl_clientsuite::RightsResultClassification::WithSuccess(info.rights));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::RightsResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallReceiveSignalableEvent(CallReceiveSignalableEventRequest& request,
                                  CallReceiveSignalableEventCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->ReceiveSignalableEvent().ThenExactlyOnce([completer = completer.ToAsync(),
                                                      client =
                                                          client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        zx_info_handle_basic_t info;
        ZX_ASSERT(ZX_OK == result.value().handle().get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                            sizeof(info), nullptr, nullptr));
        completer.Reply(fidl_clientsuite::RightsResultClassification::WithSuccess(info.rights));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::RightsResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallSendTransferableSignalableEvent(
      CallSendTransferableSignalableEventRequest& request,
      CallSendTransferableSignalableEventCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->SendTransferableSignalableEvent({{.handle = zx::event(request.handle().release())}})
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void CallSendNByteVector(CallSendNByteVectorRequest& request,
                           CallSendNByteVectorCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    std::vector<uint8_t> bytes(request.n(), 0);
    client->SendByteVector({{.vec = std::move(bytes)}})
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void CallSendNHandleVector(CallSendNHandleVectorRequest& request,
                             CallSendNHandleVectorCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    std::vector<zx::event> handles(request.n());
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    client->SendHandleVector({{.vec = std::move(handles)}})
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void CallReceiveByteVector(CallReceiveByteVectorRequest& request,
                             CallReceiveByteVectorCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->ReceiveByteVector().ThenExactlyOnce([completer = completer.ToAsync(),
                                                 client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(fidl_clientsuite::CountResultClassification::WithSuccess(
            static_cast<uint32_t>(result.value().vec().size())));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::CountResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallReceiveHandleVector(CallReceiveHandleVectorRequest& request,
                               CallReceiveHandleVectorCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->ReceiveHandleVector().ThenExactlyOnce([completer = completer.ToAsync(),
                                                   client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(fidl_clientsuite::CountResultClassification::WithSuccess(
            static_cast<uint32_t>(result.value().vec().size())));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::CountResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallSendNByteAndMHandleVectors(
      CallSendNByteAndMHandleVectorsRequest& request,
      CallSendNByteAndMHandleVectorsCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    std::vector<uint8_t> bytes(request.n_bytes(), 0);
    std::vector<zx::event> handles(request.n_handles());
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    client->SendByteAndHandleVectors({{.bytes = std::move(bytes), .handles = std::move(handles)}})
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (result.is_ok()) {
                completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::EmptyResultClassification>(result.error_value()));
              }
            });
  }

  void CallReceiveByteAndHandleVectors(
      CallReceiveByteAndHandleVectorsRequest& request,
      CallReceiveByteAndHandleVectorsCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->ReceiveByteAndHandleVectors().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (result.is_ok()) {
            completer.Reply(fidl_clientsuite::ByteAndHandleCountResultClassification::WithSuccess({{
                .byte_count = static_cast<uint32_t>(result.value().bytes().size()),
                .handle_count = static_cast<uint32_t>(result.value().handles().size()),
            }}));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::ByteAndHandleCountResultClassification>(
                result.error_value()));
          }
        });
  }

  void CallPipelinedChild(CallPipelinedChildRequest& request,
                          CallPipelinedChildCompleter::Sync& completer) override {
    auto endpoints = fidl::CreateEndpoints<fidl_clientsuite::ChildTarget>();
    ZX_ASSERT(endpoints.is_ok());
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    auto open_result = client->OpenChild({{.server_end = std::move(endpoints->server)}});
    if (open_result.is_error()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              open_result.error_value()));
      return;
    }
    auto child_client = fidl::SharedClient(std::move(endpoints->client), dispatcher_);
    child_client->Echo({{.v = request.v()}})
        .ThenExactlyOnce([completer = completer.ToAsync(), client = client.Clone(),
                          child_client = child_client.Clone()](auto& result) mutable {
          if (result.is_ok()) {
            completer.Reply(fidl_clientsuite::NonEmptyResultClassification::WithSuccess(
                {{.some_field = result.value().v()}}));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::NonEmptyResultClassification>(result.error_value()));
          }
        });
  }

  void CallAjarStrictTwoWay(CallAjarStrictTwoWayRequest& request,
                            CallAjarStrictTwoWayCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->StrictTwoWay().ThenExactlyOnce([completer = completer.ToAsync(),
                                            client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallStrictOneWay(CallStrictOneWayRequest& request,
                        CallStrictOneWayCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    auto result = client->StrictOneWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallFlexibleOneWay(CallFlexibleOneWayRequest& request,
                          CallFlexibleOneWayCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    auto result = client->FlexibleOneWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallStrictTwoWay(CallStrictTwoWayRequest& request,
                        CallStrictTwoWayCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->StrictTwoWay().ThenExactlyOnce([completer = completer.ToAsync(),
                                            client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallStrictTwoWayFields(CallStrictTwoWayFieldsRequest& request,
                              CallStrictTwoWayFieldsCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->StrictTwoWayFields().ThenExactlyOnce([completer = completer.ToAsync(),
                                                  client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallStrictTwoWayErr(CallStrictTwoWayErrRequest& request,
                           CallStrictTwoWayErrCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->StrictTwoWayErr().ThenExactlyOnce([completer = completer.ToAsync(),
                                               client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(fidl_clientsuite::EmptyResultWithErrorClassification::WithSuccess(
            ::fidl_clientsuite::Empty()));
      } else if (result.error_value().is_domain_error()) {
        completer.Reply(fidl_clientsuite::EmptyResultWithErrorClassification::WithApplicationError(
            result.error_value().domain_error()));
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::EmptyResultWithErrorClassification>(
            result.error_value().framework_error()));
      }
    });
  }

  void CallStrictTwoWayFieldsErr(CallStrictTwoWayFieldsErrRequest& request,
                                 CallStrictTwoWayFieldsErrCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->StrictTwoWayFieldsErr().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (result.is_ok()) {
            completer.Reply(fidl_clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
                result.value()));
          } else if (result.error_value().is_domain_error()) {
            completer.Reply(
                fidl_clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
                    result.error_value().domain_error()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::NonEmptyResultWithErrorClassification>(
                result.error_value().framework_error()));
          }
        });
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayRequest& request,
                          CallFlexibleTwoWayCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->FlexibleTwoWay().ThenExactlyOnce([completer = completer.ToAsync(),
                                              client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallFlexibleTwoWayFields(CallFlexibleTwoWayFieldsRequest& request,
                                CallFlexibleTwoWayFieldsCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->FlexibleTwoWayFields().ThenExactlyOnce([completer = completer.ToAsync(),
                                                    client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(
            fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
      } else {
        completer.Reply(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
                result.error_value()));
      }
    });
  }

  void CallFlexibleTwoWayErr(CallFlexibleTwoWayErrRequest& request,
                             CallFlexibleTwoWayErrCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->FlexibleTwoWayErr().ThenExactlyOnce([completer = completer.ToAsync(),
                                                 client = client.Clone()](auto& result) mutable {
      if (result.is_ok()) {
        completer.Reply(fidl_clientsuite::EmptyResultWithErrorClassification::WithSuccess(
            ::fidl_clientsuite::Empty()));
      } else if (result.error_value().is_domain_error()) {
        completer.Reply(fidl_clientsuite::EmptyResultWithErrorClassification::WithApplicationError(
            result.error_value().domain_error()));
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::EmptyResultWithErrorClassification>(
            result.error_value().framework_error()));
      }
    });
  }

  void CallFlexibleTwoWayFieldsErr(CallFlexibleTwoWayFieldsErrRequest& request,
                                   CallFlexibleTwoWayFieldsErrCompleter::Sync& completer) override {
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_);
    client->FlexibleTwoWayFieldsErr().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (result.is_ok()) {
            completer.Reply(fidl_clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
                result.value()));
          } else if (result.error_value().is_domain_error()) {
            completer.Reply(
                fidl_clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
                    result.error_value().domain_error()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::NonEmptyResultWithErrorClassification>(
                result.error_value().framework_error()));
          }
        });
  }

  void ReceiveClosedEvents(ReceiveClosedEventsRequest& request,
                           ReceiveClosedEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::AsyncEventHandler<fidl_clientsuite::ClosedTarget> {
     public:
      explicit EventHandler(async_dispatcher_t* dispatcher,
                            fidl::ClientEnd<fidl_clientsuite::ClosedTargetEventReporter> reporter)
          : dispatcher_(dispatcher), reporter_(std::move(reporter)) {}

      // Report an event to the harness.
      void ReportEvent(const fidl_clientsuite::ClosedTargetEventReport& event) {
        auto report_result = reporter_->ReportEvent(event);
        if (report_result.is_error()) {
          ZX_PANIC("Could not report received event: %s",
                   report_result.error_value().lossy_description());
        }
      }

      void OnEventNoPayload() override {
        ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventNoPayload({}));
      }
      void OnEventStructPayload(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventStructPayload>& event) override {
        ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(event));
      }
      void OnEventTablePayload(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventTablePayload>& event) override {
        ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(event));
      }
      void OnEventUnionPayload(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventUnionPayload>& event) override {
        ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(event));
      }
      void OnEventSignalableEvent(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventSignalableEvent>& event) override {
        zx_info_handle_basic_t info;
        ZX_ASSERT(ZX_OK == event.handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                   nullptr, nullptr));
        ReportEvent(
            fidl_clientsuite::ClosedTargetEventReport::WithOnEventSignalableEvent(info.rights));
      }

      void on_fidl_error(fidl::UnbindInfo error) override {
        ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::ClosedTargetEventReport>(
                error.ToError()));

        // Teardown the client when the harness closes the reporter.
        auto waiter = std::make_unique<async::WaitOnce>(reporter_.client_end().channel().get(),
                                                        ZX_CHANNEL_PEER_CLOSED);
        auto waiter_ptr = waiter.get();
        waiter_ptr->Begin(
            dispatcher_,
            [client = std::move(client_), reporter = std::move(reporter_),
             waiter = std::move(waiter)](auto* dispatcher, auto* wait, auto status,
                                         auto* signal) mutable { client.AsyncTeardown(); });
      }

      void SetClient(fidl::SharedClient<fidl_clientsuite::ClosedTarget> client) {
        client_ = std::move(client);
      }

     private:
      async_dispatcher_t* dispatcher_;
      fidl::SharedClient<fidl_clientsuite::ClosedTarget> client_;
      fidl::SyncClient<fidl_clientsuite::ClosedTargetEventReporter> reporter_;
    };

    auto handler = std::make_unique<EventHandler>(dispatcher_, std::move(request.reporter()));
    auto* handler_ptr = handler.get();
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_, std::move(handler));
    handler_ptr->SetClient(std::move(client));
    completer.Reply();
  }

  void ReceiveAjarEvents(ReceiveAjarEventsRequest& request,
                         ReceiveAjarEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::AsyncEventHandler<fidl_clientsuite::AjarTarget> {
     public:
      explicit EventHandler(async_dispatcher_t* dispatcher,
                            fidl::ClientEnd<fidl_clientsuite::AjarTargetEventReporter> reporter)
          : dispatcher_(dispatcher), reporter_(std::move(reporter)) {}

      // Report an event to the harness.
      void ReportEvent(const fidl_clientsuite::AjarTargetEventReport& event) {
        auto report_result = reporter_->ReportEvent(event);
        if (report_result.is_error()) {
          ZX_PANIC("Could not report received event: %s",
                   report_result.error_value().lossy_description());
        }
      }

      void StrictEvent() override {
        ReportEvent(fidl_clientsuite::AjarTargetEventReport::WithStrictEvent({}));
      }

      void FlexibleEvent() override {
        ReportEvent(fidl_clientsuite::AjarTargetEventReport::WithFlexibleEvent({}));
      }

      void handle_unknown_event(
          fidl::UnknownEventMetadata<fidl_clientsuite::AjarTarget> metadata) override {
        ReportEvent(fidl_clientsuite::AjarTargetEventReport::WithUnknownEvent(
            {{.ordinal = metadata.event_ordinal}}));
      }

      void on_fidl_error(fidl::UnbindInfo error) override {
        ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::AjarTargetEventReport>(
                error.ToError()));

        // Teardown the client when the harness closes the reporter.
        auto waiter = std::make_unique<async::WaitOnce>(reporter_.client_end().channel().get(),
                                                        ZX_CHANNEL_PEER_CLOSED);
        auto waiter_ptr = waiter.get();
        waiter_ptr->Begin(
            dispatcher_,
            [client = std::move(client_), reporter = std::move(reporter_),
             waiter = std::move(waiter)](auto* dispatcher, auto* wait, auto status,
                                         auto* signal) mutable { client.AsyncTeardown(); });
      }

      void SetClient(fidl::SharedClient<fidl_clientsuite::AjarTarget> client) {
        client_ = std::move(client);
      }

     private:
      async_dispatcher_t* dispatcher_;
      fidl::SharedClient<fidl_clientsuite::AjarTarget> client_;
      fidl::SyncClient<fidl_clientsuite::AjarTargetEventReporter> reporter_;
    };

    auto handler = std::make_unique<EventHandler>(dispatcher_, std::move(request.reporter()));
    auto* handler_ptr = handler.get();
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_, std::move(handler));
    handler_ptr->SetClient(std::move(client));
    completer.Reply();
  }

  void ReceiveOpenEvents(ReceiveOpenEventsRequest& request,
                         ReceiveOpenEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::AsyncEventHandler<fidl_clientsuite::OpenTarget> {
     public:
      explicit EventHandler(async_dispatcher_t* dispatcher,
                            fidl::ClientEnd<fidl_clientsuite::OpenTargetEventReporter> reporter)
          : dispatcher_(dispatcher), reporter_(std::move(reporter)) {}

      // Report an event to the harness.
      void ReportEvent(const fidl_clientsuite::OpenTargetEventReport& event) {
        auto report_result = reporter_->ReportEvent(event);
        if (report_result.is_error()) {
          ZX_PANIC("Could not report received event: %s",
                   report_result.error_value().lossy_description());
        }
      }

      void StrictEvent() override {
        ReportEvent(fidl_clientsuite::OpenTargetEventReport::WithStrictEvent({}));
      }

      void FlexibleEvent() override {
        ReportEvent(fidl_clientsuite::OpenTargetEventReport::WithFlexibleEvent({}));
      }

      void handle_unknown_event(
          fidl::UnknownEventMetadata<fidl_clientsuite::OpenTarget> metadata) override {
        ReportEvent(fidl_clientsuite::OpenTargetEventReport::WithUnknownEvent(
            {{.ordinal = metadata.event_ordinal}}));
      }

      void on_fidl_error(fidl::UnbindInfo error) override {
        ReportEvent(
            clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::OpenTargetEventReport>(
                error.ToError()));

        // Teardown the client when the harness closes the reporter.
        auto waiter = std::make_unique<async::WaitOnce>(reporter_.client_end().channel().get(),
                                                        ZX_CHANNEL_PEER_CLOSED);
        auto waiter_ptr = waiter.get();
        waiter_ptr->Begin(
            dispatcher_,
            [client = std::move(client_), reporter = std::move(reporter_),
             waiter = std::move(waiter)](auto* dispatcher, auto* wait, auto status,
                                         auto* signal) mutable { client.AsyncTeardown(); });
      }

      void SetClient(fidl::SharedClient<fidl_clientsuite::OpenTarget> client) {
        client_ = std::move(client);
      }

     private:
      async_dispatcher_t* dispatcher_;
      fidl::SharedClient<fidl_clientsuite::OpenTarget> client_;
      fidl::SyncClient<fidl_clientsuite::OpenTargetEventReporter> reporter_;
    };

    auto handler = std::make_unique<EventHandler>(dispatcher_, std::move(request.reporter()));
    auto* handler_ptr = handler.get();
    auto client = fidl::SharedClient(std::move(request.target()), dispatcher_, std::move(handler));
    handler_ptr->SetClient(std::move(client));
    completer.Reply();
  }

  void CreateClosedClientSession(CreateClosedClientSessionRequest& request,
                                 CreateClosedClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request.session()),
                     std::make_unique<ClosedClientSessionServer>(
                         dispatcher_, std::move(request.target()), std::move(request.reporter())));
    completer.Reply();
  }

  void CreateOpenClientSession(CreateOpenClientSessionRequest& request,
                               CreateOpenClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request.session()),
                     std::make_unique<OpenClientSessionServer>(
                         dispatcher_, std::move(request.target()), std::move(request.reporter())));
    completer.Reply();
  }

 private:
  async_dispatcher_t* dispatcher_;
};

int main(int argc, const char** argv) {
  std::cout << "CPP async client: main" << std::endl;
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);

  auto outgoing = component::OutgoingDirectory(loop.dispatcher());
  ZX_ASSERT(outgoing.ServeFromStartupInfo().is_ok());
  auto result = outgoing.AddProtocol<fidl_clientsuite::Runner>(
      std::make_unique<RunnerServer>(loop.dispatcher()));
  ZX_ASSERT(result.is_ok());

  std::cout << "CPP async client: ready!" << std::endl;
  return loop.Run();
}
