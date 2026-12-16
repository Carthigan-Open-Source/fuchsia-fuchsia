// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/common_types.h>
#include <fidl/fidl.clientsuite/cpp/markers.h>
#include <fidl/fidl.clientsuite/cpp/wire_messaging.h>
#include <fidl/fidl.clientsuite/cpp/wire_types.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/wait.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fidl/cpp/wire/internal/transport.h>
#include <lib/fidl/cpp/wire/internal/transport_channel.h>
#include <lib/fidl/cpp/wire_natural_conversions.h>

#include <iostream>
#include <memory>
#include <vector>

#include "src/tests/fidl/dynsuite/client_suite/runners/cpp_util/error_util.h"

namespace {

class ClosedClientSessionServer : public fidl::WireServer<fidl_clientsuite::ClosedClientSession> {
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
    client_->TwoWayNoPayload().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client_.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                ::fidl_clientsuite::wire::Empty()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::EmptyResultClassification>(result));
          }
        });
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadCompleter::Sync& completer) override {
    client_->TwoWayStructPayload().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client_.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(
                fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::NonEmptyResultClassification>(result));
          }
        });
  }

  void CallOneWayNoRequest(CallOneWayNoRequestCompleter::Sync& completer) override {
    auto result = client_->OneWayNoRequest();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallSendNByteVector(CallSendNByteVectorRequestView request,
                           CallSendNByteVectorCompleter::Sync& completer) override {
    std::vector<uint8_t> bytes(request->n, 0);
    client_->SendByteVector(fidl::VectorView<uint8_t>::FromExternal(bytes))
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client_.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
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

  class EventHandler : public fidl::WireAsyncEventHandler<fidl_clientsuite::ClosedTarget> {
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
        ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventStructPayload>* event) override {
      ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(
          fidl::ToNatural(*event)));
    }
    void OnEventTablePayload(
        ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventTablePayload>* event) override {
      ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(
          fidl::ToNatural(*event)));
    }
    void OnEventUnionPayload(
        ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventUnionPayload>* event) override {
      ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(
          fidl::ToNatural(*event)));
    }
    void OnEventSignalableEvent(
        ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventSignalableEvent>* event)
        override {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK == event->handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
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
  fidl::WireSharedClient<fidl_clientsuite::ClosedTarget> client_;
};

class OpenClientSessionServer : public fidl::WireServer<fidl_clientsuite::OpenClientSession> {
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
    client_->StrictTwoWay().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client_.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                ::fidl_clientsuite::wire::Empty()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::EmptyResultClassification>(result));
          }
        });
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayCompleter::Sync& completer) override {
    client_->FlexibleTwoWay().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client_.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                ::fidl_clientsuite::wire::Empty()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::EmptyResultClassification>(result));
          }
        });
  }

  void CallStrictOneWay(CallStrictOneWayCompleter::Sync& completer) override {
    auto result = client_->StrictOneWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallFlexibleOneWay(CallFlexibleOneWayCompleter::Sync& completer) override {
    auto result = client_->FlexibleOneWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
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

  class EventHandler : public fidl::WireAsyncEventHandler<fidl_clientsuite::OpenTarget> {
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
  fidl::WireSharedClient<fidl_clientsuite::OpenTarget> client_;
};

}  // namespace

class RunnerServer : public fidl::WireServer<fidl_clientsuite::Runner> {
 public:
  explicit RunnerServer(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void GetVersion(GetVersionCompleter::Sync& completer) override {
    completer.Reply(fidl_clientsuite::kClientSuiteVersion);
  }

  void IsTestEnabled(IsTestEnabledRequestView request,
                     IsTestEnabledCompleter::Sync& completer) override {
    switch (request->test) {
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
    fidl::Arena arena;
    completer.Reply(fidl_clientsuite::wire::BindingsProperties::Builder(arena)
                        .io_style(fidl_clientsuite::IoStyle::kAsync)
                        .Build());
  }

  void CallTwoWayNoPayload(CallTwoWayNoPayloadRequestView request,
                           CallTwoWayNoPayloadCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayNoPayload().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                ::fidl_clientsuite::wire::Empty()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::EmptyResultClassification>(result));
          }
        });
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadRequestView request,
                               CallTwoWayStructPayloadCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayStructPayload().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(
                fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::NonEmptyResultClassification>(result));
          }
        });
  }

  void CallTwoWayTablePayload(CallTwoWayTablePayloadRequestView request,
                              CallTwoWayTablePayloadCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayTablePayload().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            fidl::Arena arena;
            auto builder = fidl_clientsuite::wire::TablePayload::Builder(arena);
            if (result.value().has_some_field()) {
              builder.some_field(result.value().some_field());
            }
            auto table = builder.Build();
            completer.Reply(fidl_clientsuite::wire::TableResultClassification::WithSuccess(
                fidl::ObjectView<fidl_clientsuite::wire::TablePayload>::FromExternal(&table)));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::TableResultClassification>(result));
          }
        });
  }

  void CallTwoWayUnionPayload(CallTwoWayUnionPayloadRequestView request,
                              CallTwoWayUnionPayloadCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayUnionPayload().ThenExactlyOnce([completer = completer.ToAsync(),
                                                  client = client.Clone()](auto& result) mutable {
      if (clienttest_util::IsOk(result)) {
        completer.Reply(fidl_clientsuite::wire::UnionResultClassification::WithSuccess(
            fidl::ObjectView<fidl_clientsuite::wire::UnionPayload>::FromExternal(&result.value())));
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::wire::UnionResultClassification>(result));
      }
    });
  }

  void CallTwoWayStructPayloadErr(CallTwoWayStructPayloadErrRequestView request,
                                  CallTwoWayStructPayloadErrCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayStructPayloadErr().ThenExactlyOnce([completer = completer.ToAsync(),
                                                      client =
                                                          client.Clone()](auto& result) mutable {
      if (clienttest_util::IsOk(result)) {
        if (result.value().is_ok()) {
          completer.Reply(
              fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithSuccess(
                  *result.value().value()));
        } else {
          completer.Reply(
              fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithApplicationError(
                  result.value().error_value()));
        }
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::wire::NonEmptyResultWithErrorClassification>(result));
      }
    });
  }

  void CallTwoWayStructRequest(CallTwoWayStructRequestRequestView request,
                               CallTwoWayStructRequestCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayStructRequest(request->request.some_field)
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
              }
            });
  }

  void CallTwoWayTableRequest(CallTwoWayTableRequestRequestView request,
                              CallTwoWayTableRequestCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayTableRequest(request->request)
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
              }
            });
  }

  void CallTwoWayUnionRequest(CallTwoWayUnionRequestRequestView request,
                              CallTwoWayUnionRequestCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->TwoWayUnionRequest(request->request)
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
              }
            });
  }

  void CallOneWayNoRequest(CallOneWayNoRequestRequestView request,
                           CallOneWayNoRequestCompleter::Sync& completer) override {
    auto client = fidl::WireClient(std::move(request->target), dispatcher_);
    auto result = client->OneWayNoRequest();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallOneWayStructRequest(CallOneWayStructRequestRequestView request,
                               CallOneWayStructRequestCompleter::Sync& completer) override {
    auto client = fidl::WireClient(std::move(request->target), dispatcher_);
    auto result = client->OneWayStructRequest(request->request.some_field);
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallOneWayTableRequest(CallOneWayTableRequestRequestView request,
                              CallOneWayTableRequestCompleter::Sync& completer) override {
    auto client = fidl::WireClient(std::move(request->target), dispatcher_);
    auto result = client->OneWayTableRequest(request->request);
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallOneWayUnionRequest(CallOneWayUnionRequestRequestView request,
                              CallOneWayUnionRequestCompleter::Sync& completer) override {
    auto client = fidl::WireClient(std::move(request->target), dispatcher_);
    auto result = client->OneWayUnionRequest(request->request);
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallReceivePlainHandle(CallReceivePlainHandleRequestView request,
                              CallReceivePlainHandleCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->ReceivePlainHandle().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            zx_info_handle_basic_t info;
            ZX_ASSERT(ZX_OK == result.value().handle.get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                              sizeof(info), nullptr, nullptr));
            completer.Reply(
                fidl_clientsuite::wire::RightsResultClassification::WithSuccess(info.rights));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::RightsResultClassification>(result));
          }
        });
  }

  void CallReceiveSignalableEvent(CallReceiveSignalableEventRequestView request,
                                  CallReceiveSignalableEventCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->ReceiveSignalableEvent().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            zx_info_handle_basic_t info;
            ZX_ASSERT(ZX_OK == result.value().handle.get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                              sizeof(info), nullptr, nullptr));
            completer.Reply(
                fidl_clientsuite::wire::RightsResultClassification::WithSuccess(info.rights));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::RightsResultClassification>(result));
          }
        });
  }

  void CallSendTransferableSignalableEvent(
      CallSendTransferableSignalableEventRequestView request,
      CallSendTransferableSignalableEventCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->SendTransferableSignalableEvent(zx::event(request->handle.release()))
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
              }
            });
  }

  void CallSendNByteVector(CallSendNByteVectorRequestView request,
                           CallSendNByteVectorCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    std::vector<uint8_t> bytes(request->n, 0);
    client->SendByteVector(fidl::VectorView<uint8_t>::FromExternal(bytes))
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
              }
            });
  }

  void CallSendNHandleVector(CallSendNHandleVectorRequestView request,
                             CallSendNHandleVectorCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    std::vector<zx::event> handles(request->n);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    client->SendHandleVector(fidl::VectorView<zx::event>::FromExternal(handles))
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
              }
            });
  }

  void CallReceiveByteVector(CallReceiveByteVectorRequestView request,
                             CallReceiveByteVectorCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->ReceiveByteVector().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::CountResultClassification::WithSuccess(
                static_cast<uint32_t>(result.value().vec.size())));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::CountResultClassification>(result));
          }
        });
  }

  void CallReceiveHandleVector(CallReceiveHandleVectorRequestView request,
                               CallReceiveHandleVectorCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->ReceiveHandleVector().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::CountResultClassification::WithSuccess(
                static_cast<uint32_t>(result.value().vec.size())));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::CountResultClassification>(result));
          }
        });
  }

  void CallSendNByteAndMHandleVectors(
      CallSendNByteAndMHandleVectorsRequestView request,
      CallSendNByteAndMHandleVectorsCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    std::vector<uint8_t> bytes(request->n_bytes, 0);
    std::vector<zx::event> handles(request->n_handles);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    client
        ->SendByteAndHandleVectors(fidl::VectorView<uint8_t>::FromExternal(bytes),
                                   fidl::VectorView<zx::event>::FromExternal(handles))
        .ThenExactlyOnce(
            [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
              if (clienttest_util::IsOk(result)) {
                completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                    ::fidl_clientsuite::wire::Empty()));
              } else {
                completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                                fidl_clientsuite::wire::EmptyResultClassification>(result));
              }
            });
  }

  void CallReceiveByteAndHandleVectors(
      CallReceiveByteAndHandleVectorsRequestView request,
      CallReceiveByteAndHandleVectorsCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->ReceiveByteAndHandleVectors().ThenExactlyOnce([completer = completer.ToAsync(),
                                                           client = client.Clone()](
                                                              auto& result) mutable {
      if (clienttest_util::IsOk(result)) {
        fidl_clientsuite::wire::ByteAndHandleCount counts{
            .byte_count = static_cast<uint32_t>(result.value().bytes.size()),
            .handle_count = static_cast<uint32_t>(result.value().handles.size()),
        };
        completer.Reply(fidl_clientsuite::wire::ByteAndHandleCountResultClassification::WithSuccess(
            fidl::ObjectView<fidl_clientsuite::wire::ByteAndHandleCount>::FromExternal(&counts)));
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::wire::ByteAndHandleCountResultClassification>(result));
      }
    });
  }

  void CallPipelinedChild(CallPipelinedChildRequestView request,
                          CallPipelinedChildCompleter::Sync& completer) override {
    auto endpoints = fidl::CreateEndpoints<fidl_clientsuite::ChildTarget>();
    ZX_ASSERT(endpoints.is_ok());
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    auto open_result = client->OpenChild(std::move(endpoints->server));
    if (!clienttest_util::IsOk(open_result)) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::NonEmptyResultClassification>(open_result));
      return;
    }
    auto child_client = fidl::WireSharedClient(std::move(endpoints->client), dispatcher_);
    child_client->Echo(request->v)
        .ThenExactlyOnce([completer = completer.ToAsync(), client = client.Clone(),
                          child_client = child_client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(
                fidl_clientsuite::wire::NonEmptyPayload{.some_field = result.value().v}));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::NonEmptyResultClassification>(result));
          }
        });
  }

  void CallAjarStrictTwoWay(CallAjarStrictTwoWayRequestView request,
                            CallAjarStrictTwoWayCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->StrictTwoWay().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                ::fidl_clientsuite::wire::Empty()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::EmptyResultClassification>(result));
          }
        });
  }

  void CallStrictOneWay(CallStrictOneWayRequestView request,
                        CallStrictOneWayCompleter::Sync& completer) override {
    auto client = fidl::WireClient(std::move(request->target), dispatcher_);
    auto result = client->StrictOneWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallFlexibleOneWay(CallFlexibleOneWayRequestView request,
                          CallFlexibleOneWayCompleter::Sync& completer) override {
    auto client = fidl::WireClient(std::move(request->target), dispatcher_);
    auto result = client->FlexibleOneWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallStrictTwoWay(CallStrictTwoWayRequestView request,
                        CallStrictTwoWayCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->StrictTwoWay().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                ::fidl_clientsuite::wire::Empty()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::EmptyResultClassification>(result));
          }
        });
  }

  void CallStrictTwoWayFields(CallStrictTwoWayFieldsRequestView request,
                              CallStrictTwoWayFieldsCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->StrictTwoWayFields().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(
                fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::NonEmptyResultClassification>(result));
          }
        });
  }

  void CallStrictTwoWayErr(CallStrictTwoWayErrRequestView request,
                           CallStrictTwoWayErrCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->StrictTwoWayErr().ThenExactlyOnce([completer = completer.ToAsync(),
                                               client = client.Clone()](auto& result) mutable {
      if (clienttest_util::IsOk(result)) {
        if (result.value().is_ok()) {
          completer.Reply(fidl_clientsuite::wire::EmptyResultWithErrorClassification::WithSuccess(
              ::fidl_clientsuite::wire::Empty()));
        } else {
          completer.Reply(
              fidl_clientsuite::wire::EmptyResultWithErrorClassification::WithApplicationError(
                  result.value().error_value()));
        }
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::wire::EmptyResultWithErrorClassification>(result));
      }
    });
  }

  void CallStrictTwoWayFieldsErr(CallStrictTwoWayFieldsErrRequestView request,
                                 CallStrictTwoWayFieldsErrCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->StrictTwoWayFieldsErr().ThenExactlyOnce([completer = completer.ToAsync(),
                                                     client =
                                                         client.Clone()](auto& result) mutable {
      if (clienttest_util::IsOk(result)) {
        if (result.value().is_ok()) {
          completer.Reply(
              fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithSuccess(
                  *result.value().value()));
        } else {
          completer.Reply(
              fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithApplicationError(
                  result.value().error_value()));
        }
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::wire::NonEmptyResultWithErrorClassification>(result));
      }
    });
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayRequestView request,
                          CallFlexibleTwoWayCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->FlexibleTwoWay().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
                ::fidl_clientsuite::wire::Empty()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::EmptyResultClassification>(result));
          }
        });
  }

  void CallFlexibleTwoWayFields(CallFlexibleTwoWayFieldsRequestView request,
                                CallFlexibleTwoWayFieldsCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->FlexibleTwoWayFields().ThenExactlyOnce(
        [completer = completer.ToAsync(), client = client.Clone()](auto& result) mutable {
          if (clienttest_util::IsOk(result)) {
            completer.Reply(
                fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
          } else {
            completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                            fidl_clientsuite::wire::NonEmptyResultClassification>(result));
          }
        });
  }

  void CallFlexibleTwoWayErr(CallFlexibleTwoWayErrRequestView request,
                             CallFlexibleTwoWayErrCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->FlexibleTwoWayErr().ThenExactlyOnce([completer = completer.ToAsync(),
                                                 client = client.Clone()](auto& result) mutable {
      if (clienttest_util::IsOk(result)) {
        if (result.value().is_ok()) {
          completer.Reply(fidl_clientsuite::wire::EmptyResultWithErrorClassification::WithSuccess(
              ::fidl_clientsuite::wire::Empty()));
        } else {
          completer.Reply(
              fidl_clientsuite::wire::EmptyResultWithErrorClassification::WithApplicationError(
                  result.value().error_value()));
        }
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::wire::EmptyResultWithErrorClassification>(result));
      }
    });
  }

  void CallFlexibleTwoWayFieldsErr(CallFlexibleTwoWayFieldsErrRequestView request,
                                   CallFlexibleTwoWayFieldsErrCompleter::Sync& completer) override {
    auto client = fidl::WireSharedClient(std::move(request->target), dispatcher_);
    client->FlexibleTwoWayFieldsErr().ThenExactlyOnce([completer = completer.ToAsync(),
                                                       client =
                                                           client.Clone()](auto& result) mutable {
      if (clienttest_util::IsOk(result)) {
        if (result.value().is_ok()) {
          completer.Reply(
              fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithSuccess(
                  *result.value().value()));
        } else {
          completer.Reply(
              fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithApplicationError(
                  result.value().error_value()));
        }
      } else {
        completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                        fidl_clientsuite::wire::NonEmptyResultWithErrorClassification>(result));
      }
    });
  }

  void ReceiveClosedEvents(ReceiveClosedEventsRequestView request,
                           ReceiveClosedEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::WireAsyncEventHandler<fidl_clientsuite::ClosedTarget> {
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
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventStructPayload>* event)
          override {
        ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(
            fidl::ToNatural(*event)));
      }
      void OnEventTablePayload(
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventTablePayload>* event)
          override {
        ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(
            fidl::ToNatural(*event)));
      }
      void OnEventUnionPayload(
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventUnionPayload>* event)
          override {
        ReportEvent(fidl_clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(
            fidl::ToNatural(*event)));
      }
      void OnEventSignalableEvent(
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventSignalableEvent>* event)
          override {
        zx_info_handle_basic_t info;
        ZX_ASSERT(ZX_OK == event->handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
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

      void SetClient(fidl::WireSharedClient<fidl_clientsuite::ClosedTarget> client) {
        client_ = std::move(client);
      }

     private:
      async_dispatcher_t* dispatcher_;
      fidl::WireSharedClient<fidl_clientsuite::ClosedTarget> client_;
      fidl::SyncClient<fidl_clientsuite::ClosedTargetEventReporter> reporter_;
    };

    auto handler = std::make_unique<EventHandler>(dispatcher_, std::move(request->reporter));
    auto* handler_ptr = handler.get();
    auto client =
        fidl::WireSharedClient(std::move(request->target), dispatcher_, std::move(handler));
    handler_ptr->SetClient(std::move(client));
    completer.Reply();
  }

  void ReceiveAjarEvents(ReceiveAjarEventsRequestView request,
                         ReceiveAjarEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::WireAsyncEventHandler<fidl_clientsuite::AjarTarget> {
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

      void SetClient(fidl::WireSharedClient<fidl_clientsuite::AjarTarget> client) {
        client_ = std::move(client);
      }

     private:
      async_dispatcher_t* dispatcher_;
      fidl::WireSharedClient<fidl_clientsuite::AjarTarget> client_;
      fidl::SyncClient<fidl_clientsuite::AjarTargetEventReporter> reporter_;
    };

    auto handler = std::make_unique<EventHandler>(dispatcher_, std::move(request->reporter));
    auto* handler_ptr = handler.get();
    auto client =
        fidl::WireSharedClient(std::move(request->target), dispatcher_, std::move(handler));
    handler_ptr->SetClient(std::move(client));
    completer.Reply();
  }

  void ReceiveOpenEvents(ReceiveOpenEventsRequestView request,
                         ReceiveOpenEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::WireAsyncEventHandler<fidl_clientsuite::OpenTarget> {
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

      void SetClient(fidl::WireSharedClient<fidl_clientsuite::OpenTarget> client) {
        client_ = std::move(client);
      }

     private:
      async_dispatcher_t* dispatcher_;
      fidl::WireSharedClient<fidl_clientsuite::OpenTarget> client_;
      fidl::SyncClient<fidl_clientsuite::OpenTargetEventReporter> reporter_;
    };

    auto handler = std::make_unique<EventHandler>(dispatcher_, std::move(request->reporter));
    auto* handler_ptr = handler.get();
    auto client =
        fidl::WireSharedClient(std::move(request->target), dispatcher_, std::move(handler));
    handler_ptr->SetClient(std::move(client));
    completer.Reply();
  }

  void CreateClosedClientSession(CreateClosedClientSessionRequestView request,
                                 CreateClosedClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request->session),
                     std::make_unique<ClosedClientSessionServer>(
                         dispatcher_, std::move(request->target), std::move(request->reporter)));
    completer.Reply();
  }

  void CreateOpenClientSession(CreateOpenClientSessionRequestView request,
                               CreateOpenClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request->session),
                     std::make_unique<OpenClientSessionServer>(
                         dispatcher_, std::move(request->target), std::move(request->reporter)));
    completer.Reply();
  }

 private:
  async_dispatcher_t* dispatcher_;
};

int main(int argc, const char** argv) {
  std::cout << "CPP wire async client: main" << std::endl;
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);

  auto outgoing = component::OutgoingDirectory(loop.dispatcher());
  ZX_ASSERT(outgoing.ServeFromStartupInfo().is_ok());
  auto result = outgoing.AddProtocol<fidl_clientsuite::Runner>(
      std::make_unique<RunnerServer>(loop.dispatcher()));
  ZX_ASSERT(result.is_ok());

  std::cout << "CPP wire async client: ready!" << std::endl;
  return loop.Run();
}
