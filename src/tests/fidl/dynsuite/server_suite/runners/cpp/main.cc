// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.serversuite/cpp/common_types.h>
#include <fidl/fidl.serversuite/cpp/fidl.h>
#include <fidl/fidl.serversuite/cpp/natural_types.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/fidl/cpp/wire/status.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/syslog/cpp/macros.h>

#include <iostream>
#include <memory>
#include <set>
#include <unordered_map>
#include <variant>

#include "src/tests/fidl/dynsuite/server_suite/runners/cpp_util/teardown_reason.h"

namespace {

const std::set<fidl_serversuite::Test> kDisabledTests = {
    // This is for testing the test disabling functionality itself.
    fidl_serversuite::Test::kIgnoreDisabled,
    // TODO(https://fxbug.dev/42080225): Should validate txid.
    fidl_serversuite::Test::kOneWayWithNonZeroTxid,
    fidl_serversuite::Test::kTwoWayNoPayloadWithZeroTxid,
    fidl_serversuite::Test::kTwoWayStructPayloadWithZeroTxid,
    fidl_serversuite::Test::kOpenTargetFlexibleOneWayWithNonZeroTxid,
    fidl_serversuite::Test::kOpenTargetFlexibleTwoWayWithZeroTxid,
    fidl_serversuite::Test::kAjarTargetStrictOneWayWithNonZeroTxid,
    fidl_serversuite::Test::kAjarTargetStrictTwoWayWithZeroTxid,
    // C++ wire Dispatch only validates V2 wire format metadata for known methods,
    // not unknown flexible methods.
    fidl_serversuite::Test::kV1UnknownFlexibleTwoWay,
    // C++ wire Dispatch routes epitaphs with FLEXIBLE dynamic flag and txid == 0
    // to handle_unknown_method instead of rejecting them as unexpected messages.
    fidl_serversuite::Test::kServerReceivesEpitaphFlexibleOpenProtocol,
    fidl_serversuite::Test::kServerReceivesEpitaphFlexibleAjarProtocol,
};

class ChildTargetServer : public fidl::Server<fidl_serversuite::ChildTarget> {
 public:
  void Echo(EchoRequest& request, EchoCompleter::Sync& completer) override {
    completer.Reply(request.v());
  }
};

template <typename Protocol>
class TargetServer : public fidl::Server<Protocol> {
 public:
  explicit TargetServer(async_dispatcher_t* dispatcher, fidl::ServerEnd<Protocol> server_end,
                        const fidl::ServerBindingRef<fidl_serversuite::Runner>& runner_binding,
                        const char* tag)
      : dispatcher_(dispatcher),
        binding_(fidl::BindServer(dispatcher, std::move(server_end), this,
                                  std::mem_fn(&TargetServer::OnUnbound))),
        runner_binding_(runner_binding),
        tag_(tag) {}

  virtual void OnTargetUnbound() {}

  void OnUnbound(fidl::UnbindInfo info, fidl::ServerEnd<Protocol> server_end) {
    FX_LOGST(INFO, tag_) << "Target completed: " << info;
    OnTargetUnbound();
    auto reason = cpp_util::GetTeardownReason(info);
    FX_LOGST(INFO, tag_) << "Sending OnTeardown event: 0x" << std::hex
                         << static_cast<uint32_t>(reason) << std::dec;
    ZX_ASSERT(fidl::SendEvent(runner_binding_)->OnTeardown({reason}).is_ok());
  }

  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingRef<Protocol> binding_;
  const fidl::ServerBindingRef<fidl_serversuite::Runner>& runner_binding_;
  const char* tag_;
};

class ClosedTargetServer : public TargetServer<fidl_serversuite::ClosedTarget> {
 public:
  using TargetServer::TargetServer;

  void OnTargetUnbound() override { deferred_completers_.clear(); }

  void CompleteDeferredTwoWay(uint32_t id) {
    auto node = deferred_completers_.extract(id);
    ZX_ASSERT(!node.empty());
    node.mapped().Reply(id);
  }

  void DropDeferredTwoWay(uint32_t id) {
    size_t erased = deferred_completers_.erase(id);
    ZX_ASSERT(erased == 1);
  }

  void OneWayNoPayload(OneWayNoPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayNoPayload";
    ZX_ASSERT(fidl::SendEvent(runner_binding_)->OnReceivedClosedTargetOneWayNoPayload().is_ok());
  }

  void OneWayStructPayload(OneWayStructPayloadRequest& request,
                           OneWayStructPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayStructPayload";
    ZX_ASSERT(fidl::SendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(
                      fidl_serversuite::OneWayPayload::WithStructV(request.v()))
                  .is_ok());
  }

  void OneWayTablePayload(OneWayTablePayloadRequest& request,
                          OneWayTablePayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayTablePayload";
    ZX_ASSERT(request.v().has_value());
    ZX_ASSERT(fidl::SendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(
                      fidl_serversuite::OneWayPayload::WithTableV(request.v().value()))
                  .is_ok());
  }

  void OneWayUnionPayload(OneWayUnionPayloadRequest& request,
                          OneWayUnionPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayUnionPayload";
    ZX_ASSERT(request.v().has_value());
    ZX_ASSERT(fidl::SendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(
                      fidl_serversuite::OneWayPayload::WithUnionV(request.v().value()))
                  .is_ok());
  }

  void OneWaySignalableEvent(OneWaySignalableEventRequest& request,
                             OneWaySignalableEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWaySignalableEvent";
    zx_info_handle_basic_t info;
    ZX_ASSERT(ZX_OK == request.handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                                 nullptr));
    ZX_ASSERT(
        fidl::SendEvent(runner_binding_)
            ->OnReceivedClosedTargetOneWay(fidl_serversuite::OneWayPayload::WithRights(info.rights))
            .is_ok());
  }

  void OneWayByteVector(OneWayByteVectorRequest& request,
                        OneWayByteVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayByteVector";
    ZX_ASSERT(fidl::SendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(fidl_serversuite::OneWayPayload::WithCount(
                      static_cast<uint32_t>(request.vec().size())))
                  .is_ok());
  }

  void OneWayHandleVector(OneWayHandleVectorRequest& request,
                          OneWayHandleVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayHandleVector";
    ZX_ASSERT(fidl::SendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(fidl_serversuite::OneWayPayload::WithCount(
                      static_cast<uint32_t>(request.vec().size())))
                  .is_ok());
  }

  void TwoWayNoPayload(TwoWayNoPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayNoPayload";
    completer.Reply();
  }

  void TwoWayStructPayload(TwoWayStructPayloadRequest& request,
                           TwoWayStructPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayStructPayload";
    completer.Reply(request.v());
  }

  void TwoWayTablePayload(TwoWayTablePayloadRequest& request,
                          TwoWayTablePayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayTablePayload";
    fidl_serversuite::TablePayload response({.v = request.v()});
    completer.Reply(response);
  }

  void TwoWayUnionPayload(TwoWayUnionPayloadRequest& request,
                          TwoWayUnionPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayUnionPayload";
    completer.Reply(std::move(request));
  }

  void TwoWayResult(TwoWayResultRequest& request, TwoWayResultCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayResult";
    switch (request.Which()) {
      case TwoWayResultRequest::Tag::kPayload:
        completer.Reply(fit::ok(request.payload().value()));
        return;
      case TwoWayResultRequest::Tag::kError:
        completer.Reply(fit::error(request.error().value()));
        return;
    }
    ZX_PANIC("unhandled case");
  }

  void GetHandleRights(GetHandleRightsRequest& request,
                       GetHandleRightsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: GetHandleRights";
    zx_info_handle_basic_t info;
    ZX_ASSERT(ZX_OK == request.handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                                 nullptr));
    completer.Reply(info.rights);
  }

  void GetSignalableEventRights(GetSignalableEventRightsRequest& request,
                                GetSignalableEventRightsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: GetSignalableEventRights";
    zx_info_handle_basic_t info;
    ZX_ASSERT(ZX_OK == request.handle().get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                                 nullptr));
    completer.Reply(info.rights);
  }

  void EchoAsTransferableSignalableEvent(
      EchoAsTransferableSignalableEventRequest& request,
      EchoAsTransferableSignalableEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: EchoAsTransferableSignalableEvent";
    completer.Reply(zx::event(request.handle().release()));
  }

  void CreateEventWithoutTransferRight(
      CreateEventWithoutTransferRightCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateEventWithoutTransferRight";
    zx::event event, stripped;
    ZX_ASSERT(ZX_OK == zx::event::create(0, &event));
    ZX_ASSERT(ZX_OK == event.replace(ZX_RIGHT_SIGNAL, &stripped));
    completer.Reply(std::move(stripped));
  }

  void ByteVectorSize(ByteVectorSizeRequest& request,
                      ByteVectorSizeCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: ByteVectorSize";
    completer.Reply(static_cast<uint32_t>(request.vec().size()));
  }

  void HandleVectorSize(HandleVectorSizeRequest& request,
                        HandleVectorSizeCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: HandleVectorSize";
    completer.Reply(static_cast<uint32_t>(request.vec().size()));
  }

  void CreateNByteVector(CreateNByteVectorRequest& request,
                         CreateNByteVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateNByteVector";
    std::vector<uint8_t> bytes(request.n());
    completer.Reply(std::move(bytes));
  }

  void CreateNHandleVector(CreateNHandleVectorRequest& request,
                           CreateNHandleVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateNHandleVector";
    std::vector<zx::event> handles(request.n());
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    completer.Reply(std::move(handles));
  }

  void ByteAndHandleVectorSize(ByteAndHandleVectorSizeRequest& request,
                               ByteAndHandleVectorSizeCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: ByteAndHandleVectorSize";
    completer.Reply({{.num_bytes = static_cast<uint32_t>(request.bytes().size()),
                      .num_handles = static_cast<uint32_t>(request.handles().size())}});
  }

  void CreateNByteAndHandleVector(CreateNByteAndHandleVectorRequest& request,
                                  CreateNByteAndHandleVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateNByteAndHandleVector";
    std::vector<uint8_t> bytes(request.num_bytes());
    std::vector<zx::event> handles(request.num_handles());
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    completer.Reply({{.bytes = std::move(bytes), .handles = std::move(handles)}});
  }

  void DeferredTwoWay(DeferredTwoWayRequest& request,
                      DeferredTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: DeferredTwoWay(" << request.id() << ")";
    auto [it, inserted] = deferred_completers_.emplace(request.id(), completer.ToAsync());
    ZX_ASSERT(inserted);
    ZX_ASSERT(fidl::SendEvent(runner_binding_)->OnReceivedDeferredTwoWay({request.id()}).is_ok());
  }

  void OpenChild(OpenChildRequest& request, OpenChildCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OpenChild";
    fidl::BindServer(dispatcher_, std::move(request.server_end()),
                     std::make_unique<ChildTargetServer>());
  }

 private:
  std::unordered_map<uint32_t, DeferredTwoWayCompleter::Async> deferred_completers_;
};

class AjarTargetServer : public TargetServer<fidl_serversuite::AjarTarget> {
 public:
  using TargetServer::TargetServer;

  void StrictOneWay(StrictOneWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling AjarTarget request: StrictOneWay";
    ZX_ASSERT(fidl::SendEvent(runner_binding_)->OnReceivedAjarTargetStrictOneWay().is_ok());
  }

  void StrictTwoWay(StrictTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling AjarTarget request: StrictTwoWay";
    completer.Reply();
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fidl_serversuite::AjarTarget> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling AjarTarget request: (unknown method)";
    auto result = fidl::SendEvent(runner_binding_)
                      ->OnReceivedUnknownMethod(fidl_serversuite::UnknownMethodInfo(
                          metadata.method_ordinal, fidl_serversuite::UnknownMethodType::kOneWay));
    ZX_ASSERT(result.is_ok());
  }
};

class OpenTargetServer : public TargetServer<fidl_serversuite::OpenTarget> {
 public:
  using TargetServer::TargetServer;

  void StrictOneWay(StrictOneWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictOneWay";
    ZX_ASSERT(fidl::SendEvent(runner_binding_)->OnReceivedOpenTargetStrictOneWay().is_ok());
  }

  void FlexibleOneWay(FlexibleOneWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleOneWay";
    ZX_ASSERT(fidl::SendEvent(runner_binding_)->OnReceivedOpenTargetFlexibleOneWay().is_ok());
  }

  void StrictTwoWay(StrictTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictTwoWay";
    completer.Reply();
  }

  void StrictTwoWayFields(StrictTwoWayFieldsRequest& request,
                          StrictTwoWayFieldsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictTwoWayFields";
    completer.Reply(request.reply_with());
  }

  void StrictTwoWayErr(StrictTwoWayErrRequest& request,
                       StrictTwoWayErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictTwoWayErr";
    switch (request.Which()) {
      case fidl_serversuite::OpenTargetStrictTwoWayErrRequest::Tag::kReplySuccess:
        completer.Reply(fit::ok());
        break;
      case fidl_serversuite::OpenTargetStrictTwoWayErrRequest::Tag::kReplyError:
        completer.Reply(fit::error(request.reply_error().value()));
        break;
    }
  }

  void StrictTwoWayFieldsErr(StrictTwoWayFieldsErrRequest& request,
                             StrictTwoWayFieldsErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictTwoWayFieldsErr";
    switch (request.Which()) {
      case fidl_serversuite::OpenTargetStrictTwoWayFieldsErrRequest::Tag::kReplySuccess:
        completer.Reply(fit::ok(request.reply_success().value()));
        break;
      case fidl_serversuite::OpenTargetStrictTwoWayFieldsErrRequest::Tag::kReplyError:
        completer.Reply(fit::error(request.reply_error().value()));
        break;
    }
  }

  void FlexibleTwoWay(FlexibleTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleTwoWay";
    completer.Reply();
  }

  void FlexibleTwoWayFields(FlexibleTwoWayFieldsRequest& request,
                            FlexibleTwoWayFieldsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleTwoWayFields";
    completer.Reply(request.reply_with());
  }

  void FlexibleTwoWayErr(FlexibleTwoWayErrRequest& request,
                         FlexibleTwoWayErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleTwoWayErr";
    switch (request.Which()) {
      case fidl_serversuite::OpenTargetFlexibleTwoWayErrRequest::Tag::kReplySuccess:
        completer.Reply(fit::ok());
        break;
      case fidl_serversuite::OpenTargetFlexibleTwoWayErrRequest::Tag::kReplyError:
        completer.Reply(fit::error(request.reply_error().value()));
        break;
    }
  }

  void FlexibleTwoWayFieldsErr(FlexibleTwoWayFieldsErrRequest& request,
                               FlexibleTwoWayFieldsErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleTwoWayFieldsErr";
    switch (request.Which()) {
      case fidl_serversuite::OpenTargetFlexibleTwoWayFieldsErrRequest::Tag::kReplySuccess:
        completer.Reply(fit::ok(request.reply_success().value()));
        break;
      case fidl_serversuite::OpenTargetFlexibleTwoWayFieldsErrRequest::Tag::kReplyError:
        completer.Reply(fit::error(request.reply_error().value()));
        break;
    }
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fidl_serversuite::OpenTarget> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: (unknown method)";
    fidl_serversuite::UnknownMethodType method_type;
    switch (metadata.unknown_method_type) {
      case fidl::UnknownMethodType::kOneWay:
        method_type = fidl_serversuite::UnknownMethodType::kOneWay;
        break;
      case fidl::UnknownMethodType::kTwoWay:
        method_type = fidl_serversuite::UnknownMethodType::kTwoWay;
        break;
    }
    auto result = fidl::SendEvent(runner_binding_)
                      ->OnReceivedUnknownMethod(fidl_serversuite::UnknownMethodInfo(
                          metadata.method_ordinal, method_type));
    ZX_ASSERT(result.is_ok());
  }
};

class RunnerServer : public fidl::Server<fidl_serversuite::Runner> {
 public:
  explicit RunnerServer(async_dispatcher_t* dispatcher,
                        fidl::ServerEnd<fidl_serversuite::Runner> server_end)
      : dispatcher_(dispatcher),
        binding_(fidl::BindServer(dispatcher, std::move(server_end), this,
                                  std::mem_fn(&RunnerServer::OnUnbound))) {}

  void GetVersion(GetVersionCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: GetVersion";
    completer.Reply(fidl_serversuite::kServerSuiteVersion);
  }

  void CheckAlive(CheckAliveCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: CheckAlive";
    completer.Reply();
  }

  void Start(StartRequest& request, StartCompleter::Sync& completer) override {
    // Include the GoogleTest test name from the server suite harness.
    // This helps to clarify which logs belong to which test.
    snprintf(tag_, sizeof tag_, "ServerTest_%u", static_cast<uint32_t>(request.test()));
    FX_LOGST(INFO, tag_) << "Handling Runner request: Start";
    ZX_ASSERT_MSG(std::holds_alternative<std::monostate>(target_), "must only call Start() once");
    if (kDisabledTests.count(request.test()) != 0) {
      return completer.Reply(fit::error(fidl_serversuite::StartError::kTestDisabled));
    }
    switch (request.any_target().Which()) {
      case fidl_serversuite::AnyTarget::Tag::kClosed:
        FX_LOGST(INFO, tag_) << "Serving ClosedTarget...";
        target_.emplace<ClosedTargetServer>(
            dispatcher_, std::move(request.any_target().closed().value()), binding_, tag_);
        break;
      case fidl_serversuite::AnyTarget::Tag::kAjar:
        FX_LOGST(INFO, tag_) << "Serving AjarTarget...";
        target_.emplace<AjarTargetServer>(
            dispatcher_, std::move(request.any_target().ajar().value()), binding_, tag_);
        break;
      case fidl_serversuite::AnyTarget::Tag::kOpen: {
        FX_LOGST(INFO, tag_) << "Serving OpenTarget...";
        target_.emplace<OpenTargetServer>(
            dispatcher_, std::move(request.any_target().open().value()), binding_, tag_);
        break;
      }
    }
    completer.Reply(fit::ok());
  }

  void ShutdownWithEpitaph(ShutdownWithEpitaphRequest& request,
                           ShutdownWithEpitaphCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: ShutdownWithEpitaph";
    if (auto* target = std::get_if<ClosedTargetServer>(&target_)) {
      target->binding_.Close(request.epitaph_status());
    } else if (auto* target = std::get_if<AjarTargetServer>(&target_)) {
      target->binding_.Close(request.epitaph_status());
    } else if (auto* target = std::get_if<OpenTargetServer>(&target_)) {
      target->binding_.Close(request.epitaph_status());
    } else {
      ZX_PANIC("the target is not set");
    }
    completer.Reply();
  }

  void CloseWithoutEpitaph(CloseWithoutEpitaphCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: CloseWithoutEpitaph";
    if (auto* target = std::get_if<ClosedTargetServer>(&target_)) {
      target->binding_.Unbind();
    } else if (auto* target = std::get_if<AjarTargetServer>(&target_)) {
      target->binding_.Unbind();
    } else if (auto* target = std::get_if<OpenTargetServer>(&target_)) {
      target->binding_.Unbind();
    } else {
      ZX_PANIC("the target is not set");
    }
    completer.Reply();
  }

  void SendClosedTargetNoPayloadEvent(
      SendClosedTargetNoPayloadEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetNoPayloadEvent";
    ZX_ASSERT(fidl::SendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventNoPayload()
                  .is_ok());
    completer.Reply();
  }

  void SendClosedTargetStructPayloadEvent(
      SendClosedTargetStructPayloadEventRequest& request,
      SendClosedTargetStructPayloadEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetStructPayloadEvent";
    ZX_ASSERT(fidl::SendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventStructPayload({request.v()})
                  .is_ok());
    completer.Reply();
  }

  void SendClosedTargetTablePayloadEvent(
      SendClosedTargetTablePayloadEventRequest& request,
      SendClosedTargetTablePayloadEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetTablePayloadEvent";
    fidl_serversuite::TablePayload payload({.v = request.v()});
    ZX_ASSERT(fidl::SendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventTablePayload(payload)
                  .is_ok());
    completer.Reply();
  }

  void SendClosedTargetUnionPayloadEvent(
      SendClosedTargetUnionPayloadEventRequest& request,
      SendClosedTargetUnionPayloadEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetUnionPayloadEvent";
    ZX_ASSERT(fidl::SendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventUnionPayload(fidl_serversuite::UnionPayload::WithV(request.v()))
                  .is_ok());
    completer.Reply();
  }

  void SendClosedTargetTransferableSignalableEvent(
      SendClosedTargetTransferableSignalableEventRequest& request,
      SendClosedTargetTransferableSignalableEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetTransferableSignalableEvent";
    // Do not assert is_ok(): handle rights/type error tests expect WRITE_FAILURE teardown.
    (void)fidl::SendEvent(std::get<ClosedTargetServer>(target_).binding_)
        ->OnEventTransferableSignalableEvent(zx::event(request.handle().release()));
    completer.Reply();
  }

  void SendClosedTargetByteVectorEvent(
      SendClosedTargetByteVectorEventRequest& request,
      SendClosedTargetByteVectorEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetByteVectorEvent";
    std::vector<uint8_t> bytes(request.n());
    // Do not assert is_ok(): limit tests expect WRITE_FAILURE teardown when exceeding limits.
    (void)fidl::SendEvent(std::get<ClosedTargetServer>(target_).binding_)
        ->OnEventByteVector({std::move(bytes)});
    completer.Reply();
  }

  void SendClosedTargetHandleVectorEvent(
      SendClosedTargetHandleVectorEventRequest& request,
      SendClosedTargetHandleVectorEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetHandleVectorEvent";
    std::vector<zx::event> handles(request.n());
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    // Do not assert is_ok(): limit tests expect WRITE_FAILURE teardown when exceeding limits.
    (void)fidl::SendEvent(std::get<ClosedTargetServer>(target_).binding_)
        ->OnEventHandleVector({std::move(handles)});
    completer.Reply();
  }

  void SendAjarTargetStrictEvent(SendAjarTargetStrictEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendAjarTargetStrictEvent";
    ZX_ASSERT(fidl::SendEvent(std::get<AjarTargetServer>(target_).binding_)->StrictEvent().is_ok());
    completer.Reply();
  }

  void SendAjarTargetFlexibleEvent(SendAjarTargetFlexibleEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendAjarTargetFlexibleEvent";
    ZX_ASSERT(
        fidl::SendEvent(std::get<AjarTargetServer>(target_).binding_)->FlexibleEvent().is_ok());
    completer.Reply();
  }

  void SendOpenTargetStrictEvent(SendOpenTargetStrictEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendOpenTargetStrictEvent";
    ZX_ASSERT(fidl::SendEvent(std::get<OpenTargetServer>(target_).binding_)->StrictEvent().is_ok());
    completer.Reply();
  }

  void SendOpenTargetFlexibleEvent(SendOpenTargetFlexibleEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendOpenTargetFlexibleEvent";
    ZX_ASSERT(
        fidl::SendEvent(std::get<OpenTargetServer>(target_).binding_)->FlexibleEvent().is_ok());
    completer.Reply();
  }

  void CompleteDeferredTwoWay(CompleteDeferredTwoWayRequest& request,
                              CompleteDeferredTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: CompleteDeferredTwoWay(" << request.id()
                         << ")";
    std::get<ClosedTargetServer>(target_).CompleteDeferredTwoWay(request.id());
    completer.Reply();
  }

  void DropDeferredTwoWay(DropDeferredTwoWayRequest& request,
                          DropDeferredTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: DropDeferredTwoWay(" << request.id() << ")";
    std::get<ClosedTargetServer>(target_).DropDeferredTwoWay(request.id());
    completer.Reply();
  }

 private:
  void OnUnbound(fidl::UnbindInfo info, fidl::ServerEnd<fidl_serversuite::Runner> server_end) {
    if (!info.is_peer_closed()) {
      ZX_PANIC("Runner failed: %s", info.FormatDescription().c_str());
    }
    delete this;
  }

  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingRef<fidl_serversuite::Runner> binding_;
  std::variant<std::monostate, ClosedTargetServer, AjarTargetServer, OpenTargetServer> target_;
  char tag_[32] = "";
};

}  // namespace

int main(int argc, const char** argv) {
  fuchsia_logging::LogSettingsBuilder builder;
  builder.WithTags({"cpp"}).BuildAndInitialize();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  auto outgoing = component::OutgoingDirectory(loop.dispatcher());
  ZX_ASSERT(outgoing.ServeFromStartupInfo().is_ok());
  auto result = outgoing.AddUnmanagedProtocol<fidl_serversuite::Runner>(
      [&](fidl::ServerEnd<fidl_serversuite::Runner> server_end) {
        FX_LOGS(INFO) << "Serving Runner...";
        // RunnerServer deletes itself when it unbinds.
        new RunnerServer(loop.dispatcher(), std::move(server_end));
      });
  ZX_ASSERT(result.is_ok());
  FX_LOGS(INFO) << "CPP serversuite server: ready!";
  return loop.Run();
}
