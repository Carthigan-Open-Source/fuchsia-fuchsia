// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/wire_messaging.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>

#include <iostream>
#include <memory>
#include <optional>
#include <thread>
#include <vector>

#include "fidl/fidl.clientsuite/cpp/wire_types.h"
#include "src/tests/fidl/dynsuite/client_suite/runners/cpp_util/error_util.h"

namespace {

class ClosedClientSessionServer : public fidl::WireServer<fidl_clientsuite::ClosedClientSession> {
 public:
  explicit ClosedClientSessionServer(fidl::ClientEnd<fidl_clientsuite::ClosedTarget> target)
      : client_(std::in_place, std::move(target)) {}

  void CallTwoWayNoPayload(CallTwoWayNoPayloadCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->TwoWayNoPayload();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(
          clienttest_util::ClassifyErrorOrEpitaph<
              fidl_clientsuite::wire::NonEmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->TwoWayStructPayload();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(
          fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::NonEmptyResultClassification>(result));
    }
  }

  void CallOneWayNoRequest(CallOneWayNoRequestCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->OneWayNoRequest();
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
    if (!client_.has_value()) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    std::vector<uint8_t> bytes(request->n, 0);
    auto result = (*client_)->SendByteVector(fidl::VectorView<uint8_t>::FromExternal(bytes));
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void Close(CloseCompleter::Sync& completer) override {
    client_.reset();
    completer.Reply();
  }

 private:
  std::optional<fidl::WireSyncClient<fidl_clientsuite::ClosedTarget>> client_;
};

class OpenClientSessionServer : public fidl::WireServer<fidl_clientsuite::OpenClientSession> {
 public:
  explicit OpenClientSessionServer(fidl::ClientEnd<fidl_clientsuite::OpenTarget> target)
      : client_(std::in_place, std::move(target)) {}

  void CallStrictTwoWay(CallStrictTwoWayCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->StrictTwoWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->FlexibleTwoWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallStrictOneWay(CallStrictOneWayCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->StrictOneWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallFlexibleOneWay(CallFlexibleOneWayCompleter::Sync& completer) override {
    if (!client_.has_value()) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(fidl::Status::Unbound()));
      return;
    }
    auto result = (*client_)->FlexibleOneWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void Close(CloseCompleter::Sync& completer) override {
    client_.reset();
    completer.Reply();
  }

 private:
  std::optional<fidl::WireSyncClient<fidl_clientsuite::OpenTarget>> client_;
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
    fidl::Arena arena;
    completer.Reply(fidl_clientsuite::wire::BindingsProperties::Builder(arena)
                        .io_style(fidl_clientsuite::IoStyle::kSync)
                        .Build());
  }

  void CallTwoWayNoPayload(CallTwoWayNoPayloadRequestView request,
                           CallTwoWayNoPayloadCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayNoPayload();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadRequestView request,
                               CallTwoWayStructPayloadCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayStructPayload();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(
          fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::NonEmptyResultClassification>(result));
    }
  }

  void CallTwoWayTablePayload(CallTwoWayTablePayloadRequestView request,
                              CallTwoWayTablePayloadCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayTablePayload();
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
  }

  void CallTwoWayUnionPayload(CallTwoWayUnionPayloadRequestView request,
                              CallTwoWayUnionPayloadCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayUnionPayload();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::UnionResultClassification::WithSuccess(
          fidl::ObjectView<fidl_clientsuite::wire::UnionPayload>::FromExternal(&result.value())));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::UnionResultClassification>(result));
    }
  }

  void CallTwoWayStructPayloadErr(CallTwoWayStructPayloadErrRequestView request,
                                  CallTwoWayStructPayloadErrCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayStructPayloadErr();
    if (clienttest_util::IsOk(result)) {
      if (result.value().is_ok()) {
        completer.Reply(fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithSuccess(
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
  }

  void CallTwoWayStructRequest(CallTwoWayStructRequestRequestView request,
                               CallTwoWayStructRequestCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayStructRequest(request->request.some_field);
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallTwoWayTableRequest(CallTwoWayTableRequestRequestView request,
                              CallTwoWayTableRequestCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayTableRequest(request->request);
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallTwoWayUnionRequest(CallTwoWayUnionRequestRequestView request,
                              CallTwoWayUnionRequestCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->TwoWayUnionRequest(request->request);
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallOneWayNoRequest(CallOneWayNoRequestRequestView request,
                           CallOneWayNoRequestCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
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
    fidl::WireSyncClient client{std::move(request->target)};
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
    fidl::WireSyncClient client{std::move(request->target)};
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
    fidl::WireSyncClient client{std::move(request->target)};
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
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->ReceivePlainHandle();
    if (clienttest_util::IsOk(result)) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK == result.value().handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                        nullptr, nullptr));
      completer.Reply(fidl_clientsuite::wire::RightsResultClassification::WithSuccess(info.rights));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::RightsResultClassification>(result));
    }
  }

  void CallReceiveSignalableEvent(CallReceiveSignalableEventRequestView request,
                                  CallReceiveSignalableEventCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->ReceiveSignalableEvent();
    if (clienttest_util::IsOk(result)) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK == result.value().handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                        nullptr, nullptr));
      completer.Reply(fidl_clientsuite::wire::RightsResultClassification::WithSuccess(info.rights));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::RightsResultClassification>(result));
    }
  }

  void CallSendTransferableSignalableEvent(
      CallSendTransferableSignalableEventRequestView request,
      CallSendTransferableSignalableEventCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->SendTransferableSignalableEvent(zx::event(request->handle.release()));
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
    fidl::WireSyncClient client{std::move(request->target)};
    std::vector<uint8_t> bytes(request->n, 0);
    auto result = client->SendByteVector(fidl::VectorView<uint8_t>::FromExternal(bytes));
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallSendNHandleVector(CallSendNHandleVectorRequestView request,
                             CallSendNHandleVectorCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    std::vector<zx::event> handles(request->n);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    auto result = client->SendHandleVector(fidl::VectorView<zx::event>::FromExternal(handles));
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallReceiveByteVector(CallReceiveByteVectorRequestView request,
                             CallReceiveByteVectorCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->ReceiveByteVector();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(result.value().vec.size())));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::CountResultClassification>(result));
    }
  }

  void CallReceiveHandleVector(CallReceiveHandleVectorRequestView request,
                               CallReceiveHandleVectorCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->ReceiveHandleVector();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(result.value().vec.size())));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::CountResultClassification>(result));
    }
  }

  void CallSendNByteAndMHandleVectors(
      CallSendNByteAndMHandleVectorsRequestView request,
      CallSendNByteAndMHandleVectorsCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    std::vector<uint8_t> bytes(request->n_bytes, 0);
    std::vector<zx::event> handles(request->n_handles);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    auto result =
        client->SendByteAndHandleVectors(fidl::VectorView<uint8_t>::FromExternal(bytes),
                                         fidl::VectorView<zx::event>::FromExternal(handles));
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallReceiveByteAndHandleVectors(
      CallReceiveByteAndHandleVectorsRequestView request,
      CallReceiveByteAndHandleVectorsCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->ReceiveByteAndHandleVectors();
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
  }

  void CallPipelinedChild(CallPipelinedChildRequestView request,
                          CallPipelinedChildCompleter::Sync& completer) override {
    auto endpoints = fidl::CreateEndpoints<fidl_clientsuite::ChildTarget>();
    ZX_ASSERT(endpoints.is_ok());
    fidl::WireSyncClient client{std::move(request->target)};
    auto open_result = client->OpenChild(std::move(endpoints->server));
    if (!clienttest_util::IsOk(open_result)) {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::NonEmptyResultClassification>(open_result));
      return;
    }
    fidl::WireSyncClient child_client{std::move(endpoints->client)};
    auto echo_result = child_client->Echo(request->v);
    if (clienttest_util::IsOk(echo_result)) {
      completer.Reply(fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(
          fidl_clientsuite::wire::NonEmptyPayload{.some_field = echo_result.value().v}));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::NonEmptyResultClassification>(echo_result));
    }
  }

  void CallAjarStrictTwoWay(CallAjarStrictTwoWayRequestView request,
                            CallAjarStrictTwoWayCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->StrictTwoWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallStrictOneWay(CallStrictOneWayRequestView request,
                        CallStrictOneWayCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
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
    fidl::WireSyncClient client{std::move(request->target)};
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
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->StrictTwoWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallStrictTwoWayFields(CallStrictTwoWayFieldsRequestView request,
                              CallStrictTwoWayFieldsCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->StrictTwoWayFields();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(
          fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::NonEmptyResultClassification>(result));
    }
  }

  void CallStrictTwoWayErr(CallStrictTwoWayErrRequestView request,
                           CallStrictTwoWayErrCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->StrictTwoWayErr();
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
  }

  void CallStrictTwoWayFieldsErr(CallStrictTwoWayFieldsErrRequestView request,
                                 CallStrictTwoWayFieldsErrCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->StrictTwoWayFieldsErr();
    if (clienttest_util::IsOk(result)) {
      if (result.value().is_ok()) {
        completer.Reply(fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithSuccess(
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
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayRequestView request,
                          CallFlexibleTwoWayCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->FlexibleTwoWay();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(fidl_clientsuite::wire::EmptyResultClassification::WithSuccess(
          ::fidl_clientsuite::wire::Empty()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::EmptyResultClassification>(result));
    }
  }

  void CallFlexibleTwoWayFields(CallFlexibleTwoWayFieldsRequestView request,
                                CallFlexibleTwoWayFieldsCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->FlexibleTwoWayFields();
    if (clienttest_util::IsOk(result)) {
      completer.Reply(
          fidl_clientsuite::wire::NonEmptyResultClassification::WithSuccess(result.value()));
    } else {
      completer.Reply(clienttest_util::ClassifyErrorOrEpitaph<
                      fidl_clientsuite::wire::NonEmptyResultClassification>(result));
    }
  }

  void CallFlexibleTwoWayErr(CallFlexibleTwoWayErrRequestView request,
                             CallFlexibleTwoWayErrCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->FlexibleTwoWayErr();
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
  }

  void CallFlexibleTwoWayFieldsErr(CallFlexibleTwoWayFieldsErrRequestView request,
                                   CallFlexibleTwoWayFieldsErrCompleter::Sync& completer) override {
    fidl::WireSyncClient client{std::move(request->target)};
    auto result = client->FlexibleTwoWayFieldsErr();
    if (clienttest_util::IsOk(result)) {
      if (result.value().is_ok()) {
        completer.Reply(fidl_clientsuite::wire::NonEmptyResultWithErrorClassification::WithSuccess(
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
  }

  void ReceiveClosedEvents(ReceiveClosedEventsRequestView request,
                           ReceiveClosedEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::WireSyncEventHandler<fidl_clientsuite::ClosedTarget> {
     public:
      void OnEventNoPayload() override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventNoPayload({});
      }
      void OnEventStructPayload(
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventStructPayload>* event)
          override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventStructPayload(
            fidl::ToNatural(*event));
      }
      void OnEventTablePayload(
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventTablePayload>* event)
          override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventTablePayload(
            fidl::ToNatural(*event));
      }
      void OnEventUnionPayload(
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventUnionPayload>* event)
          override {
        received_event = fidl_clientsuite::ClosedTargetEventReport::WithOnEventUnionPayload(
            fidl::ToNatural(*event));
      }
      void OnEventSignalableEvent(
          ::fidl::WireEvent<::fidl_clientsuite::ClosedTarget::OnEventSignalableEvent>* event)
          override {
        zx_info_handle_basic_t info;
        ZX_ASSERT(ZX_OK == event->handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                  nullptr, nullptr));
        received_event =
            fidl_clientsuite::ClosedTargetEventReport::WithOnEventSignalableEvent(info.rights);
      }

      // Using the natural types for the reporter makes the ajar and open
      // targets simpler to test, because |fidl_clientsuite::UnknownEvent| is >8
      // bytes, so is out-of-line and requires an ObjectView in wire types. The
      // reporter isn't under test, so using natural types for it doesn't change
      // which system is under test.
      std::optional<fidl_clientsuite::ClosedTargetEventReport> received_event;
    };

    std::thread([client = fidl::WireSyncClient(std::move(request->target)),
                 reporter = fidl::SyncClient(std::move(request->reporter))]() mutable {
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

  void ReceiveAjarEvents(ReceiveAjarEventsRequestView request,
                         ReceiveAjarEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::WireSyncEventHandler<fidl_clientsuite::AjarTarget> {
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
      // Using the natural types for the reporter makes the ajar and open
      // targets simpler to test, because |fidl_clientsuite::UnknownEvent| is >8
      // bytes, so is out-of-line and requires an ObjectView in wire types. The
      // reporter isn't under test, so using natural types for it doesn't change
      // which system is under test.
      std::optional<fidl_clientsuite::AjarTargetEventReport> received_event;
    };

    std::thread([client = fidl::WireSyncClient(std::move(request->target)),
                 reporter = fidl::SyncClient(std::move(request->reporter))]() mutable {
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

  void ReceiveOpenEvents(ReceiveOpenEventsRequestView request,
                         ReceiveOpenEventsCompleter::Sync& completer) override {
    class EventHandler : public fidl::WireSyncEventHandler<fidl_clientsuite::OpenTarget> {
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
      // Using the natural types for the reporter makes the ajar and open
      // targets simpler to test, because |fidl_clientsuite::UnknownEvent| is >8
      // bytes, so is out-of-line and requires an ObjectView in wire types. The
      // reporter isn't under test, so using natural types for it doesn't change
      // which system is under test.
      std::optional<fidl_clientsuite::OpenTargetEventReport> received_event;
    };

    std::thread([client = fidl::WireSyncClient(std::move(request->target)),
                 reporter = fidl::SyncClient(std::move(request->reporter))]() mutable {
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

  void CreateClosedClientSession(CreateClosedClientSessionRequestView request,
                                 CreateClosedClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request->session),
                     std::make_unique<ClosedClientSessionServer>(std::move(request->target)));
    completer.Reply();
  }

  void CreateOpenClientSession(CreateOpenClientSessionRequestView request,
                               CreateOpenClientSessionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request->session),
                     std::make_unique<OpenClientSessionServer>(std::move(request->target)));
    completer.Reply();
  }

 private:
  async_dispatcher_t* dispatcher_;
};

int main(int argc, const char** argv) {
  std::cout << "CPP wire sync client: main" << std::endl;
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);

  auto outgoing = component::OutgoingDirectory(loop.dispatcher());
  ZX_ASSERT(outgoing.ServeFromStartupInfo().is_ok());
  auto result = outgoing.AddProtocol<fidl_clientsuite::Runner>(
      std::make_unique<RunnerServer>(loop.dispatcher()));
  ZX_ASSERT(result.is_ok());

  std::cout << "CPP wire sync client: ready!" << std::endl;
  return loop.Run();
}
