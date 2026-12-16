// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>

#include <iostream>
#include <memory>
#include <optional>
#include <thread>
#include <vector>

#include "fidl/fidl.clientsuite/cpp/natural_types.h"
#include "src/tests/fidl/dynsuite/client_suite/runners/cpp_util/error_util.h"

namespace {

class ClosedClientSessionServer : public fidl::Server<fidl_clientsuite::ClosedClientSession> {
 public:
  explicit ClosedClientSessionServer(fidl::ClientEnd<fidl_clientsuite::ClosedTarget> target)
      : client_(std::in_place, std::move(target)) {}

  void CallTwoWayNoPayload(CallTwoWayNoPayloadCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->TwoWayNoPayload();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->TwoWayStructPayload();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallOneWayNoRequest(CallOneWayNoRequestCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->OneWayNoRequest();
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
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    std::vector<uint8_t> bytes(request.n(), 0);
    auto result = (*client_)->SendByteVector({{.vec = std::move(bytes)}});
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void Close(CloseCompleter::Sync& completer) override {
    client_.reset();
    completer.Reply();
  }

 private:
  std::optional<fidl::SyncClient<fidl_clientsuite::ClosedTarget>> client_;
};

class OpenClientSessionServer : public fidl::Server<fidl_clientsuite::OpenClientSession> {
 public:
  explicit OpenClientSessionServer(fidl::ClientEnd<fidl_clientsuite::OpenTarget> target)
      : client_(std::in_place, std::move(target)) {}

  void CallStrictTwoWay(CallStrictTwoWayCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->StrictTwoWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->FlexibleTwoWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallStrictOneWay(CallStrictOneWayCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->StrictOneWay();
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
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->FlexibleOneWay();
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
    client_.reset();
    completer.Reply();
  }

 private:
  std::optional<fidl::SyncClient<fidl_clientsuite::OpenTarget>> client_;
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
      // TODO(https://fxbug.dev/42080225): Should validate that event txid is 0.
      case fidl_clientsuite::Test::kReceiveEventUnexpectedTxid:
      // TODO(https://fxbug.dev/42083366): Should reject flexible unknown-method response with
      // strict dynamic flag.
      case fidl_clientsuite::Test::kTwoWayFlexibleSendMismatchedStrictnessUnknownMethodResponse:
      case fidl_clientsuite::Test::
          kTwoWayFlexibleErrorSyntaxSendMismatchedStrictnessUnknownMethodResponse:
      // Sync two-way calls use zx_channel_call, which ignores txid == 0 epitaphs and returns
      // ZX_ERR_PEER_CLOSED.
      case fidl_clientsuite::Test::kReceiveEpitaphDuringTwoWayCallOk:
      case fidl_clientsuite::Test::kReceiveEpitaphDuringTwoWayCallError:
      case fidl_clientsuite::Test::kReceiveEpitaphBeforeTwoWayCall:
      // Sync HandleOneEvent borrows the channel and returns the epitaph error without closing the
      // underlying channel handle.
      case fidl_clientsuite::Test::kReceiveEpitaphClosesImmediatelyIgnoringTrailingMessages:
      // C++ IncomingHeaderAndMessage only validates epitaph txid == 0 and magic number; it does
      // not validate byte length (24), 0 handles, zero padding, or the V2 at-rest flag.
      case fidl_clientsuite::Test::kReceiveEpitaphTooShort:
      case fidl_clientsuite::Test::kReceiveEpitaphExtraBytes:
      case fidl_clientsuite::Test::kReceiveEpitaphWithHandle:
      case fidl_clientsuite::Test::kReceiveEpitaphNonZeroPadding:
      case fidl_clientsuite::Test::kReceiveEpitaphV1:
      // C++ sync HandleOneEvent uses a statically sized IncomingEventsStorage<OpenTarget> buffer
      // (24 bytes / 0 handles), so unknown flexible events with payloads or handles fail with
      // kErrorSyncEventBufferTooSmall.
      case fidl_clientsuite::Test::kUnknownFlexibleEventWithPayloadAndHandlesOpenProtocol:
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
        fidl_clientsuite::BindingsProperties().io_style(fidl_clientsuite::IoStyle::kSync));
  }

  void CallTwoWayNoPayload(CallTwoWayNoPayloadRequest& request,
                           CallTwoWayNoPayloadCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayNoPayload();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadRequest& request,
                               CallTwoWayStructPayloadCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayStructPayload();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallTwoWayTablePayload(CallTwoWayTablePayloadRequest& request,
                              CallTwoWayTablePayloadCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayTablePayload();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::TableResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::TableResultClassification>(
              result.error_value()));
    }
  }

  void CallTwoWayUnionPayload(CallTwoWayUnionPayloadRequest& request,
                              CallTwoWayUnionPayloadCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayUnionPayload();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::UnionResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::UnionResultClassification>(
              result.error_value()));
    }
  }

  void CallTwoWayStructPayloadErr(CallTwoWayStructPayloadErrRequest& request,
                                  CallTwoWayStructPayloadErrCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayStructPayloadErr();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(result.value()));
    } else if (result.error_value().is_domain_error()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
          result.error_value().domain_error()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::NonEmptyResultWithErrorClassification>(
          result.error_value().framework_error()));
    }
  }

  void CallTwoWayStructRequest(CallTwoWayStructRequestRequest& request,
                               CallTwoWayStructRequestCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayStructRequest(request.request());
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallTwoWayTableRequest(CallTwoWayTableRequestRequest& request,
                              CallTwoWayTableRequestCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayTableRequest(request.request());
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallTwoWayUnionRequest(CallTwoWayUnionRequestRequest& request,
                              CallTwoWayUnionRequestCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->TwoWayUnionRequest(request.request());
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallOneWayNoRequest(CallOneWayNoRequestRequest& request,
                           CallOneWayNoRequestCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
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
    auto client = fidl::SyncClient(std::move(request.target()));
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
    auto client = fidl::SyncClient(std::move(request.target()));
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
    auto client = fidl::SyncClient(std::move(request.target()));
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
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->ReceivePlainHandle();
    if (result.is_ok()) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK == result.value().handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                          nullptr, nullptr));
      completer.Reply(fidl_clientsuite::RightsResultClassification::WithSuccess(info.rights));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::RightsResultClassification>(
              result.error_value()));
    }
  }

  void CallReceiveSignalableEvent(CallReceiveSignalableEventRequest& request,
                                  CallReceiveSignalableEventCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->ReceiveSignalableEvent();
    if (result.is_ok()) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK == result.value().handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                          nullptr, nullptr));
      completer.Reply(fidl_clientsuite::RightsResultClassification::WithSuccess(info.rights));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::RightsResultClassification>(
              result.error_value()));
    }
  }

  void CallSendTransferableSignalableEvent(
      CallSendTransferableSignalableEventRequest& request,
      CallSendTransferableSignalableEventCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->SendTransferableSignalableEvent(
        {{.handle = zx::event(request.handle().release())}});
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallSendNByteVector(CallSendNByteVectorRequest& request,
                           CallSendNByteVectorCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    std::vector<uint8_t> bytes(request.n(), 0);
    auto result = client->SendByteVector({{.vec = std::move(bytes)}});
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallSendNHandleVector(CallSendNHandleVectorRequest& request,
                             CallSendNHandleVectorCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    std::vector<zx::event> handles(request.n());
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    auto result = client->SendHandleVector({{.vec = std::move(handles)}});
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallReceiveByteVector(CallReceiveByteVectorRequest& request,
                             CallReceiveByteVectorCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->ReceiveByteVector();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(result.value().vec().size())));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::CountResultClassification>(
              result.error_value()));
    }
  }

  void CallReceiveHandleVector(CallReceiveHandleVectorRequest& request,
                               CallReceiveHandleVectorCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->ReceiveHandleVector();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(result.value().vec().size())));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::CountResultClassification>(
              result.error_value()));
    }
  }

  void CallSendNByteAndMHandleVectors(
      CallSendNByteAndMHandleVectorsRequest& request,
      CallSendNByteAndMHandleVectorsCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    std::vector<uint8_t> bytes(request.n_bytes(), 0);
    std::vector<zx::event> handles(request.n_handles());
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    auto result = client->SendByteAndHandleVectors(
        {{.bytes = std::move(bytes), .handles = std::move(handles)}});
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallReceiveByteAndHandleVectors(
      CallReceiveByteAndHandleVectorsRequest& request,
      CallReceiveByteAndHandleVectorsCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->ReceiveByteAndHandleVectors();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::ByteAndHandleCountResultClassification::WithSuccess({{
          .byte_count = static_cast<uint32_t>(result.value().bytes().size()),
          .handle_count = static_cast<uint32_t>(result.value().handles().size()),
      }}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<
              fidl_clientsuite::ByteAndHandleCountResultClassification>(result.error_value()));
    }
  }

  void CallPipelinedChild(CallPipelinedChildRequest& request,
                          CallPipelinedChildCompleter::Sync& completer) override {
    auto endpoints = fidl::CreateEndpoints<fidl_clientsuite::ChildTarget>();
    ZX_ASSERT(endpoints.is_ok());
    auto client = fidl::SyncClient(std::move(request.target()));
    auto open_result = client->OpenChild({{.server_end = std::move(endpoints->server)}});
    if (open_result.is_error()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              open_result.error_value()));
      return;
    }
    auto child_client = fidl::SyncClient(std::move(endpoints->client));
    auto echo_result = child_client->Echo({{.v = request.v()}});
    if (echo_result.is_ok()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultClassification::WithSuccess(
          {{.some_field = echo_result.value().v()}}));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              echo_result.error_value()));
    }
  }

  void CallAjarStrictTwoWay(CallAjarStrictTwoWayRequest& request,
                            CallAjarStrictTwoWayCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->StrictTwoWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallStrictOneWay(CallStrictOneWayRequest& request,
                        CallStrictOneWayCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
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
    auto client = fidl::SyncClient(std::move(request.target()));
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
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->StrictTwoWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallStrictTwoWayFields(CallStrictTwoWayFieldsRequest& request,
                              CallStrictTwoWayFieldsCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->StrictTwoWayFields();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallStrictTwoWayErr(CallStrictTwoWayErrRequest& request,
                           CallStrictTwoWayErrCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->StrictTwoWayErr();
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
  }

  void CallStrictTwoWayFieldsErr(CallStrictTwoWayFieldsErrRequest& request,
                                 CallStrictTwoWayFieldsErrCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->StrictTwoWayFieldsErr();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(result.value()));
    } else if (result.error_value().is_domain_error()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
          result.error_value().domain_error()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::NonEmptyResultWithErrorClassification>(
          result.error_value().framework_error()));
    }
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayRequest& request,
                          CallFlexibleTwoWayCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->FlexibleTwoWay();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::EmptyResultClassification::WithSuccess(::fidl_clientsuite::Empty()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::EmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallFlexibleTwoWayFields(CallFlexibleTwoWayFieldsRequest& request,
                                CallFlexibleTwoWayFieldsCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->FlexibleTwoWayFields();
    if (result.is_ok()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::NonEmptyResultClassification>(
              result.error_value()));
    }
  }

  void CallFlexibleTwoWayErr(CallFlexibleTwoWayErrRequest& request,
                             CallFlexibleTwoWayErrCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->FlexibleTwoWayErr();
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
  }

  void CallFlexibleTwoWayFieldsErr(CallFlexibleTwoWayFieldsErrRequest& request,
                                   CallFlexibleTwoWayFieldsErrCompleter::Sync& completer) override {
    auto client = fidl::SyncClient(std::move(request.target()));
    auto result = client->FlexibleTwoWayFieldsErr();
    if (result.is_ok()) {
      completer.Reply(
          fidl_clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(result.value()));
    } else if (result.error_value().is_domain_error()) {
      completer.Reply(fidl_clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
          result.error_value().domain_error()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::NonEmptyResultWithErrorClassification>(
          result.error_value().framework_error()));
    }
  }

  void ReceiveClosedEvents(ReceiveClosedEventsRequest& request,
                           ReceiveClosedEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::SyncEventHandler<fidl_clientsuite::ClosedTarget> {
     public:
      void OnEventNoPayload() override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventNoPayload({});
      }
      void OnEventStructPayload(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventStructPayload>& event) override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(event);
      }
      void OnEventTablePayload(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventTablePayload>& event) override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(event);
      }
      void OnEventUnionPayload(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventUnionPayload>& event) override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(event);
      }
      void OnEventSignalableEvent(
          fidl::Event<fidl_clientsuite::ClosedTarget::OnEventSignalableEvent>& event) override {
        zx_info_handle_basic_t info;
        ZX_ASSERT(ZX_OK == event.handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                   nullptr, nullptr));
        received_event =
            fidl_clientsuite::ClosedTargetEventReport::WithOnEventSignalableEvent(info.rights);
      }

      std::optional<fidl_clientsuite::ClosedTargetEventReport> received_event;
    };

    std::thread([client = fidl::SyncClient(std::move(request.target())),
                 reporter = fidl::SyncClient(std::move(request.reporter()))]() mutable {
      while (true) {
        EventHandler event_handler;
        auto handle_result = client.HandleOneEvent(event_handler);
        if (!clienttest_util::IsOk(handle_result)) {
          event_handler.received_event =
              clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::ClosedTargetEventReport>(
                  handle_result);
        }
        ZX_ASSERT(event_handler.received_event.has_value());
        auto report_result = reporter->ReportEvent(event_handler.received_event.value());
        if (report_result.is_error()) {
          ZX_PANIC("Could not report received event: %s",
                   report_result.error_value().lossy_description());
        }

        // If we got any error other than UnknownInteraction, we can stop
        // reporting events. However we want to keep the thread open until the
        // reporter closes so that the test case has the ability to
        // differentiate between the channel being closed due to the error vs
        // due to the channel going out of scope.
        if (!clienttest_util::IsOk(handle_result) &&
            handle_result.reason() != fidl::Reason::kUnknownMethod) {
          auto wait_status = reporter.client_end().channel().wait_one(
              ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), nullptr);
          ZX_ASSERT(wait_status == ZX_OK);
          break;
        }
      }
    }).detach();
    completer.Reply();
  }

  void ReceiveAjarEvents(ReceiveAjarEventsRequest& request,
                         ReceiveAjarEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::SyncEventHandler<fidl_clientsuite::AjarTarget> {
      void StrictEvent() override {
        ZX_ASSERT(!received_event.has_value());
        received_event = fidl_clientsuite::AjarTargetEventReport::WithStrictEvent({});
      }

      void FlexibleEvent() override {
        ZX_ASSERT(!received_event.has_value());
        received_event = fidl_clientsuite::AjarTargetEventReport::WithFlexibleEvent({});
      }

      void handle_unknown_event(
          fidl::UnknownEventMetadata<fidl_clientsuite::AjarTarget> metadata) override {
        ZX_ASSERT(!received_event.has_value());
        received_event = fidl_clientsuite::AjarTargetEventReport::WithUnknownEvent(
            {{.ordinal = metadata.event_ordinal}});
      }

     public:
      std::optional<fidl_clientsuite::AjarTargetEventReport> received_event;
    };

    std::thread([client = fidl::SyncClient(std::move(request.target())),
                 reporter = fidl::SyncClient(std::move(request.reporter()))]() mutable {
      while (true) {
        EventHandler event_handler;
        auto handle_result = client.HandleOneEvent(event_handler);
        if (!clienttest_util::IsOk(handle_result)) {
          event_handler.received_event =
              clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::AjarTargetEventReport>(
                  handle_result);
        }
        ZX_ASSERT(event_handler.received_event.has_value());
        auto report_result = reporter->ReportEvent(event_handler.received_event.value());
        if (report_result.is_error()) {
          ZX_PANIC("Could not report received event: %s",
                   report_result.error_value().lossy_description());
        }

        // If we got any error other than UnknownInteraction, we can stop
        // reporting events. However we want to keep the thread open until the
        // reporter closes so that the test case has the ability to
        // differentiate between the channel being closed due to the error vs
        // due to the channel going out of scope.
        if (!clienttest_util::IsOk(handle_result) &&
            handle_result.reason() != fidl::Reason::kUnknownMethod) {
          auto wait_status = reporter.client_end().channel().wait_one(
              ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), nullptr);
          ZX_ASSERT(wait_status == ZX_OK);
          break;
        }
      }
    }).detach();
    completer.Reply();
  }

  void ReceiveOpenEvents(ReceiveOpenEventsRequest& request,
                         ReceiveOpenEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::SyncEventHandler<fidl_clientsuite::OpenTarget> {
      void StrictEvent() override {
        ZX_ASSERT(!received_event.has_value());
        received_event = fidl_clientsuite::OpenTargetEventReport::WithStrictEvent({});
      }

      void FlexibleEvent() override {
        ZX_ASSERT(!received_event.has_value());
        received_event = fidl_clientsuite::OpenTargetEventReport::WithFlexibleEvent({});
      }

      void handle_unknown_event(
          fidl::UnknownEventMetadata<fidl_clientsuite::OpenTarget> metadata) override {
        ZX_ASSERT(!received_event.has_value());
        received_event = fidl_clientsuite::OpenTargetEventReport::WithUnknownEvent(
            {{.ordinal = metadata.event_ordinal}});
      }

     public:
      std::optional<fidl_clientsuite::OpenTargetEventReport> received_event;
    };

    std::thread([client = fidl::SyncClient(std::move(request.target())),
                 reporter = fidl::SyncClient(std::move(request.reporter()))]() mutable {
      while (true) {
        EventHandler event_handler;
        auto handle_result = client.HandleOneEvent(event_handler);
        if (!clienttest_util::IsOk(handle_result)) {
          event_handler.received_event =
              clienttest_util::ClassifyErrorOrEpitaph<fidl_clientsuite::OpenTargetEventReport>(
                  handle_result);
        }
        ZX_ASSERT(event_handler.received_event.has_value());
        auto report_result = reporter->ReportEvent(event_handler.received_event.value());
        if (report_result.is_error()) {
          ZX_PANIC("Could not report received event: %s",
                   report_result.error_value().lossy_description());
        }

        // If we got any error other than UnknownInteraction, we can stop
        // reporting events. However we want to keep the thread open until the
        // reporter closes so that the test case has the ability to
        // differentiate between the channel being closed due to the error vs
        // due to the channel going out of scope.
        if (!clienttest_util::IsOk(handle_result) &&
            handle_result.reason() != fidl::Reason::kUnknownMethod) {
          auto wait_status = reporter.client_end().channel().wait_one(
              ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), nullptr);
          ZX_ASSERT(wait_status == ZX_OK);
          break;
        }
      }
    }).detach();
    completer.Reply();
  }

  void CreateClosedClientSession(CreateClosedClientSessionRequest& request,
                                 CreateClosedClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request.session()),
                     std::make_unique<ClosedClientSessionServer>(std::move(request.target())));
    completer.Reply();
  }

  void CreateOpenClientSession(CreateOpenClientSessionRequest& request,
                               CreateOpenClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request.session()),
                     std::make_unique<OpenClientSessionServer>(std::move(request.target())));
    completer.Reply();
  }

 private:
  async_dispatcher_t* dispatcher_;
};

int main(int argc, const char** argv) {
  std::cout << "CPP sync client: main" << std::endl;
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);

  auto outgoing = component::OutgoingDirectory(loop.dispatcher());
  ZX_ASSERT(outgoing.ServeFromStartupInfo().is_ok());
  auto result = outgoing.AddProtocol<fidl_clientsuite::Runner>(
      std::make_unique<RunnerServer>(loop.dispatcher()));
  ZX_ASSERT(result.is_ok());

  std::cout << "CPP sync client: ready!" << std::endl;
  return loop.Run();
}
