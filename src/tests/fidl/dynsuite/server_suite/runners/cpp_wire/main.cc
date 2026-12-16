// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.serversuite/cpp/wire_messaging.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/syslog/cpp/macros.h>

#include <iostream>
#include <memory>
#include <set>
#include <unordered_map>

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
    // C++ wire WireCodingTraits<Union>::Encode does not reject unknown flexible
    // union variants (it writes an empty envelope instead of setting an encode error).
    fidl_serversuite::Test::kReencodeUnknownFlexibleUnionFails,
    // C++ wire Dispatch routes epitaphs with FLEXIBLE dynamic flag and txid == 0
    // to handle_unknown_method instead of rejecting them as unexpected messages.
    fidl_serversuite::Test::kServerReceivesEpitaphFlexibleOpenProtocol,
    fidl_serversuite::Test::kServerReceivesEpitaphFlexibleAjarProtocol,
};

class ChildTargetServer : public fidl::WireServer<fidl_serversuite::ChildTarget> {
 public:
  void Echo(EchoRequestView request, EchoCompleter::Sync& completer) override {
    completer.Reply(request->v);
  }
};

template <typename Protocol>
class TargetServer : public fidl::WireServer<Protocol> {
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
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)->OnTeardown({reason}).ok());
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
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)->OnReceivedClosedTargetOneWayNoPayload().ok());
  }

  void OneWayStructPayload(OneWayStructPayloadRequestView request,
                           OneWayStructPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayStructPayload";
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(
                      fidl_serversuite::wire::OneWayPayload::WithStructV(request->v))
                  .ok());
  }

  void OneWayTablePayload(OneWayTablePayloadRequestView request,
                          OneWayTablePayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayTablePayload";
    ZX_ASSERT(request->has_v());
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(
                      fidl_serversuite::wire::OneWayPayload::WithTableV(request->v()))
                  .ok());
  }

  void OneWayUnionPayload(OneWayUnionPayloadRequestView request,
                          OneWayUnionPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayUnionPayload";
    ZX_ASSERT(request->is_v());
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(
                      fidl_serversuite::wire::OneWayPayload::WithUnionV(request->v()))
                  .ok());
  }

  void OneWaySignalableEvent(OneWaySignalableEventRequestView request,
                             OneWaySignalableEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWaySignalableEvent";
    zx_info_handle_basic_t info;
    ZX_ASSERT(ZX_OK == request->handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                                nullptr));
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(
                      fidl_serversuite::wire::OneWayPayload::WithRights(info.rights))
                  .ok());
  }

  void OneWayByteVector(OneWayByteVectorRequestView request,
                        OneWayByteVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayByteVector";
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(fidl_serversuite::wire::OneWayPayload::WithCount(
                      static_cast<uint32_t>(request->vec.size())))
                  .ok());
  }

  void OneWayHandleVector(OneWayHandleVectorRequestView request,
                          OneWayHandleVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OneWayHandleVector";
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)
                  ->OnReceivedClosedTargetOneWay(fidl_serversuite::wire::OneWayPayload::WithCount(
                      static_cast<uint32_t>(request->vec.size())))
                  .ok());
  }

  void TwoWayNoPayload(TwoWayNoPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: ";
    completer.Reply();
  }

  void TwoWayStructPayload(TwoWayStructPayloadRequestView request,
                           TwoWayStructPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayStructPayload";
    completer.Reply(request->v);
  }

  void TwoWayTablePayload(TwoWayTablePayloadRequestView request,
                          TwoWayTablePayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayTablePayload";
    fidl::Arena arena;
    auto builder = fidl_serversuite::wire::TablePayload::Builder(arena);
    if (request->has_v()) {
      builder.v(request->v());
    }
    completer.Reply(builder.Build());
  }

  void TwoWayUnionPayload(TwoWayUnionPayloadRequestView request,
                          TwoWayUnionPayloadCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayUnionPayload";
    completer.Reply(*request);
  }

  void TwoWayResult(TwoWayResultRequestView request,
                    TwoWayResultCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: TwoWayResult";
    switch (request->Which()) {
      case fidl_serversuite::wire::ClosedTargetTwoWayResultRequest::Tag::kPayload: {
        completer.ReplySuccess(request->payload());
        return;
      }
      case fidl_serversuite::wire::ClosedTargetTwoWayResultRequest::Tag::kError:
        completer.ReplyError(request->error());
        return;
    }
  }

  void GetHandleRights(GetHandleRightsRequestView request,
                       GetHandleRightsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: GetHandleRights";
    zx_info_handle_basic_t info;
    ZX_ASSERT(ZX_OK == request->handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                                nullptr));
    completer.Reply(info.rights);
  }

  void GetSignalableEventRights(GetSignalableEventRightsRequestView request,
                                GetSignalableEventRightsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: GetSignalableEventRights";
    zx_info_handle_basic_t info;
    ZX_ASSERT(ZX_OK == request->handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                                nullptr));
    completer.Reply(info.rights);
  }

  void EchoAsTransferableSignalableEvent(
      EchoAsTransferableSignalableEventRequestView request,
      EchoAsTransferableSignalableEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: EchoAsTransferableSignalableEvent";
    completer.Reply(zx::event(request->handle.release()));
  }

  void CreateEventWithoutTransferRight(
      CreateEventWithoutTransferRightCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateEventWithoutTransferRight";
    zx::event event, stripped;
    ZX_ASSERT(ZX_OK == zx::event::create(0, &event));
    ZX_ASSERT(ZX_OK == event.replace(ZX_RIGHT_SIGNAL, &stripped));
    completer.Reply(std::move(stripped));
  }

  void ByteVectorSize(ByteVectorSizeRequestView request,
                      ByteVectorSizeCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: ByteVectorSize";
    completer.Reply(static_cast<uint32_t>(request->vec.size()));
  }

  void HandleVectorSize(HandleVectorSizeRequestView request,
                        HandleVectorSizeCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: HandleVectorSize";
    completer.Reply(static_cast<uint32_t>(request->vec.size()));
  }

  void CreateNByteVector(CreateNByteVectorRequestView request,
                         CreateNByteVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateNByteVector";
    std::vector<uint8_t> bytes(request->n);
    completer.Reply(fidl::VectorView<uint8_t>::FromExternal(bytes));
  }

  void CreateNHandleVector(CreateNHandleVectorRequestView request,
                           CreateNHandleVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateNHandleVector";
    std::vector<zx::event> handles(request->n);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    completer.Reply(fidl::VectorView<zx::event>::FromExternal(handles));
  }

  void ByteAndHandleVectorSize(ByteAndHandleVectorSizeRequestView request,
                               ByteAndHandleVectorSizeCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: ByteAndHandleVectorSize";
    completer.Reply(static_cast<uint32_t>(request->bytes.size()),
                    static_cast<uint32_t>(request->handles.size()));
  }

  void CreateNByteAndHandleVector(CreateNByteAndHandleVectorRequestView request,
                                  CreateNByteAndHandleVectorCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: CreateNByteAndHandleVector";
    std::vector<uint8_t> bytes(request->num_bytes);
    std::vector<zx::event> handles(request->num_handles);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    completer.Reply(fidl::VectorView<uint8_t>::FromExternal(bytes),
                    fidl::VectorView<zx::event>::FromExternal(handles));
  }

  void DeferredTwoWay(DeferredTwoWayRequestView request,
                      DeferredTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: DeferredTwoWay(" << request->id << ")";
    auto [it, inserted] = deferred_completers_.emplace(request->id, completer.ToAsync());
    ZX_ASSERT(inserted);
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)->OnReceivedDeferredTwoWay(request->id).ok());
  }

  void OpenChild(OpenChildRequestView request, OpenChildCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling ClosedTarget request: OpenChild";
    fidl::BindServer(dispatcher_, std::move(request->server_end),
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
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)->OnReceivedAjarTargetStrictOneWay().ok());
  }

  void StrictTwoWay(StrictTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling AjarTarget request: StrictTwoWay";
    completer.Reply();
  }

 protected:
  void handle_unknown_method(fidl::UnknownMethodMetadata<fidl_serversuite::AjarTarget> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling AjarTarget request: (unknown method)";
    auto result = fidl::WireSendEvent(runner_binding_)
                      ->OnReceivedUnknownMethod(metadata.method_ordinal,
                                                fidl_serversuite::wire::UnknownMethodType::kOneWay);
    ZX_ASSERT(result.ok());
  }
};

class OpenTargetServer : public TargetServer<fidl_serversuite::OpenTarget> {
 public:
  using TargetServer::TargetServer;

  void StrictOneWay(StrictOneWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictOneWay";
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)->OnReceivedOpenTargetStrictOneWay().ok());
  }

  void FlexibleOneWay(FlexibleOneWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleOneWay";
    ZX_ASSERT(fidl::WireSendEvent(runner_binding_)->OnReceivedOpenTargetFlexibleOneWay().ok());
  }

  void StrictTwoWay(StrictTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: ";
    completer.Reply();
  }

  void StrictTwoWayFields(StrictTwoWayFieldsRequestView request,
                          StrictTwoWayFieldsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictTwoWayFields";
    completer.Reply(request->reply_with);
  }

  void StrictTwoWayErr(StrictTwoWayErrRequestView request,
                       StrictTwoWayErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictTwoWayErr";
    switch (request->Which()) {
      case fidl_serversuite::wire::OpenTargetStrictTwoWayErrRequest::Tag::kReplySuccess:
        completer.ReplySuccess();
        break;
      case fidl_serversuite::wire::OpenTargetStrictTwoWayErrRequest::Tag::kReplyError:
        completer.ReplyError(request->reply_error());
        break;
    }
  }

  void StrictTwoWayFieldsErr(StrictTwoWayFieldsErrRequestView request,
                             StrictTwoWayFieldsErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: StrictTwoWayFieldsErr";
    switch (request->Which()) {
      case fidl_serversuite::wire::OpenTargetStrictTwoWayFieldsErrRequest::Tag::kReplySuccess:
        completer.ReplySuccess(request->reply_success());
        break;
      case fidl_serversuite::wire::OpenTargetStrictTwoWayFieldsErrRequest::Tag::kReplyError:
        completer.ReplyError(request->reply_error());
        break;
    }
  }

  void FlexibleTwoWay(FlexibleTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: ";
    completer.Reply();
  }

  void FlexibleTwoWayFields(FlexibleTwoWayFieldsRequestView request,
                            FlexibleTwoWayFieldsCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleTwoWayFields";
    completer.Reply(request->reply_with);
  }

  void FlexibleTwoWayErr(FlexibleTwoWayErrRequestView request,
                         FlexibleTwoWayErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleTwoWayErr";
    switch (request->Which()) {
      case fidl_serversuite::wire::OpenTargetFlexibleTwoWayErrRequest::Tag::kReplySuccess:
        completer.ReplySuccess();
        break;
      case fidl_serversuite::wire::OpenTargetFlexibleTwoWayErrRequest::Tag::kReplyError:
        completer.ReplyError(request->reply_error());
        break;
    }
  }

  void FlexibleTwoWayFieldsErr(FlexibleTwoWayFieldsErrRequestView request,
                               FlexibleTwoWayFieldsErrCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling OpenTarget request: FlexibleTwoWayFieldsErr";
    switch (request->Which()) {
      case fidl_serversuite::wire::OpenTargetFlexibleTwoWayFieldsErrRequest::Tag::kReplySuccess:
        completer.ReplySuccess(request->reply_success());
        break;
      case fidl_serversuite::wire::OpenTargetFlexibleTwoWayFieldsErrRequest::Tag::kReplyError:
        completer.ReplyError(request->reply_error());
        break;
    }
  }

 protected:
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
    auto result = fidl::WireSendEvent(runner_binding_)
                      ->OnReceivedUnknownMethod(metadata.method_ordinal, method_type);
    ZX_ASSERT(result.ok());
  }
};

class RunnerServer : public fidl::WireServer<fidl_serversuite::Runner> {
 public:
  explicit RunnerServer(async_dispatcher_t* dispatcher,
                        fidl::ServerEnd<fidl_serversuite::Runner> server_end)
      : dispatcher_(dispatcher),
        binding_(fidl::BindServer(dispatcher, std::move(server_end), this,
                                  std::mem_fn(&RunnerServer::OnUnbound))) {}

  void GetVersion(GetVersionCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: GetVersion";
    completer.Reply(fidl_serversuite::wire::kServerSuiteVersion);
  }

  void CheckAlive(CheckAliveCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: CheckAlive";
    completer.Reply();
  }

  void Start(StartRequestView request, StartCompleter::Sync& completer) override {
    // Include the GoogleTest test name from the server suite harness.
    // This helps to clarify which logs belong to which test.
    snprintf(tag_, sizeof tag_, "ServerTest_%u", static_cast<uint32_t>(request->test));
    FX_LOGST(INFO, tag_) << "Handling Runner request: Start";
    ZX_ASSERT_MSG(std::holds_alternative<std::monostate>(target_), "must only call Start() once");
    if (kDisabledTests.count(request->test) != 0) {
      return completer.Reply(fit::error(fidl_serversuite::StartError::kTestDisabled));
    }
    switch (request->any_target.Which()) {
      case fidl_serversuite::wire::AnyTarget::Tag::kClosed:
        FX_LOGST(INFO, tag_) << "Serving ClosedTarget...";
        target_.emplace<ClosedTargetServer>(dispatcher_, std::move(request->any_target.closed()),
                                            binding_, tag_);
        break;
      case fidl_serversuite::wire::AnyTarget::Tag::kAjar:
        FX_LOGST(INFO, tag_) << "Serving AjarTarget...";
        target_.emplace<AjarTargetServer>(dispatcher_, std::move(request->any_target.ajar()),
                                          binding_, tag_);
        break;
      case fidl_serversuite::wire::AnyTarget::Tag::kOpen: {
        FX_LOGST(INFO, tag_) << "Serving OpenTarget...";
        target_.emplace<OpenTargetServer>(dispatcher_, std::move(request->any_target.open()),
                                          binding_, tag_);
        break;
      }
    }
    completer.Reply(fit::ok());
  }

  void ShutdownWithEpitaph(ShutdownWithEpitaphRequestView request,
                           ShutdownWithEpitaphCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: ShutdownWithEpitaph";
    if (auto* target = std::get_if<ClosedTargetServer>(&target_)) {
      target->binding_.Close(request->epitaph_status);
    } else if (auto* target = std::get_if<AjarTargetServer>(&target_)) {
      target->binding_.Close(request->epitaph_status);
    } else if (auto* target = std::get_if<OpenTargetServer>(&target_)) {
      target->binding_.Close(request->epitaph_status);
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
    ZX_ASSERT(fidl::WireSendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventNoPayload()
                  .ok());
    completer.Reply();
  }

  void SendClosedTargetStructPayloadEvent(
      SendClosedTargetStructPayloadEventRequestView request,
      SendClosedTargetStructPayloadEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetStructPayloadEvent";
    ZX_ASSERT(fidl::WireSendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventStructPayload(request->v)
                  .ok());
    completer.Reply();
  }

  void SendClosedTargetTablePayloadEvent(
      SendClosedTargetTablePayloadEventRequestView request,
      SendClosedTargetTablePayloadEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetTablePayloadEvent";
    fidl::Arena arena;
    auto payload = fidl_serversuite::wire::TablePayload::Builder(arena).v(request->v).Build();
    ZX_ASSERT(fidl::WireSendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventTablePayload(payload)
                  .ok());
    completer.Reply();
  }

  void SendClosedTargetUnionPayloadEvent(
      SendClosedTargetUnionPayloadEventRequestView request,
      SendClosedTargetUnionPayloadEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetUnionPayloadEvent";
    ZX_ASSERT(fidl::WireSendEvent(std::get<ClosedTargetServer>(target_).binding_)
                  ->OnEventUnionPayload(fidl_serversuite::wire::UnionPayload::WithV(request->v))
                  .ok());
    completer.Reply();
  }

  void SendClosedTargetTransferableSignalableEvent(
      SendClosedTargetTransferableSignalableEventRequestView request,
      SendClosedTargetTransferableSignalableEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetTransferableSignalableEvent";
    // Do not assert ok(): handle rights/type error tests expect WRITE_FAILURE teardown.
    (void)fidl::WireSendEvent(std::get<ClosedTargetServer>(target_).binding_)
        ->OnEventTransferableSignalableEvent(zx::event(request->handle.release()));
    completer.Reply();
  }

  void SendClosedTargetByteVectorEvent(
      SendClosedTargetByteVectorEventRequestView request,
      SendClosedTargetByteVectorEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetByteVectorEvent";
    std::vector<uint8_t> bytes(request->n);
    // Do not assert ok(): limit tests expect WRITE_FAILURE teardown when exceeding limits.
    (void)fidl::WireSendEvent(std::get<ClosedTargetServer>(target_).binding_)
        ->OnEventByteVector(fidl::VectorView<uint8_t>::FromExternal(bytes));
    completer.Reply();
  }

  void SendClosedTargetHandleVectorEvent(
      SendClosedTargetHandleVectorEventRequestView request,
      SendClosedTargetHandleVectorEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendClosedTargetHandleVectorEvent";
    std::vector<zx::event> handles(request->n);
    for (auto& handle : handles) {
      ZX_ASSERT(ZX_OK == zx::event::create(0, &handle));
    }
    // Do not assert ok(): limit tests expect WRITE_FAILURE teardown when exceeding limits.
    (void)fidl::WireSendEvent(std::get<ClosedTargetServer>(target_).binding_)
        ->OnEventHandleVector(fidl::VectorView<zx::event>::FromExternal(handles));
    completer.Reply();
  }

  void SendAjarTargetStrictEvent(SendAjarTargetStrictEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendAjarTargetStrictEvent";
    ZX_ASSERT(
        fidl::WireSendEvent(std::get<AjarTargetServer>(target_).binding_)->StrictEvent().ok());
    completer.Reply();
  }

  void SendAjarTargetFlexibleEvent(SendAjarTargetFlexibleEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendAjarTargetFlexibleEvent";
    ZX_ASSERT(
        fidl::WireSendEvent(std::get<AjarTargetServer>(target_).binding_)->FlexibleEvent().ok());
    completer.Reply();
  }

  void SendOpenTargetStrictEvent(SendOpenTargetStrictEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendOpenTargetStrictEvent";
    ZX_ASSERT(
        fidl::WireSendEvent(std::get<OpenTargetServer>(target_).binding_)->StrictEvent().ok());
    completer.Reply();
  }

  void SendOpenTargetFlexibleEvent(SendOpenTargetFlexibleEventCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: SendOpenTargetFlexibleEvent";
    ZX_ASSERT(
        fidl::WireSendEvent(std::get<OpenTargetServer>(target_).binding_)->FlexibleEvent().ok());
    completer.Reply();
  }

  void CompleteDeferredTwoWay(CompleteDeferredTwoWayRequestView request,
                              CompleteDeferredTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: CompleteDeferredTwoWay(" << request->id
                         << ")";
    std::get<ClosedTargetServer>(target_).CompleteDeferredTwoWay(request->id);
    completer.Reply();
  }

  void DropDeferredTwoWay(DropDeferredTwoWayRequestView request,
                          DropDeferredTwoWayCompleter::Sync& completer) override {
    FX_LOGST(INFO, tag_) << "Handling Runner request: DropDeferredTwoWay(" << request->id << ")";
    std::get<ClosedTargetServer>(target_).DropDeferredTwoWay(request->id);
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
  builder.WithTags({"cpp_wire"}).BuildAndInitialize();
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
  FX_LOGS(INFO) << "CPP Wire serversuite server: ready!";
  return loop.Run();
}
