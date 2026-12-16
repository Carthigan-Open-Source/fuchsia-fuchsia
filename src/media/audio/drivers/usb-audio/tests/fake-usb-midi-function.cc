// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/media/audio/drivers/usb-audio/tests/fake-usb-midi-function.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <zircon/status.h>

#include <utility>

#include <usb/audio.h>
#include <usb/descriptors.h>

namespace fake_usb_midi {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace ffunction = fuchsia_hardware_usb_function;

namespace {

template <typename T>
void AppendBytes(std::vector<uint8_t>& out, const T& value) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&value);
  out.insert(out.end(), bytes, bytes + sizeof(T));
}

zx_status_t FidlStatus(const auto& error) {
  return error.is_framework_error() ? error.framework_error().status() : error.domain_error();
}

bool IsExpectedTeardownError(zx_status_t status) {
  return status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_IO_NOT_PRESENT;
}

bool IsParkedCompletionStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_BAD_STATE || status == ZX_ERR_IO_REFUSED;
}

ffunction::EndpointConfiguration MakeBulkEndpointConfig(uint16_t max_packet_size) {
  ffunction::EndpointDescriptor desc;
  desc.bm_attributes(fidl::ToUnderlying(fdescriptor::EndpointType::kBulk));
  desc.w_max_packet_size(max_packet_size);
  desc.b_interval(0);
  ffunction::EndpointConfiguration config;
  config.descriptor(std::move(desc));
  return config;
}

}  // namespace

std::vector<uint8_t> FakeUsbMidiFunction::BuildDescriptors() const {
  std::vector<uint8_t> descriptors;

  // Standard Audio Control interface (alt 0, 0 endpoints).
  AppendBytes(descriptors,
              usb_interface_info_descriptor_t{
                  .b_length = sizeof(usb_interface_info_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                  .b_interface_number = ac_iface_,
                  .b_alternate_setting = 0,
                  .b_num_endpoints = 0,
                  .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kAudio),
                  .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::AudioSubclass::kControl),
                  .b_interface_protocol = 0,
                  .i_interface = 0,
              });

  // Class-specific Audio Control header referencing `ms_iface_`.
  const uint16_t ac_header_len = static_cast<uint16_t>(sizeof(usb_audio_ac_header_desc) + 1);
  AppendBytes(
      descriptors,
      usb_audio_ac_header_desc{
          .bLength = static_cast<uint8_t>(ac_header_len),
          .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
          .bDescriptorSubtype = fidl::ToUnderlying(fdescriptor::AudioAcDescriptorSubtype::kHeader),
          .bcdADC = htole16(0x0100),
          .wTotalLength = htole16(ac_header_len),
          .bInCollection = 1,
      });
  descriptors.push_back(ms_iface_);

  // Standard MIDI Streaming interface (alt 0, Bulk OUT + Bulk IN endpoints).
  AppendBytes(
      descriptors,
      usb_interface_info_descriptor_t{
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = ms_iface_,
          .b_alternate_setting = 0,
          .b_num_endpoints = 2,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kAudio),
          .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::AudioSubclass::kMidiStreaming),
          .b_interface_protocol = 0,
          .i_interface = 0,
      });

  // Bulk OUT endpoint (host -> peripheral, UsbMidiSink).
  AppendBytes(descriptors,
              usb_endpoint_info_descriptor_t{
                  .b_length = sizeof(usb_endpoint_info_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                  .b_endpoint_address = ep_out_addr_,
                  .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
                  .w_max_packet_size = htole16(kMaxPacketSize),
                  .b_interval = 0,
              });

  // Bulk IN endpoint (peripheral -> host, UsbMidiSource).
  AppendBytes(descriptors,
              usb_endpoint_info_descriptor_t{
                  .b_length = sizeof(usb_endpoint_info_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                  .b_endpoint_address = ep_in_addr_,
                  .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
                  .w_max_packet_size = htole16(kMaxPacketSize),
                  .b_interval = 0,
              });

  return descriptors;
}

zx::result<> FakeUsbMidiFunction::Start(fdf::DriverContext context) {
  zx::result client = context.incoming().Connect<ffunction::UsbFunctionService::Device>();
  if (client.is_error()) {
    fdf::error("Failed to connect to UsbFunctionService: {}", client);
    return client.take_error();
  }
  function_ = fidl::SyncClient(std::move(*client));

  zx::result ep_out = fidl::CreateEndpoints<fendpoint::Endpoint>();
  if (ep_out.is_error()) {
    return ep_out.take_error();
  }
  zx::result ep_in = fidl::CreateEndpoints<fendpoint::Endpoint>();
  if (ep_in.is_error()) {
    return ep_in.take_error();
  }

  std::vector<ffunction::EndpointResource> endpoints;
  endpoints.emplace_back(fdescriptor::EndpointDirection::kOut, std::move(ep_out->server),
                         fendpoint::EndpointInfo::WithBulk({}), kMaxPacketSize);
  endpoints.emplace_back(fdescriptor::EndpointDirection::kIn, std::move(ep_in->server),
                         fendpoint::EndpointInfo::WithBulk({}), kMaxPacketSize);

  ffunction::UsbFunctionAllocResourcesRequest alloc_req;
  alloc_req.interface_count(2);
  alloc_req.endpoints(std::move(endpoints));

  fidl::Result alloc_result = function_->AllocResources(std::move(alloc_req));
  if (alloc_result.is_error()) {
    fdf::error("AllocResources failed: {}", alloc_result.error_value().FormatDescription());
    return zx::error(FidlStatus(alloc_result.error_value()));
  }

  const auto& resp = alloc_result.value();
  if (resp.interface_nums().size() != 2 || resp.endpoint_addrs().size() != 2) {
    fdf::error("Unexpected AllocResources counts: {} ifaces, {} eps", resp.interface_nums().size(),
               resp.endpoint_addrs().size());
    return zx::error(ZX_ERR_INTERNAL);
  }
  ac_iface_ = resp.interface_nums()[0];
  ms_iface_ = resp.interface_nums()[1];
  ep_out_addr_ = resp.endpoint_addrs()[0];
  ep_in_addr_ = resp.endpoint_addrs()[1];

  auto close_eps_on_error = fit::defer([this] {
    ep_out_.Close();
    ep_in_.Close();
  });

  ep_out_.SetOnUnbind([this](fidl::UnbindInfo) {
    ep_out_unbound_ = true;
    MaybeFinishUnconfigure();
  });
  ep_in_.SetOnUnbind([this](fidl::UnbindInfo) {
    ep_in_unbound_ = true;
    MaybeFinishUnconfigure();
  });

  zx_status_t status = ep_out_.Init(std::move(ep_out->client), dispatcher());
  if (status != ZX_OK) {
    fdf::error("ep_out_.Init failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  status = ep_in_.Init(std::move(ep_in->client), dispatcher());
  if (status != ZX_OK) {
    fdf::error("ep_in_.Init failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  if (ep_out_.AddRequests(kReqCount, kMaxPacketSize) != kReqCount ||
      ep_in_.AddRequests(kReqCount, kMaxPacketSize) != kReqCount) {
    fdf::error("Failed to allocate endpoint requests");
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  // Clean/invalidate newly allocated OUT (peripheral RX) buffers once before first DMA.
  std::vector<::usb::FidlRequest> out_reqs;
  out_reqs.reserve(kReqCount);
  auto return_out_reqs = fit::defer([this, &out_reqs] {
    for (auto& r : out_reqs) {
      ep_out_.PutRequest(std::move(r));
    }
  });
  while (std::optional<::usb::FidlRequest> req = ep_out_.GetRequest()) {
    status = req->CacheFlushInvalidate(ep_out_.GetMapped());
    out_reqs.push_back(std::move(*req));
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return_out_reqs.call();

  zx::result iface_endpoints = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
  if (iface_endpoints.is_error()) {
    return iface_endpoints.take_error();
  }
  binding_.emplace(dispatcher(), std::move(iface_endpoints->server), this,
                   fidl::kIgnoreBindingClosure);

  ffunction::UsbFunctionConfigureRequest config_req;
  config_req.configuration(BuildDescriptors());
  config_req.iface(std::move(iface_endpoints->client));

  fidl::Result config_result = function_->Configure(std::move(config_req));
  if (config_result.is_error()) {
    fdf::error("Configure failed: {}", config_result.error_value().FormatDescription());
    binding_.reset();
    return zx::error(FidlStatus(config_result.error_value()));
  }

  close_eps_on_error.cancel();
  return zx::ok();
}

void FakeUsbMidiFunction::CancelEndpoint(::usb::EndpointClient<FakeUsbMidiFunction>& ep,
                                         bool& unbound, const char* name) {
  if (unbound || !ep.client().is_valid()) {
    unbound = true;
    return;
  }
  fidl::WireResult result = ep.client().wire_sync()->CancelAll();
  const zx_status_t status =
      !result.ok() ? result.status() : (result->is_error() ? result->error_value() : ZX_OK);
  if (status == ZX_ERR_PEER_CLOSED) {
    unbound = true;
  }
  if (status != ZX_OK && !IsExpectedTeardownError(status)) {
    fdf::warn("CancelAll({}) failed: {}", name, zx_status_get_string(status));
  }
}

void FakeUsbMidiFunction::DisableEndpoint(uint8_t addr, const char* context) {
  if (!function_.is_valid()) {
    return;
  }
  if (fidl::Result disable_res = function_->DisableEndpoint({addr});
      disable_res.is_error() && !IsExpectedTeardownError(FidlStatus(disable_res.error_value()))) {
    fdf::warn("DisableEndpoint(0x{:02x}) failed during {}: {}", addr, context,
              disable_res.error_value().FormatDescription());
  }
}

void FakeUsbMidiFunction::DisableEndpoints(const char* context) {
  DisableEndpoint(ep_out_addr_, context);
  DisableEndpoint(ep_in_addr_, context);
}

bool FakeUsbMidiFunction::AllRequestsDrained() {
  const bool out_drained = ep_out_unbound_ || ep_out_.GetInFlightCount() == 0;
  const bool in_drained = ep_in_unbound_ || ep_in_.GetInFlightCount() == 0;
  return out_drained && in_drained;
}

void FakeUsbMidiFunction::MaybeFinishUnconfigure() {
  if (state_ != State::kUnconfiguring || !AllRequestsDrained()) {
    return;
  }
  state_ = State::kUnconfigured;
  DisableEndpoints("unconfigure");
  auto completers = std::exchange(pending_unconfigure_completers_, {});
  for (auto& completer : completers) {
    completer.Reply(zx::ok());
  }
}

void FakeUsbMidiFunction::Stop(fdf::StopCompleter completer) {
  const bool was_enabled = state_ != State::kUnconfigured;
  state_ = State::kUnconfigured;
  parked_ = false;
  pending_tx_.clear();
  CancelEndpoint(ep_out_, ep_out_unbound_, "out");
  CancelEndpoint(ep_in_, ep_in_unbound_, "in");
  if (was_enabled) {
    DisableEndpoints("stop");
  }
  auto pending_completers = std::exchange(pending_unconfigure_completers_, {});
  for (auto& pending : pending_completers) {
    pending.Reply(zx::error(ZX_ERR_CANCELED));
  }
  ep_out_.Close();
  ep_in_.Close();
  binding_.reset();
  completer(zx::ok());
}

void FakeUsbMidiFunction::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void FakeUsbMidiFunction::SetConfigured(SetConfiguredRequest& request,
                                        SetConfiguredCompleter::Sync& completer) {
  if (!request.configured()) {
    if (state_ == State::kUnconfigured) {
      completer.Reply(zx::ok());
      return;
    }
    pending_unconfigure_completers_.push_back(completer.ToAsync());
    if (state_ == State::kUnconfiguring) {
      MaybeFinishUnconfigure();
      return;
    }
    state_ = State::kUnconfiguring;
    parked_ = false;
    pending_tx_.clear();
    CancelEndpoint(ep_out_, ep_out_unbound_, "out");
    CancelEndpoint(ep_in_, ep_in_unbound_, "in");
    MaybeFinishUnconfigure();
    return;
  }

  if (state_ == State::kConfigured) {
    completer.Reply(zx::ok());
    return;
  }
  if (state_ == State::kUnconfiguring) {
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }
  if (ep_out_unbound_ || ep_in_unbound_) {
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }

  fidl::Result out_res =
      function_->ConfigureEndpoint({ep_out_addr_, MakeBulkEndpointConfig(kMaxPacketSize)});
  if (out_res.is_error()) {
    fdf::error("ConfigureEndpoint(out) failed: {}", out_res.error_value().FormatDescription());
    completer.Reply(zx::error(FidlStatus(out_res.error_value())));
    return;
  }
  fidl::Result in_res =
      function_->ConfigureEndpoint({ep_in_addr_, MakeBulkEndpointConfig(kMaxPacketSize)});
  if (in_res.is_error()) {
    fdf::error("ConfigureEndpoint(in) failed: {}", in_res.error_value().FormatDescription());
    DisableEndpoint(ep_out_addr_, "configure rollback");
    completer.Reply(zx::error(FidlStatus(in_res.error_value())));
    return;
  }

  state_ = State::kConfigured;
  parked_ = false;
  QueueOutReads();
  completer.Reply(zx::ok());
}

void FakeUsbMidiFunction::SetInterface(SetInterfaceRequest& request,
                                       SetInterfaceCompleter::Sync& completer) {
  if ((request.interface() == ac_iface_ || request.interface() == ms_iface_) &&
      request.alt_setting() == 0) {
    completer.Reply(zx::ok());
    return;
  }
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void FakeUsbMidiFunction::handle_unknown_method(
    fidl::UnknownMethodMetadata<ffunction::UsbFunctionInterface> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  completer.Close(ZX_ERR_NOT_SUPPORTED);
}

void FakeUsbMidiFunction::QueueOutReads() {
  if (state_ != State::kConfigured || parked_ || pending_tx_.size() >= kReqCount) {
    return;
  }
  std::vector<::usb::FidlRequest> batch;
  while (std::optional<::usb::FidlRequest> req = ep_out_.GetRequest()) {
    req->reset_buffers(ep_out_.GetMapped());
    batch.push_back(std::move(*req));
  }
  if (batch.empty()) {
    return;
  }
  if (fidl::OneWayStatus status = ep_out_.QueueRequests(std::move(batch)); !status.ok()) {
    fdf::warn("QueueRequests(out) failed: {}", status.FormatDescription());
  }
}

void FakeUsbMidiFunction::DrainPendingTx() {
  if (state_ != State::kConfigured || parked_ || pending_tx_.empty()) {
    return;
  }
  std::vector<::usb::FidlRequest> batch;
  for (const std::vector<uint8_t>& payload : pending_tx_) {
    std::optional<::usb::FidlRequest> req = ep_in_.GetRequest();
    if (!req.has_value()) {
      break;
    }
    req->clear_buffers();
    zx::result<std::vector<size_t>> copied =
        req->CachedCopyTo(0, payload.data(), payload.size(), ep_in_.GetMapped());
    if (copied.is_error() || copied->size() != 1 || (*copied)[0] != payload.size()) {
      ep_in_.PutRequest(std::move(*req));
      fdf::warn("Failed to copy loopback payload to IN request");
      break;
    }
    batch.push_back(std::move(*req));
  }
  if (batch.empty()) {
    return;
  }
  const size_t queued_count = batch.size();
  if (fidl::OneWayStatus status = ep_in_.QueueRequests(std::move(batch)); !status.ok()) {
    fdf::warn("QueueRequests(in) failed: {}", status.FormatDescription());
    return;
  }
  pending_tx_.erase(pending_tx_.begin(),
                    pending_tx_.begin() + static_cast<std::ptrdiff_t>(queued_count));
}

void FakeUsbMidiFunction::OutComplete(std::vector<fendpoint::Completion> completions) {
  bool should_requeue = false;
  for (auto& completion : completions) {
    if (!completion.request().has_value()) {
      continue;
    }
    ::usb::FidlRequest req(std::move(*completion.request()));
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    const size_t actual = completion.transfer_size().value_or(0);

    if (state_ != State::kConfigured || parked_) {
      ep_out_.PutRequest(std::move(req));
      continue;
    }
    if (IsParkedCompletionStatus(status)) {
      parked_ = true;
      pending_tx_.clear();
      ep_out_.PutRequest(std::move(req));
      continue;
    }
    if (status != ZX_OK) {
      fdf::warn("Unexpected OUT completion status {}, parking", zx_status_get_string(status));
      parked_ = true;
      pending_tx_.clear();
      ep_out_.PutRequest(std::move(req));
      continue;
    }

    if (actual > 0) {
      if (actual > kMaxPacketSize || actual > req.length()) {
        fdf::warn("Unexpected OUT transfer size {} (max {}, req {}), parking", actual,
                  kMaxPacketSize, req.length());
        parked_ = true;
        pending_tx_.clear();
        ep_out_.PutRequest(std::move(req));
        continue;
      }
      std::vector<uint8_t> payload(actual);
      zx::result<std::vector<size_t>> copied =
          req.CachedCopyFrom(0, payload.data(), payload.size(), ep_out_.GetMapped());
      if (copied.is_error() || copied->size() != 1 || (*copied)[0] != actual) {
        fdf::warn("Failed to copy OUT loopback payload (actual={}), parking", actual);
        parked_ = true;
        pending_tx_.clear();
        ep_out_.PutRequest(std::move(req));
        continue;
      }
      pending_tx_.push_back(std::move(payload));
    }
    ep_out_.PutRequest(std::move(req));
    should_requeue = true;
  }

  if (state_ == State::kUnconfiguring) {
    MaybeFinishUnconfigure();
    return;
  }
  if (state_ == State::kConfigured && !parked_) {
    DrainPendingTx();
    if (should_requeue) {
      QueueOutReads();
    }
  }
}

void FakeUsbMidiFunction::InComplete(std::vector<fendpoint::Completion> completions) {
  for (auto& completion : completions) {
    if (!completion.request().has_value()) {
      continue;
    }
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    ep_in_.PutRequest(::usb::FidlRequest(std::move(*completion.request())));
    if (state_ == State::kConfigured && !parked_) {
      if (IsParkedCompletionStatus(status)) {
        parked_ = true;
        pending_tx_.clear();
      } else if (status != ZX_OK) {
        fdf::warn("Unexpected IN completion status {}, parking", zx_status_get_string(status));
        parked_ = true;
        pending_tx_.clear();
      }
    }
  }

  if (state_ == State::kUnconfiguring) {
    MaybeFinishUnconfigure();
    return;
  }
  if (state_ == State::kConfigured && !parked_) {
    DrainPendingTx();
    QueueOutReads();
  }
}

}  // namespace fake_usb_midi

FUCHSIA_DRIVER_EXPORT2(fake_usb_midi::FakeUsbMidiFunction);
