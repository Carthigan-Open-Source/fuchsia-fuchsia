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
#include <lib/fidl/cpp/synchronous_interface_ptr.h>
#include <lib/fidl/cpp/unknown_interactions_hlcpp.h>
#include <lib/sys/cpp/component_context.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/syscalls/object.h>

#include <cstdint>
#include <iostream>
#include <memory>
#include <utility>
#include <vector>

#include "src/tests/fidl/dynsuite/client_suite/runners/hlcpp_util/error_util.h"

class ClosedClientSessionImpl : public fidl::clientsuite::ClosedClientSession {
 public:
  explicit ClosedClientSessionImpl(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target)
      : client_(target.BindSync()) {}

  void CallTwoWayNoPayload(CallTwoWayNoPayloadCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    auto status = client_->TwoWayNoPayload();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallTwoWayStructPayload(CallTwoWayStructPayloadCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::NonEmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    int32_t some_field = 0;
    auto status = client_->TwoWayStructPayload(&some_field);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
          fidl::clientsuite::NonEmptyPayload{some_field}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    }
  }

  void CallOneWayNoRequest(CallOneWayNoRequestCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    auto status = client_->OneWayNoRequest();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallSendNByteVector(uint32_t n, CallSendNByteVectorCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    std::vector<uint8_t> bytes(n, 0);
    auto status = client_->SendByteVector(std::move(bytes));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void Close(CloseCallback callback) override {
    if (client_.is_bound()) {
      client_.Unbind();
    }
    callback();
  }

 private:
  fidl::SynchronousInterfacePtr<fidl::clientsuite::ClosedTarget> client_;
};

class OpenClientSessionImpl : public fidl::clientsuite::OpenClientSession {
 public:
  explicit OpenClientSessionImpl(fidl::InterfaceHandle<fidl::clientsuite::OpenTarget> target)
      : client_(target.BindSync()) {}

  void CallStrictTwoWay(CallStrictTwoWayCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    auto status = client_->StrictTwoWay();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallFlexibleTwoWay(CallFlexibleTwoWayCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    fidl::clientsuite::OpenTarget_FlexibleTwoWay_Result result;
    auto status = client_->FlexibleTwoWay(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallStrictOneWay(CallStrictOneWayCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    auto status = client_->StrictOneWay();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallFlexibleOneWay(CallFlexibleOneWayCallback callback) override {
    if (!client_.is_bound()) {
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
      return;
    }
    auto status = client_->FlexibleOneWay();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void Close(CloseCallback callback) override {
    if (client_.is_bound()) {
      client_.Unbind();
    }
    callback();
  }

 private:
  fidl::SynchronousInterfacePtr<fidl::clientsuite::OpenTarget> client_;
};

class RunnerServer : public fidl::clientsuite::Runner {
 public:
  RunnerServer() = default;

  void GetVersion(GetVersionCallback callback) override {
    callback(fidl::clientsuite::CLIENT_SUITE_VERSION);
  }

  void IsTestEnabled(fidl::clientsuite::Test test, IsTestEnabledCallback callback) override {
    switch (test) {
      // HLCPP Sync Client Bindings do not support events.
      case fidl::clientsuite::Test::RECEIVE_EVENT_NO_PAYLOAD:
      case fidl::clientsuite::Test::RECEIVE_EVENT_STRUCT_PAYLOAD:
      case fidl::clientsuite::Test::RECEIVE_EVENT_TABLE_PAYLOAD:
      case fidl::clientsuite::Test::RECEIVE_EVENT_UNION_PAYLOAD:
      case fidl::clientsuite::Test::RECEIVE_STRICT_EVENT:
      case fidl::clientsuite::Test::RECEIVE_STRICT_EVENT_MISMATCHED_STRICTNESS:
      case fidl::clientsuite::Test::RECEIVE_FLEXIBLE_EVENT:
      case fidl::clientsuite::Test::RECEIVE_FLEXIBLE_EVENT_MISMATCHED_STRICTNESS:
      case fidl::clientsuite::Test::RECEIVE_EVENT_BAD_MAGIC_NUMBER:
      case fidl::clientsuite::Test::RECEIVE_EVENT_UNEXPECTED_TXID:
      case fidl::clientsuite::Test::RECEIVE_EVENT_UNKNOWN_ORDINAL:
      case fidl::clientsuite::Test::RECEIVE_EVENT_IGNORES_UNRECOGNIZED_AT_REST_FLAGS:
      case fidl::clientsuite::Test::RECEIVE_EVENT_IGNORES_UNRECOGNIZED_DYNAMIC_FLAGS:
      case fidl::clientsuite::Test::RECEIVE_EVENT_TRUNCATED:
      case fidl::clientsuite::Test::RECEIVE_EVENT_NO_PAYLOAD_EXTRA_BYTES:
      case fidl::clientsuite::Test::RECEIVE_EVENT_NO_PAYLOAD_EXTRA_HANDLE:
      case fidl::clientsuite::Test::V1_EVENT_NO_PAYLOAD:
      case fidl::clientsuite::Test::V1_EVENT_STRUCT_PAYLOAD:
      case fidl::clientsuite::Test::RECEIVE_EVENT_BAD_PAYLOAD_ENCODING:
      case fidl::clientsuite::Test::RECEIVE_QUEUED_EVENT_AFTER_PEER_CLOSE:
      case fidl::clientsuite::Test::UNKNOWN_STRICT_EVENT_OPEN_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_FLEXIBLE_EVENT_OPEN_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_FLEXIBLE_EVENT_WITH_PAYLOAD_AND_HANDLES_OPEN_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_STRICT_EVENT_AJAR_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_FLEXIBLE_EVENT_AJAR_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_STRICT_EVENT_CLOSED_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_FLEXIBLE_EVENT_CLOSED_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_STRICT_SERVER_INITIATED_TWO_WAY:
      case fidl::clientsuite::Test::UNKNOWN_FLEXIBLE_SERVER_INITIATED_TWO_WAY:
      case fidl::clientsuite::Test::UNKNOWN_STRICT_SERVER_INITIATED_TWO_WAY_CLOSED_PROTOCOL:
      case fidl::clientsuite::Test::UNKNOWN_FLEXIBLE_SERVER_INITIATED_TWO_WAY_AJAR_PROTOCOL:
      case fidl::clientsuite::Test::AJAR_TARGET_RECEIVE_STRICT_EVENT:
      case fidl::clientsuite::Test::AJAR_TARGET_RECEIVE_FLEXIBLE_EVENT:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_ON_EVENT_STREAM_OK:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_ON_EVENT_STREAM_ERROR:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_OPEN_PROTOCOL:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_AJAR_PROTOCOL:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_CLOSES_IMMEDIATELY_IGNORING_TRAILING_MESSAGES:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_NON_ZERO_TXID:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_TOO_SHORT:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_HEADER_ONLY:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_EXTRA_BYTES:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_WITH_HANDLE:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_NON_ZERO_PADDING:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_BAD_MAGIC_NUMBER:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_V1:
      case fidl::clientsuite::Test::EVENT_HANDLE_RIGHTS_ATTENUATED:
      case fidl::clientsuite::Test::EVENT_WRONG_HANDLE_TYPE:
      case fidl::clientsuite::Test::EVENT_TOO_FEW_RIGHTS:
      case fidl::clientsuite::Test::FLEXIBLE_TABLE_EVENT_EXCEEDS_STATIC_MAX_SIZE:
      case fidl::clientsuite::Test::SESSION_HEALTHY_AFTER_UNKNOWN_FLEXIBLE_EVENT:
      // TODO(https://fxbug.dev/42067516): HLCPP bindings should reject responses with the
      // wrong ordinal.
      case fidl::clientsuite::Test::RECEIVE_RESPONSE_WRONG_ORDINAL_KNOWN:
      case fidl::clientsuite::Test::RECEIVE_RESPONSE_WRONG_ORDINAL_UNKNOWN:
      // TODO(https://fxbug.dev/42082198): HLCPP should validate header even when there's no
      // payload.
      case fidl::clientsuite::Test::V1_TWO_WAY_NO_PAYLOAD:
      // TODO(https://fxbug.dev/42064467): Peer-closed errors should be
      // hidden from one-way calls.
      case fidl::clientsuite::Test::ONE_WAY_CALL_DO_NOT_REPORT_PEER_CLOSED:
      case fidl::clientsuite::Test::ONE_WAY_CALL_AFTER_EPITAPH:
      case fidl::clientsuite::Test::ONE_WAY_WITH_PAYLOAD_DO_NOT_REPORT_PEER_CLOSED:
      case fidl::clientsuite::Test::FLEXIBLE_ONE_WAY_DO_NOT_REPORT_PEER_CLOSED:
      // TODO(https://fxbug.dev/42080230): Should validate magic number.
      case fidl::clientsuite::Test::RECEIVE_RESPONSE_BAD_MAGIC_NUMBER:
      // TODO(https://fxbug.dev/42083366): Should reject flexible unknown-method response with
      // strict dynamic flag.
      case fidl::clientsuite::Test::
          TWO_WAY_FLEXIBLE_SEND_MISMATCHED_STRICTNESS_UNKNOWN_METHOD_RESPONSE:
      case fidl::clientsuite::Test::
          TWO_WAY_FLEXIBLE_ERROR_SYNTAX_SEND_MISMATCHED_STRICTNESS_UNKNOWN_METHOD_RESPONSE:
      // Sync two-way calls use zx_channel_call, which ignores txid == 0 epitaphs and returns
      // ZX_ERR_PEER_CLOSED.
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_DURING_TWO_WAY_CALL_OK:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_DURING_TWO_WAY_CALL_ERROR:
      case fidl::clientsuite::Test::RECEIVE_EPITAPH_BEFORE_TWO_WAY_CALL:
      // HLCPPIncomingMessage::has_only_header() only checks byte count, not handle count == 0.
      case fidl::clientsuite::Test::RECEIVE_RESPONSE_NO_PAYLOAD_EXTRA_HANDLE:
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
    properties.set_io_style(fidl::clientsuite::IoStyle::SYNC);
    callback(std::move(properties));
  }

  void CallTwoWayNoPayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                           CallTwoWayNoPayloadCallback callback) override {
    auto client = target.BindSync();
    auto status = client->TwoWayNoPayload();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallTwoWayStructPayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                               CallTwoWayStructPayloadCallback callback) override {
    auto client = target.BindSync();
    int32_t some_field;
    auto status = client->TwoWayStructPayload(&some_field);
    if (status == ZX_OK) {
      fidl::clientsuite::NonEmptyPayload payload;
      payload.some_field = some_field;
      callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(std::move(payload)));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    }
  }

  void CallTwoWayTablePayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              CallTwoWayTablePayloadCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::TablePayload payload;
    auto status = client->TwoWayTablePayload(&payload);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::TableResultClassification::WithSuccess(std::move(payload)));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::TableResultClassification>(
              status));
    }
  }

  void CallTwoWayUnionPayload(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              CallTwoWayUnionPayloadCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::UnionPayload payload;
    auto status = client->TwoWayUnionPayload(&payload);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::UnionResultClassification::WithSuccess(std::move(payload)));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::UnionResultClassification>(
              status));
    }
  }

  void CallTwoWayStructPayloadErr(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                                  CallTwoWayStructPayloadErrCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::ClosedTarget_TwoWayStructPayloadErr_Result result;
    auto status = client->TwoWayStructPayloadErr(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
            std::move(result.response())));
      } else {
        ZX_ASSERT(result.is_err());
        callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
            std::move(result.err())));
      }
    } else {
      callback(clienttest_util::ClassifyErrorOrEpitaph<
               fidl::clientsuite::NonEmptyResultWithErrorClassification>(status));
    }
  }

  void CallTwoWayStructRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                               fidl::clientsuite::NonEmptyPayload request,
                               CallTwoWayStructRequestCallback callback) override {
    auto client = target.BindSync();
    auto status = client->TwoWayStructRequest(request.some_field);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallTwoWayTableRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::TablePayload request,
                              CallTwoWayTableRequestCallback callback) override {
    auto client = target.BindSync();
    auto status = client->TwoWayTableRequest(std::move(request));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallTwoWayUnionRequest(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::UnionPayload request,
                              CallTwoWayUnionRequestCallback callback) override {
    auto client = target.BindSync();
    auto status = client->TwoWayUnionRequest(std::move(request));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallOneWayNoRequest(::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTarget> target,
                           CallOneWayNoRequestCallback callback) override {
    auto client = target.BindSync();
    auto status = client->OneWayNoRequest();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallOneWayStructRequest(::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTarget> target,
                               fidl::clientsuite::NonEmptyPayload request,
                               CallOneWayStructRequestCallback callback) override {
    auto client = target.BindSync();
    auto status = client->OneWayStructRequest(request.some_field);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallOneWayTableRequest(::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::TablePayload request,
                              CallOneWayTableRequestCallback callback) override {
    auto client = target.BindSync();
    auto status = client->OneWayTableRequest(std::move(request));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallOneWayUnionRequest(::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTarget> target,
                              fidl::clientsuite::UnionPayload request,
                              CallOneWayUnionRequestCallback callback) override {
    auto client = target.BindSync();
    auto status = client->OneWayUnionRequest(std::move(request));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallReceivePlainHandle(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                              CallReceivePlainHandleCallback callback) override {
    auto client = target.BindSync();
    zx::handle handle;
    auto status = client->ReceivePlainHandle(&handle);
    if (status == ZX_OK) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK ==
                handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
      callback(fidl::clientsuite::RightsResultClassification::WithSuccess(
          static_cast<zx_rights_t>(info.rights)));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::RightsResultClassification>(
              status));
    }
  }

  void CallReceiveSignalableEvent(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                                  CallReceiveSignalableEventCallback callback) override {
    auto client = target.BindSync();
    zx::event handle;
    auto status = client->ReceiveSignalableEvent(&handle);
    if (status == ZX_OK) {
      zx_info_handle_basic_t info;
      ZX_ASSERT(ZX_OK ==
                handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
      callback(fidl::clientsuite::RightsResultClassification::WithSuccess(
          static_cast<zx_rights_t>(info.rights)));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::RightsResultClassification>(
              status));
    }
  }

  void CallSendTransferableSignalableEvent(
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target, zx::handle handle,
      CallSendTransferableSignalableEventCallback callback) override {
    auto client = target.BindSync();
    auto status = client->SendTransferableSignalableEvent(zx::event(handle.release()));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else if (status == ZX_ERR_INVALID_ARGS) {
      // zx_channel_write_etc returns ZX_ERR_INVALID_ARGS when outgoing handle rights are missing;
      // HLCPP only exposes raw zx_status_t, so map that write failure to OTHER_ERROR.
      callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
          fidl::clientsuite::FidlErrorKind::OTHER_ERROR));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallSendNByteVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                           uint32_t n, CallSendNByteVectorCallback callback) override {
    auto client = target.BindSync();
    std::vector<uint8_t> bytes(n, 0);
    auto status = client->SendByteVector(std::move(bytes));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallSendNHandleVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                             uint32_t n, CallSendNHandleVectorCallback callback) override {
    auto client = target.BindSync();
    std::vector<zx::event> handles(n);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    auto status = client->SendHandleVector(std::move(handles));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallReceiveByteVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                             CallReceiveByteVectorCallback callback) override {
    auto client = target.BindSync();
    std::vector<uint8_t> vec;
    auto status = client->ReceiveByteVector(&vec);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(vec.size())));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::CountResultClassification>(
              status));
    }
  }

  void CallReceiveHandleVector(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                               CallReceiveHandleVectorCallback callback) override {
    auto client = target.BindSync();
    std::vector<zx::event> vec;
    auto status = client->ReceiveHandleVector(&vec);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::CountResultClassification::WithSuccess(
          static_cast<uint32_t>(vec.size())));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::CountResultClassification>(
              status));
    }
  }

  void CallSendNByteAndMHandleVectors(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
                                      uint32_t n_bytes, uint32_t n_handles,
                                      CallSendNByteAndMHandleVectorsCallback callback) override {
    auto client = target.BindSync();
    std::vector<uint8_t> bytes(n_bytes, 0);
    std::vector<zx::event> handles(n_handles);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    auto status = client->SendByteAndHandleVectors(std::move(bytes), std::move(handles));
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallReceiveByteAndHandleVectors(
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
      CallReceiveByteAndHandleVectorsCallback callback) override {
    auto client = target.BindSync();
    std::vector<uint8_t> bytes;
    std::vector<zx::event> handles;
    auto status = client->ReceiveByteAndHandleVectors(&bytes, &handles);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::ByteAndHandleCountResultClassification::WithSuccess({
          .byte_count = static_cast<uint32_t>(bytes.size()),
          .handle_count = static_cast<uint32_t>(handles.size()),
      }));
    } else {
      callback(clienttest_util::ClassifyErrorOrEpitaph<
               fidl::clientsuite::ByteAndHandleCountResultClassification>(status));
    }
  }

  void CallPipelinedChild(fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target, int32_t v,
                          CallPipelinedChildCallback callback) override {
    auto client = target.BindSync();
    fidl::SynchronousInterfacePtr<fidl::clientsuite::ChildTarget> child;
    auto status = client->OpenChild(child.NewRequest());
    if (status != ZX_OK) {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
      return;
    }
    int32_t out_v = 0;
    status = child->Echo(v, &out_v);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
          fidl::clientsuite::NonEmptyPayload{out_v}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    }
  }

  void CallAjarStrictTwoWay(fidl::InterfaceHandle<fidl::clientsuite::AjarTarget> target,
                            CallAjarStrictTwoWayCallback callback) override {
    auto client = target.BindSync();
    auto status = client->StrictTwoWay();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallStrictOneWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                        CallStrictOneWayCallback callback) override {
    auto client = target.BindSync();
    auto status = client->StrictOneWay();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallFlexibleOneWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                          CallFlexibleOneWayCallback callback) override {
    auto client = target.BindSync();
    auto status = client->FlexibleOneWay();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallStrictTwoWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                        CallStrictTwoWayCallback callback) override {
    auto client = target.BindSync();
    auto status = client->StrictTwoWay();
    if (status == ZX_OK) {
      callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallStrictTwoWayFields(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                              CallStrictTwoWayFieldsCallback callback) override {
    auto client = target.BindSync();
    int32_t result;
    auto status = client->StrictTwoWayFields(&result);
    if (status == ZX_OK) {
      callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
          fidl::clientsuite::NonEmptyPayload(result)));
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    }
  }

  void CallStrictTwoWayErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                           CallStrictTwoWayErrCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::OpenTarget_StrictTwoWayErr_Result result;
    auto status = client->StrictTwoWayErr(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithSuccess({}));
      } else if (result.is_err()) {
        callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithApplicationError(
            std::move(result.err())));
      } else {
        ZX_PANIC("invalid tag");
      }
    } else {
      callback(clienttest_util::ClassifyErrorOrEpitaph<
               fidl::clientsuite::EmptyResultWithErrorClassification>(status));
    }
  }

  void CallStrictTwoWayFieldsErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                                 CallStrictTwoWayFieldsErrCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::OpenTarget_StrictTwoWayFieldsErr_Result result;
    auto status = client->StrictTwoWayFieldsErr(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
            std::move(result.response())));
      } else if (result.is_err()) {
        callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
            std::move(result.err())));
      } else {
        ZX_PANIC("invalid tag");
      }
    } else {
      callback(clienttest_util::ClassifyErrorOrEpitaph<
               fidl::clientsuite::NonEmptyResultWithErrorClassification>(status));
    }
  }

  void CallFlexibleTwoWay(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                          CallFlexibleTwoWayCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::OpenTarget_FlexibleTwoWay_Result result;
    auto status = client->FlexibleTwoWay(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::EmptyResultClassification::WithSuccess({}));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        callback(fidl::clientsuite::EmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::EmptyResultClassification>(
              status));
    }
  }

  void CallFlexibleTwoWayFields(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                                CallFlexibleTwoWayFieldsCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::OpenTarget_FlexibleTwoWayFields_Result result;
    auto status = client->FlexibleTwoWayFields(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::NonEmptyResultClassification::WithSuccess(
            std::move(result.response())));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        callback(fidl::clientsuite::NonEmptyResultClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    } else {
      callback(
          clienttest_util::ClassifyErrorOrEpitaph<fidl::clientsuite::NonEmptyResultClassification>(
              status));
    }
  }

  void CallFlexibleTwoWayErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                             CallFlexibleTwoWayErrCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::OpenTarget_FlexibleTwoWayErr_Result result;
    auto status = client->FlexibleTwoWayErr(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithSuccess({}));
      } else if (result.is_err()) {
        callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithApplicationError(
            std::move(result.err())));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        callback(fidl::clientsuite::EmptyResultWithErrorClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    } else {
      callback(clienttest_util::ClassifyErrorOrEpitaph<
               fidl::clientsuite::EmptyResultWithErrorClassification>(status));
    }
  }

  void CallFlexibleTwoWayFieldsErr(::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
                                   CallFlexibleTwoWayFieldsErrCallback callback) override {
    auto client = target.BindSync();
    fidl::clientsuite::OpenTarget_FlexibleTwoWayFieldsErr_Result result;
    auto status = client->FlexibleTwoWayFieldsErr(&result);
    if (status == ZX_OK) {
      if (result.is_response()) {
        callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithSuccess(
            std::move(result.response())));
      } else if (result.is_err()) {
        callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithApplicationError(
            std::move(result.err())));
      } else if (result.is_framework_err()) {
        ZX_ASSERT(result.framework_err() == fidl::FrameworkErr::kUnknownMethod);
        callback(fidl::clientsuite::NonEmptyResultWithErrorClassification::WithFidlError(
            fidl::clientsuite::FidlErrorKind::UNKNOWN_METHOD));
      } else {
        ZX_PANIC("invalid tag");
      }
    } else {
      callback(clienttest_util::ClassifyErrorOrEpitaph<
               fidl::clientsuite::NonEmptyResultWithErrorClassification>(status));
    }
  }

  void ReceiveClosedEvents(
      ::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTarget> target,
      ::fidl::InterfaceHandle<::fidl::clientsuite::ClosedTargetEventReporter> reporter,
      ReceiveClosedEventsCallback callback) override {
    ZX_PANIC("Events are not supported on HLCPP Sync Client Bindings");
  }

  void ReceiveAjarEvents(
      ::fidl::InterfaceHandle<::fidl::clientsuite::AjarTarget> target,
      ::fidl::InterfaceHandle<::fidl::clientsuite::AjarTargetEventReporter> reporter,
      ReceiveAjarEventsCallback callback) override {
    ZX_PANIC("Events are not supported on HLCPP Sync Client Bindings");
  }

  void ReceiveOpenEvents(
      ::fidl::InterfaceHandle<::fidl::clientsuite::OpenTarget> target,
      ::fidl::InterfaceHandle<::fidl::clientsuite::OpenTargetEventReporter> reporter,
      ReceiveOpenEventsCallback callback) override {
    ZX_PANIC("Events are not supported on HLCPP Sync Client Bindings");
  }

  void CreateClosedClientSession(
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTarget> target,
      fidl::InterfaceHandle<fidl::clientsuite::ClosedTargetEventReporter> reporter,
      fidl::InterfaceRequest<fidl::clientsuite::ClosedClientSession> session,
      CreateClosedClientSessionCallback callback) override {
    ZX_ASSERT_MSG(!reporter.is_valid(), "Events are not supported on HLCPP Sync Client Bindings");
    closed_sessions_.AddBinding(std::make_unique<ClosedClientSessionImpl>(std::move(target)),
                                std::move(session));
    callback();
  }

  void CreateOpenClientSession(
      fidl::InterfaceHandle<fidl::clientsuite::OpenTarget> target,
      fidl::InterfaceHandle<fidl::clientsuite::OpenTargetEventReporter> reporter,
      fidl::InterfaceRequest<fidl::clientsuite::OpenClientSession> session,
      CreateOpenClientSessionCallback callback) override {
    ZX_ASSERT_MSG(!reporter.is_valid(), "Events are not supported on HLCPP Sync Client Bindings");
    open_sessions_.AddBinding(std::make_unique<OpenClientSessionImpl>(std::move(target)),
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
  std::cout << "HLCPP sync client: main" << std::endl;
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);

  RunnerServer server;
  fidl::Binding<fidl::clientsuite::Runner> binding(&server);
  fidl::InterfaceRequestHandler<fidl::clientsuite::Runner> handler =
      [&](fidl::InterfaceRequest<fidl::clientsuite::Runner> server_end) {
        binding.Bind(std::move(server_end));
      };
  auto context = sys::ComponentContext::CreateAndServeOutgoingDirectory();
  context->outgoing()->AddPublicService(std::move(handler));

  std::cout << "HLCPP sync client: ready!" << std::endl;
  return loop.Run();
}
