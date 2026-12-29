// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb-function.h"

#include <endian.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <cstdint>
#include <optional>
#include <string>
#include <utility>
#include <vector>

namespace usb_adb_function {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace ffunction = fuchsia_hardware_usb_function;

namespace {

bool IsPeerClosed(const zx::unowned_channel& channel) {
  if (!channel->is_valid()) {
    return true;
  }
  zx_signals_t observed = 0;
  return channel->wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &observed) == ZX_OK &&
         (observed & ZX_CHANNEL_PEER_CLOSED) != 0;
}

bool HasClosedStartAdbPeer(
    const fidl::ServerEnd<fadb::UsbAdbImpl>& interface,
    const fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>& bulk_out,
    const fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>& bulk_in) {
  return IsPeerClosed(interface.channel().borrow()) || IsPeerClosed(bulk_out.channel().borrow()) ||
         IsPeerClosed(bulk_in.channel().borrow());
}

}  // namespace

void UsbAdbDevice::ResetAdbBinding() {
  adb_channel_ = zx::unowned_channel{};
  adb_binding_.reset();
}

bool UsbAdbDevice::RetireIfAdbPeerClosed(const char* context) {
  if (!adb_binding_.has_value() || !IsPeerClosed(adb_channel_->borrow())) {
    return false;
  }
  zxlogf(INFO, "Retiring peer-closed UsbAdbImpl binding (%s)", context);
  RecordEvent("adb_client_disconnected: unbind");
  ResetAdbBinding();
  return true;
}

void UsbAdbDevice::SendAdbStatusChanged(fadb::StatusFlags status, const char* context) {
  if (RetireIfAdbPeerClosed(context) || !adb_binding_.has_value()) {
    return;
  }
  fidl::Status result = fidl::WireSendEvent(*adb_binding_)->OnStatusChanged(status);
  if (!result.ok()) {
    if (result.is_peer_closed()) {
      zxlogf(INFO, "Retiring peer-closed UsbAdbImpl binding on OnStatusChanged (%s): %s", context,
             result.FormatDescription().c_str());
      RecordEvent("adb_client_disconnected: unbind");
      ResetAdbBinding();
    } else {
      zxlogf(ERROR, "Could not call UsbAdbImpl.OnStatusChanged (%s): %s", context,
             result.FormatDescription().c_str());
    }
  }
}

void UsbAdbDevice::SetEndpointConnected(bool& field, inspect::BoolProperty& prop,
                                        std::string_view ep_name, bool connected) {
  if (field == connected) {
    return;
  }
  field = connected;
  if (component_inspector_.has_value()) {
    prop.Set(connected);
    RecordEvent(std::string("endpoint_connection_changed: ") + std::string(ep_name) + "=" +
                (connected ? "connected" : "disconnected"));
  }
}

zx::result<> UsbAdbDevice::DisconnectEndpointSync(uint8_t ep_addr, const char* context) {
  fidl::WireResult res = function_.wire_sync()->DisconnectEndpoint(ep_addr);
  if (!res.ok()) {
    zxlogf(WARNING, "Failed to disconnect endpoint 0x%x (%s): %s", ep_addr, context,
           res.FormatDescription().c_str());
    return zx::error(res.status());
  }
  if (res->is_error()) {
    zxlogf(WARNING, "Failed to disconnect endpoint 0x%x (%s): %s", ep_addr, context,
           zx_status_get_string(res->error_value()));
    return zx::error(res->error_value());
  }
  return zx::ok();
}

void UsbAdbDevice::DisconnectEndpoints() {
  if (bulk_out_connected_ && DisconnectEndpointSync(bulk_out_addr(), "teardown").is_ok()) {
    SetEndpointConnected(bulk_out_connected_, bulk_out_connected_prop_, "bulk_out", false);
  }
  if (bulk_in_connected_ && DisconnectEndpointSync(bulk_in_addr(), "teardown").is_ok()) {
    SetEndpointConnected(bulk_in_connected_, bulk_in_connected_prop_, "bulk_in", false);
  }
}

zx::result<> UsbAdbDevice::ConnectEndpoints(
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out,
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in) {
  auto prepare_endpoint = [this](uint8_t ep_addr, bool& connected, inspect::BoolProperty& prop,
                                 std::string_view ep_name) -> zx::result<> {
    if (!connected) {
      return zx::ok();
    }
    zx::result<> res = DisconnectEndpointSync(ep_addr, "stale endpoint");
    if (res.is_error()) {
      return res;
    }
    SetEndpointConnected(connected, prop, ep_name, false);
    return zx::ok();
  };

  if (zx::result<> res = prepare_endpoint(bulk_out_addr(), bulk_out_connected_,
                                          bulk_out_connected_prop_, "bulk_out");
      res.is_error()) {
    return res;
  }
  if (zx::result<> res =
          prepare_endpoint(bulk_in_addr(), bulk_in_connected_, bulk_in_connected_prop_, "bulk_in");
      res.is_error()) {
    return res;
  }

  auto connect_endpoint = [this](uint8_t ep_addr,
                                 fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> ep,
                                 const char* ep_name) -> zx::result<> {
    fidl::WireResult res = function_.wire_sync()->ConnectToEndpoint(ep_addr, std::move(ep));
    if (!res.ok() || res->is_error()) {
      zx_status_t status = res.ok() ? res->error_value() : res.status();
      zxlogf(WARNING, "ConnectToEndpoint %s failed: %s", ep_name, zx_status_get_string(status));
      return zx::error(status);
    }
    return zx::ok();
  };

  if (zx::result<> res = connect_endpoint(bulk_out_addr(), std::move(bulk_out), "bulk_out");
      res.is_error()) {
    return res;
  }
  SetEndpointConnected(bulk_out_connected_, bulk_out_connected_prop_, "bulk_out", true);

  if (zx::result<> res = connect_endpoint(bulk_in_addr(), std::move(bulk_in), "bulk_in");
      res.is_error()) {
    if (DisconnectEndpointSync(bulk_out_addr(), "connect rollback").is_ok()) {
      SetEndpointConnected(bulk_out_connected_, bulk_out_connected_prop_, "bulk_out", false);
    }
    return res;
  }
  SetEndpointConnected(bulk_in_connected_, bulk_in_connected_prop_, "bulk_in", true);
  return zx::ok();
}

void UsbAdbDevice::ResetUsbAndStop() {
  if (state_ == State::kOnline || post_stop_action_ == PostStopAction::kReconfigure) {
    post_stop_action_ = PostStopAction::kResetUsb;
    RecordEvent("reset_usb_on_stop");
  }
  ResetOrStopUsb(State::kStoppingForReconnect);
}

void UsbAdbDevice::OnAdbClientUnbound() {
  ResetAdbBinding();
  if (state_ == State::kAwaitingUsbConnection) {
    DisconnectEndpoints();
    return;
  }
  ResetUsbAndStop();
}

void UsbAdbDevice::StartAdb(StartAdbRequestView request, StartAdbCompleter::Sync& completer) {
  if (!request->interface.is_valid() || !request->bulk_out.is_valid() ||
      !request->bulk_in.is_valid()) {
    zxlogf(WARNING, "Invalid handle in StartAdb");
    completer.ReplyError(ZX_ERR_INVALID_ARGS);
    return;
  }

  if (state_ == State::kStoppingForUnbind) {
    zxlogf(WARNING, "ADB connected while stopping for unbind");
    completer.ReplyError(ZX_ERR_BAD_STATE);
    return;
  }

  if (adb_binding_.has_value()) {
    if (IsPeerClosed(adb_channel_->borrow())) {
      zxlogf(INFO, "Retiring peer-closed UsbAdbImpl binding on StartAdb");
      RecordEvent("adb_client_disconnected: unbind");
      OnAdbClientUnbound();
    } else {
      zxlogf(WARNING, "ADB already connected");
      completer.ReplyError(ZX_ERR_ALREADY_BOUND);
      return;
    }
  }

  if (pending_start_adb_.has_value()) {
    if (HasClosedStartAdbPeer(pending_start_adb_->interface, pending_start_adb_->bulk_out,
                              pending_start_adb_->bulk_in)) {
      pending_start_adb_->completer.ReplyError(ZX_ERR_CANCELED);
      pending_start_adb_.reset();
    } else {
      zxlogf(WARNING, "ADB start already pending during stop");
      completer.ReplyError(ZX_ERR_ALREADY_BOUND);
      return;
    }
  }

  PendingStartAdb pending{
      .interface = std::move(request->interface),
      .bulk_out = std::move(request->bulk_out),
      .bulk_in = std::move(request->bulk_in),
      .completer = completer.ToAsync(),
  };
  if (state_ == State::kStoppingForReconnect) {
    RecordEvent("adb_client_connected_during_stop");
    pending_start_adb_.emplace(std::move(pending));
    return;
  }

  CompleteStartAdb(std::move(pending));
}

void UsbAdbDevice::CompleteStartAdb(PendingStartAdb pending) {
  if (HasClosedStartAdbPeer(pending.interface, pending.bulk_out, pending.bulk_in)) {
    pending.completer.ReplyError(ZX_ERR_CANCELED);
    return;
  }
  if (zx::result<> res = ConnectEndpoints(std::move(pending.bulk_out), std::move(pending.bulk_in));
      res.is_error()) {
    pending.completer.ReplyError(res.error_value());
    return;
  }

  if (state_ == State::kOnline) {
    // We're already online, so send the status change immediately.
    if (fidl::Status result =
            fidl::WireSendEvent(pending.interface)->OnStatusChanged(fadb::StatusFlags::kOnline);
        !result.ok()) {
      if (result.is_peer_closed()) {
        zxlogf(INFO, "UsbAdbImpl peer closed before initial OnStatusChanged(ONLINE): %s",
               result.FormatDescription().c_str());
        DisconnectEndpoints();
        pending.completer.ReplyError(ZX_ERR_CANCELED);
        return;
      }
      zxlogf(ERROR, "Could not call UsbAdbImpl.OnStatusChanged (CompleteStartAdb): %s",
             result.FormatDescription().c_str());
    }
  }
  zxlogf(INFO, "ADB client connected");
  RecordEvent("adb_client_connected");

  // Note: adb_binding_ is a fidl::ServerBinding (owning handle). Destroying or replacing
  // adb_binding_ synchronously cancels any pending unbind tasks in the FIDL runtime, so connection
  // ID tracking is not required here.
  adb_channel_ = pending.interface.channel().borrow();
  adb_binding_.emplace(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                       std::move(pending.interface), this, [this](fidl::UnbindInfo info) {
                         zxlogf(INFO, "Device closed with reason '%s'",
                                info.FormatDescription().c_str());
                         RecordEvent("adb_client_disconnected: unbind");
                         OnAdbClientUnbound();
                       });
  pending.completer.ReplySuccess();
}

void UsbAdbDevice::StopAdb(StopAdbCompleter::Sync& completer) {
  zxlogf(INFO, "ADB client requested disconnect.");
  RecordEvent("adb_client_disconnected: StopAdb");
  if (pending_start_adb_.has_value()) {
    pending_start_adb_->completer.ReplyError(ZX_ERR_CANCELED);
    pending_start_adb_.reset();
  }
  if (adb_binding_.has_value()) {
    if (state_ == State::kOnline) {
      SendAdbStatusChanged(fadb::StatusFlags(0), "StopAdb");
    }
    ResetAdbBinding();
  }

  if (state_ == State::kAwaitingUsbConnection) {
    DisconnectEndpoints();
    completer.ReplySuccess();
    return;
  }

  stop_completers_.push_back(completer.ToAsync());
  ResetUsbAndStop();
}

void UsbAdbDevice::SetState(State new_state) {
  zxlogf(INFO, "state_ = State::%s", StateToString(new_state).c_str());
  state_ = new_state;
  if (component_inspector_.has_value()) {
    function_inspect_.SetState(StateToString(state_));
    function_inspect_.SetOnline(state_ == State::kOnline);
    RecordEvent(std::string("state_changed: ") + StateToString(state_));
  }
}

void UsbAdbDevice::ResetOrStopUsb(State stop_state) {
  switch (state_) {
    case State::kStoppingForUnbind:
      zxlogf(INFO, "Stop requested, but already stopping for unbind");
      return;
    case State::kStoppingForReconnect:
      if (stop_state == State::kStoppingForUnbind) {
        zxlogf(INFO, "Stop for unbind requested while already stopping for reconnect");
        // Update state to kStoppingForUnbind so CheckUsbStopComplete will perform unbind
        // teardown once in-flight endpoint disable calls complete, then return immediately to
        // avoid re-issuing duplicate DisableEndpoint or Deconfigure FIDL calls.
        SetState(stop_state);
        CheckUsbStopComplete();
        return;
      }
      zxlogf(INFO, "Stop requested, but already stopping for reconnect");
      CheckUsbStopComplete();
      return;
    case State::kOnline:
      zxlogf(INFO, "Stopping USB");
      break;
    case State::kAwaitingUsbConnection:
      zxlogf(INFO, "Stop requested during USB startup");
      break;
  }

  const bool was_online = (state_ == State::kOnline);
  SetState(stop_state);

  if (was_online && adb_binding_.has_value()) {
    SendAdbStatusChanged(fadb::StatusFlags(0), "ResetOrStopUsb");
  }

  // Disconnect USB by disabling endpoints if previously online or if a prior disable failed.
  // TODO(b/417808660): Replace logs with Inspect once the bug is fixed.
  disable_endpoints_status_ = ZX_OK;
  if (was_online || pending_endpoint_disable_) {
    zxlogf(INFO, "Disconnecting from USB by disabling endpoints");
    pending_disable_endpoints_ += 2;
    for (const uint8_t ep_addr : {bulk_out_addr(), bulk_in_addr()}) {
      function_->DisableEndpoint({ep_addr}).Then(
          [this, ep_addr](fidl::Result<ffunction::UsbFunction::DisableEndpoint>& result) {
            if (result.is_error()) {
              const zx_status_t error = result.error_value().is_framework_error()
                                            ? result.error_value().framework_error().status()
                                            : result.error_value().domain_error();
              if (error == ZX_ERR_PEER_CLOSED || error == ZX_ERR_CANCELED ||
                  error == ZX_ERR_IO_NOT_PRESENT) {
                zxlogf(INFO,
                       "DisableEndpoint on 0x%x: hardware endpoint is inactive during teardown",
                       ep_addr);
              } else {
                zxlogf(WARNING, "Failed to disable endpoint 0x%x: %s", ep_addr,
                       result.error_value().FormatDescription().c_str());
                if (disable_endpoints_status_ == ZX_OK) {
                  disable_endpoints_status_ = error;
                }
              }
            }
            ZX_ASSERT(pending_disable_endpoints_ > 0);
            if (--pending_disable_endpoints_ == 0) {
              RecordEvent("DisableEndpoints complete");
              CheckUsbStopComplete();
            }
          });
    }
    return;
  }

  CheckUsbStopComplete();
}

void UsbAdbDevice::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

zx::result<> UsbAdbDevice::EnableEndpoints() {
  switch (state_) {
    case State::kOnline:
      zxlogf(INFO, "USB endpoints already enabled");
      function_inspect_.OnConfigured();
      return zx::ok();
    case State::kStoppingForUnbind:
      zxlogf(WARNING, "Received request to enable endpoints while unbinding driver");
      return zx::error(ZX_ERR_BAD_STATE);
    case State::kStoppingForReconnect:
      if (post_stop_action_ != PostStopAction::kResetUsb) {
        zxlogf(
            INFO,
            "Enabling endpoints requested while stopping for reconnect; queuing reconfiguration");
        post_stop_action_ = PostStopAction::kReconfigure;
      }
      return zx::ok();
    case State::kAwaitingUsbConnection:
      zxlogf(INFO, "Enabling USB endpoints");
      break;
  }

  if (pending_endpoint_disable_) {
    zx_status_t disable_error = ZX_OK;
    for (const uint8_t ep_addr : {bulk_out_addr(), bulk_in_addr()}) {
      fidl::WireResult result = function_.wire_sync()->DisableEndpoint(ep_addr);
      if (!result.ok() || result->is_error()) {
        const zx_status_t error = result.ok() ? result->error_value() : result.status();
        if (error != ZX_ERR_PEER_CLOSED && error != ZX_ERR_CANCELED &&
            error != ZX_ERR_IO_NOT_PRESENT) {
          zxlogf(WARNING, "Failed to retry DisableEndpoint on 0x%x: %s", ep_addr,
                 zx_status_get_string(error));
          if (disable_error == ZX_OK) {
            disable_error = error;
          }
        }
      }
    }
    if (disable_error != ZX_OK) {
      return zx::error(disable_error);
    }
    pending_endpoint_disable_ = false;
  }

  fidl::Arena arena;
  auto configure_ep = [&](const usb_endpoint_info_descriptor_t& ep,
                          const char* name) -> zx::result<> {
    auto ep_config = ffunction::wire::EndpointConfiguration::Builder(arena)
                         .descriptor(ffunction::wire::EndpointDescriptor{
                             .bm_attributes = ep.bm_attributes,
                             .w_max_packet_size = le16toh(ep.w_max_packet_size),
                             .b_interval = ep.b_interval,
                         })
                         .Build();
    fidl::WireResult result =
        function_.wire_sync()->ConfigureEndpoint(ep.b_endpoint_address, ep_config);
    if (!result.ok() || result->is_error()) {
      zx_status_t status = result.ok() ? result->error_value() : result.status();
      zxlogf(WARNING, "Failed to Config %s ep: %s", name, zx_status_get_string(status));
      return zx::error(status);
    }
    return zx::ok();
  };
  if (zx::result<> result = configure_ep(descriptors_.bulk_out_ep, "BULK OUT"); result.is_error()) {
    return result;
  }
  if (zx::result<> result = configure_ep(descriptors_.bulk_in_ep, "BULK IN"); result.is_error()) {
    fidl::WireResult disable_res =
        function_.wire_sync()->DisableEndpoint(descriptors_.bulk_out_ep.b_endpoint_address);
    if (!disable_res.ok() || disable_res->is_error()) {
      const zx_status_t err = disable_res.ok() ? disable_res->error_value() : disable_res.status();
      if (err != ZX_ERR_PEER_CLOSED && err != ZX_ERR_CANCELED && err != ZX_ERR_IO_NOT_PRESENT) {
        pending_endpoint_disable_ = true;
      }
    }
    return result;
  }

  function_inspect_.OnConfigured();

  if (adb_binding_.has_value()) {
    SendAdbStatusChanged(fadb::StatusFlags::kOnline, "EnableEndpoints");
    if (!adb_binding_.has_value()) {
      DisconnectEndpoints();
    }
  }

  SetState(State::kOnline);
  return zx::ok();
}

void UsbAdbDevice::SetConfigured(SetConfiguredRequest& request,
                                 SetConfiguredCompleter::Sync& completer) {
  zxlogf(INFO, "configured? - %d", request.configured());
  if (request.configured()) {
    if (zx::result<> result = EnableEndpoints(); result.is_error()) {
      completer.Reply(result.take_error());
      return;
    }
    completer.Reply(zx::ok());
    return;
  }

  post_stop_action_ = PostStopAction::kNone;
  switch (state_) {
    case State::kAwaitingUsbConnection:
      if (pending_endpoint_disable_) {
        set_configured_completers_.push_back(completer.ToAsync());
        ResetOrStopUsb(State::kStoppingForReconnect);
        return;
      }
      // It's normal to receive SetConfigured(false) while the connection is
      // starting up - reply immediately.
      completer.Reply(zx::ok());
      return;
    case State::kOnline:
      RecordEvent("usb_bus_disconnected: SetConfigured(false)");
      function_inspect_.OnUnconfigureStart();
      set_configured_completers_.push_back(completer.ToAsync());
      ResetOrStopUsb(State::kStoppingForReconnect);
      return;
    case State::kStoppingForUnbind:
    case State::kStoppingForReconnect:
      zxlogf(INFO, "Received SetConfigured(false) while already stopping; coalescing completer.");
      set_configured_completers_.push_back(completer.ToAsync());
      CheckUsbStopComplete();
      return;
  }
}

void UsbAdbDevice::SetInterface(SetInterfaceRequest& request,
                                SetInterfaceCompleter::Sync& completer) {
  zxlogf(INFO, "SetInterface called");
  uint8_t interface = request.interface();
  uint8_t alt_setting = request.alt_setting();

  if (interface != descriptors_.adb_intf.b_interface_number || alt_setting != 0) {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }
  completer.Reply(zx::ok());
}

void UsbAdbDevice::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_usb_function::UsbFunctionInterface> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  zxlogf(WARNING, "Unknown method %ld", metadata.method_ordinal);
}

void UsbAdbDevice::CheckUsbStopComplete() {
  if (state_ != State::kStoppingForUnbind && state_ != State::kStoppingForReconnect) {
    return;
  }

  // Teardown barrier: do not reply to held `SetConfigured(false)` / `StopAdb()` completers or tear
  // down `usb_function_binding_` until both endpoints have completed `DisableEndpoint()`.
  if (!DisableEndpointsCompleted()) {
    // TODO(b/417808660): Replace logs with Inspect once the bug is fixed.
    zxlogf(INFO, "Waiting for DisableEndpoint calls to complete (pending: %u)",
           pending_disable_endpoints_);
    return;
  }

  zxlogf(INFO, "Completing USB stop.");
  if (function_inspect_.is_unconfiguring()) {
    function_inspect_.OnUnconfigureComplete();
  } else {
    function_inspect_.SetConfigured(false);
  }
  // Passive host bus resets and cable disconnects keep `usb_function_binding_` intact in
  // `usb-peripheral` (`should_deconfigure_usb == false`), avoiding controller bounce loops while
  // unplugging. `Deconfigure()` is strictly reserved for explicit daemon stops
  // (`PostStopAction::kResetUsb`) and driver unbind (`kStoppingForUnbind`).
  const PostStopAction post_stop_action = std::exchange(post_stop_action_, PostStopAction::kNone);
  const bool should_deconfigure_usb =
      (state_ == State::kStoppingForUnbind) || (post_stop_action == PostStopAction::kResetUsb);

  RetireIfAdbPeerClosed("CheckUsbStopComplete");
  if (should_deconfigure_usb && adb_binding_.has_value()) {
    ResetAdbBinding();
  }

  // Disconnect caller-owned endpoints before replying to held `SetConfigured(false)` completers
  // so `usb-peripheral` sees `DisconnectEndpoint` before tearing down endpoint allocations.
  if (!adb_binding_.has_value()) {
    DisconnectEndpoints();
  }

  // Reply to held `SetConfigured(false)` completers BEFORE calling `Deconfigure()` and closing
  // `usb_function_binding_` so `usb-peripheral` observes `ZX_OK` even during driver unbind.
  // TODO(b/417808660): Replace logs with Inspect once the bug is fixed.
  zxlogf(INFO, "Calling set_configured_completers_");
  const zx_status_t set_configured_status = disable_endpoints_status_;
  disable_endpoints_status_ = ZX_OK;
  pending_endpoint_disable_ = (set_configured_status != ZX_OK);
  while (!set_configured_completers_.empty()) {
    set_configured_completers_.back().Reply(zx::make_result(set_configured_status));
    set_configured_completers_.pop_back();
  }

  if (should_deconfigure_usb && usb_function_binding_.has_value()) {
    fidl::WireResult deconfigure = function_.wire_sync()->Deconfigure();
    if (!deconfigure.ok()) {
      zxlogf(WARNING, "Failed to deconfigure: %s", deconfigure.FormatDescription().c_str());
    } else if (deconfigure->is_error()) {
      zxlogf(ERROR, "Failed to deconfigure: %s", zx_status_get_string(deconfigure->error_value()));
    } else {
      pending_endpoint_disable_ = false;
    }
    usb_function_binding_.reset();
  }

  // Is this a proper shutdown, an ADB-requested USB reset, or a host/bus unconfigure?
  if (state_ == State::kStoppingForUnbind) {
    while (!stop_completers_.empty()) {
      stop_completers_.back().Reply(zx::ok());
      stop_completers_.pop_back();
    }
    if (pending_start_adb_.has_value()) {
      pending_start_adb_->completer.ReplyError(ZX_ERR_BAD_STATE);
      pending_start_adb_.reset();
    }
    zxlogf(INFO, "Shutting down driver.");
    if (shutdown_callback_.has_value()) {
      shutdown_callback_.value()(zx::ok());
      shutdown_callback_.reset();
    }
    return;
  }

  zx::result<> start_usb_result = zx::ok();
  if (should_deconfigure_usb) {
    zxlogf(INFO, "Restarting USB connection.");
    start_usb_result = StartUsb();
    if (start_usb_result.is_error()) {
      zxlogf(WARNING, "Restarting USB connection failed: %s", start_usb_result.status_string());
      RecordEvent("restarting_usb_connection_failed");
      SetState(State::kAwaitingUsbConnection);
    }
  } else {
    SetState(State::kAwaitingUsbConnection);
  }

  // Reply to `StopAdb()` and complete any queued `StartAdb()` before applying a pending
  // reconfiguration so caller-owned endpoints are connected prior to `EnableEndpoints()` and the
  // next session never connects while USB is resetting.
  while (!stop_completers_.empty()) {
    stop_completers_.back().Reply(zx::ok());
    stop_completers_.pop_back();
  }
  if (pending_start_adb_.has_value()) {
    PendingStartAdb pending = std::move(*pending_start_adb_);
    pending_start_adb_.reset();
    if (start_usb_result.is_error()) {
      pending.completer.ReplyError(start_usb_result.error_value());
    } else {
      CompleteStartAdb(std::move(pending));
    }
  }

  if (!should_deconfigure_usb && post_stop_action == PostStopAction::kReconfigure) {
    zxlogf(INFO, "Applying pending reconfiguration after stop complete");
    if (zx::result<> result = EnableEndpoints(); result.is_error()) {
      zxlogf(ERROR, "Failed to apply pending reconfiguration: %s", result.status_string());
    }
  }
}

void UsbAdbDevice::Stop(fdf::StopCompleter completer) {
  RecordEvent("driver_stopped");
  shutdown_callback_.emplace(std::move(completer));
  ResetOrStopUsb(State::kStoppingForUnbind);
}

zx::result<> UsbAdbDevice::Start(fdf::DriverContext context) {
  auto client =
      context.incoming().Connect<fuchsia_hardware_usb_function::UsbFunctionService::Device>();

  if (client.is_error()) {
    zxlogf(ERROR, "Failed to connect fidl protocol");
    return client.take_error();
  }

  std::vector<ffunction::EndpointResource> resources;
  resources.push_back(ffunction::EndpointResource(
      fdescriptor::EndpointDirection::kOut,
      fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>{},
      fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk({}), kBulkMaxPacket));
  resources.push_back(ffunction::EndpointResource(
      fdescriptor::EndpointDirection::kIn,
      fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>{},
      fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk({}), kBulkMaxPacket));

  fidl::Request<ffunction::UsbFunction::AllocResources> alloc_req;
  alloc_req.interface_count(1);
  alloc_req.endpoints(std::move(resources));

  fidl::Result alloc_result = fidl::Call(*client)->AllocResources(std::move(alloc_req));
  if (alloc_result.is_error()) {
    zxlogf(WARNING, "AllocResources failed: %s",
           alloc_result.error_value().FormatDescription().c_str());
    return zx::error(alloc_result.error_value().is_framework_error()
                         ? alloc_result.error_value().framework_error().status()
                         : alloc_result.error_value().domain_error());
  }
  function_.Bind(std::move(*client), dispatcher());

  auto& response = alloc_result.value();
  if (response.interface_nums().empty() || response.endpoint_addrs().size() < 2) {
    zxlogf(WARNING,
           "AllocResources returned insufficient resources (interfaces: %zu, endpoints: %zu)",
           response.interface_nums().size(), response.endpoint_addrs().size());
    return zx::error(ZX_ERR_INTERNAL);
  }
  descriptors_.adb_intf.b_interface_number = response.interface_nums()[0];
  descriptors_.bulk_out_ep.b_endpoint_address = response.endpoint_addrs()[0];
  descriptors_.bulk_in_ep.b_endpoint_address = response.endpoint_addrs()[1];

  auto serve_result = outgoing()->AddService<fadb::Service>(fadb::Service::InstanceHandler({
      .adb = device_bindings_.CreateHandler(this, fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            fidl::kIgnoreBindingClosure),
  }));
  if (serve_result.is_error()) {
    zxlogf(ERROR, "Failed to add Device service %s", serve_result.status_string());
    return serve_result.take_error();
  }

  component_inspector_ = context.CreateInspector(this);
  if (component_inspector_.has_value()) {
    inspect_node_ = component_inspector_->root().CreateChild("usb-adb-function");
    constexpr size_t kEventCapacity = 64;
    function_inspect_.Init(inspect_node_, StateToString(state_), kEventCapacity);
    bulk_out_connected_prop_ = inspect_node_.CreateBool("bulk_out_connected", bulk_out_connected_);
    bulk_in_connected_prop_ = inspect_node_.CreateBool("bulk_in_connected", bulk_in_connected_);
    RecordEvent("driver_started");
  } else {
    zxlogf(WARNING, "Failed to initialize inspector");
  }

  zx::result<> start_usb_result = StartUsb();
  if (start_usb_result.is_error()) {
    return start_usb_result.take_error();
  }
  return zx::ok();
}

zx::result<> UsbAdbDevice::StartUsb() {
  zx::result iface_endpoints =
      fidl::CreateEndpoints<fuchsia_hardware_usb_function::UsbFunctionInterface>();
  if (iface_endpoints.is_error()) {
    zxlogf(ERROR, "CreateEndpoints failed %s", iface_endpoints.status_string());
    return iface_endpoints.take_error();
  }
  usb_function_binding_.emplace(
      dispatcher(), std::move(iface_endpoints->server), this, [this](fidl::UnbindInfo info) {
        zxlogf(INFO, "usb_function_binding_ successfully and fully unbound: %s",
               info.FormatDescription().c_str());
        RecordEvent("usb_function_disconnected: unbind");
      });

  fidl::WireResult config_res = function_.wire_sync()->Configure(
      fidl::VectorView<uint8_t>::FromExternal(reinterpret_cast<uint8_t*>(&descriptors_),
                                              sizeof(descriptors_)),
      std::move(iface_endpoints->client));
  if (!config_res.ok() || config_res->is_error()) {
    zx_status_t status = config_res.ok() ? config_res->error_value() : config_res.status();
    zxlogf(WARNING, "Configure failed: %s", zx_status_get_string(status));
    usb_function_binding_.reset();
    return zx::error(status);
  }

  SetState(State::kAwaitingUsbConnection);
  return zx::ok();
}

}  // namespace usb_adb_function

FUCHSIA_DRIVER_EXPORT2(usb_adb_function::UsbAdbDevice);
