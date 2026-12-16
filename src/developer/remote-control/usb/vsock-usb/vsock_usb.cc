// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "vsock_usb.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/driver/compat/cpp/compat.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <algorithm>
#include <cstdint>
#include <iterator>
#include <optional>
#include <type_traits>
#include <variant>

#include <fbl/auto_lock.h>
#include <usb/descriptors.h>

#include "fidl/fuchsia.hardware.vsockbridge/cpp/wire_types.h"
#include "lib/async/cpp/wait.h"
#include "lib/fidl/cpp/wire/channel.h"
#include "lib/fidl/cpp/wire/internal/transport.h"

namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace ffunction = fuchsia_hardware_usb_function;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace {

template <typename ErrorType>
bool IsExpectedFidlDisconnect(const ErrorType& error) {
  constexpr auto is_disconnect_status = [](zx_status_t status) {
    return status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_CANCELED ||
           status == ZX_ERR_IO_NOT_PRESENT;
  };

  if constexpr (requires {
                  error.is_framework_error();
                  error.framework_error().status();
                  error.is_domain_error();
                  error.domain_error();
                }) {
    if (error.is_framework_error()) {
      return is_disconnect_status(error.framework_error().status());
    }
    if (error.is_domain_error()) {
      return is_disconnect_status(error.domain_error());
    }
    return false;
  } else if constexpr (requires {
                         error.is_framework_error();
                         error.framework_error().status();
                       }) {
    if (error.is_framework_error()) {
      return is_disconnect_status(error.framework_error().status());
    }
    return false;
  } else if constexpr (requires {
                         error.is_domain_error();
                         error.domain_error();
                       }) {
    if (error.is_domain_error()) {
      return is_disconnect_status(error.domain_error());
    }
    return false;
  } else if constexpr (requires { error.status(); }) {
    return is_disconnect_status(error.status());
  } else if constexpr (std::is_integral_v<ErrorType>) {
    return is_disconnect_status(error);
  } else {
    return false;
  }
}

}  // namespace

zx::result<> VsockUsb::Start(fdf::DriverContext context) {
  inspector_ = context.CreateInspector(this);
  auto client = context.incoming().Connect<ffunction::UsbFunctionService::Device>();
  if (client.is_error()) {
    FDF_SLOG(ERROR, "Failed to connect fidl protocol",
             KV("status", zx_status_get_string(client.error_value())));
    return zx::error(client.error_value());
  }
  function_.Bind(std::move(*client));

  zx::result bulk_out_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  if (bulk_out_endpoints.is_error()) {
    return bulk_out_endpoints.take_error();
  }
  zx::result bulk_in_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  if (bulk_in_endpoints.is_error()) {
    return bulk_in_endpoints.take_error();
  }

  std::vector<ffunction::EndpointResource> resources;
  resources.push_back(ffunction::EndpointResource(
      fdescriptor::EndpointDirection::kOut, std::move(bulk_out_endpoints->server),
      fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk({}), kMaxPacketSize));

  resources.push_back(ffunction::EndpointResource(
      fdescriptor::EndpointDirection::kIn, std::move(bulk_in_endpoints->server),
      fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk({}), kMaxPacketSize));

  fidl::Request<ffunction::UsbFunction::AllocResources> alloc_req;
  alloc_req.interface_count(1);
  alloc_req.endpoints(std::move(resources));
  alloc_req.strings({{"Vsock USB interface"}});

  fidl::Result alloc_result = function_->AllocResources(std::move(alloc_req));
  if (alloc_result.is_error()) {
    FDF_SLOG(ERROR, "Failed to allocate resources",
             KV("status", alloc_result.error_value().FormatDescription()));
    return zx::error(alloc_result.error_value().is_framework_error()
                         ? alloc_result.error_value().framework_error().status()
                         : alloc_result.error_value().domain_error());
  }

  auto& response = alloc_result.value();
  descriptors_.data_interface.b_interface_number = response.interface_nums()[0];
  descriptors_.out_ep.b_endpoint_address = response.endpoint_addrs()[0];
  descriptors_.in_ep.b_endpoint_address = response.endpoint_addrs()[1];
  descriptors_.data_interface.i_interface = response.string_indices()[0];
  FDF_LOG(DEBUG, "Out endpoint address %d", descriptors_.out_ep.b_endpoint_address);
  FDF_LOG(DEBUG, "In endpoint address %d", descriptors_.in_ep.b_endpoint_address);

  zx_status_t status = bulk_out_ep_.Init(std::move(bulk_out_endpoints->client), dispatcher());
  if (status != ZX_OK) {
    FDF_SLOG(ERROR, "Failed to init UsbEndpoint", KV("endpoint", "out"),
             KV("status", zx_status_get_string(status)));
    return zx::error(status);
  }
  bulk_out_ep_.SetOnUnbind([this] {
    bulk_out_endpoint_dead_ = true;
    bulk_out_cancelled_ = true;
    CheckUnconfigureComplete();
    if (std::holds_alternative<ShuttingDown>(state_) && !HasPendingRequests()) {
      ShutdownComplete();
    }
  });

  status = bulk_in_ep_.Init(std::move(bulk_in_endpoints->client), dispatcher());
  if (status != ZX_OK) {
    FDF_SLOG(ERROR, "Failed to init UsbEndpoint", KV("endpoint", "in"),
             KV("status", zx_status_get_string(status)));
    return zx::error(status);
  }
  bulk_in_ep_.SetOnUnbind([this] {
    bulk_in_endpoint_dead_ = true;
    bulk_in_cancelled_ = true;
    CheckUnconfigureComplete();
    if (std::holds_alternative<ShuttingDown>(state_) && !HasPendingRequests()) {
      ShutdownComplete();
    }
  });

  zx::result iface_endpoints =
      fidl::CreateEndpoints<fuchsia_hardware_usb_function::UsbFunctionInterface>();
  if (iface_endpoints.is_error()) {
    return iface_endpoints.take_error();
  }

  const uint8_t* desc_ptr = reinterpret_cast<const uint8_t*>(&descriptors_);
  std::vector<uint8_t> desc_vec(desc_ptr, desc_ptr + sizeof(descriptors_));

  auto config_result =
      function_->Configure({std::move(desc_vec), std::move(iface_endpoints->client)});
  if (config_result.is_error()) {
    FDF_SLOG(ERROR, "Failed to configure",
             KV("status", config_result.error_value().FormatDescription()));
    return zx::error(ZX_ERR_INTERNAL);
  }

  fidl::BindServer(dispatcher(), std::move(iface_endpoints->server), this);

  fuchsia_hardware_vsockbridge::UsbService::InstanceHandler handler({
      .device = fit::bind_member<&VsockUsb::FidlConnect>(this),
  });

  auto service_result =
      outgoing()->AddService<fuchsia_hardware_vsockbridge::UsbService>(std::move(handler));
  if (service_result.is_error()) {
    FDF_LOG(ERROR, "Failed to add service: %s", service_result.status_string());
    return service_result.take_error();
  }

  inspect_node_ = inspector().root().CreateChild("vsock-usb");
  function_inspect_.Init(inspect_node_, "Unconfigured");
  bulk_in_inspect_.Init(inspect_node_, "bulk_in");
  bulk_in_inspect_.SetPoolCountsCallback([this]() { return bulk_in_ep_.GetPoolCounts(); });
  bulk_out_inspect_.Init(inspect_node_, "bulk_out");
  bulk_out_inspect_.SetPoolCountsCallback([this]() { return bulk_out_ep_.GetPoolCounts(); });
  throughput_tracker_.emplace(dispatcher(), [this](zx::duration delta) {
    bulk_in_inspect_.MeasureThroughput(delta);
    bulk_in_inspect_.UpdateTxQueue(bulk_in_ep_.GetInFlightCount());
    bulk_out_inspect_.MeasureThroughput(delta);
    bulk_out_inspect_.UpdateRxQueue(bulk_out_ep_.GetInFlightCount());
  });
  throughput_tracker_->Start();

  std::vector<fuchsia_driver_framework::NodeProperty2> properties = {};
  zx::result child_result =
      AddChild("vsock-usb", properties,
               std::array{fdf::MakeOffer2<fuchsia_hardware_vsockbridge::UsbService>()});
  if (child_result.is_error()) {
    FDF_SLOG(ERROR, "Could not add child node");
    return child_result.take_error();
  }
  node_controller_.Bind(std::move(child_result.value()));

  return zx::ok();
}

void VsockUsb::FidlConnect(fidl::ServerEnd<fuchsia_hardware_vsockbridge::Usb> request) {
  device_binding_group_.AddBinding(dispatcher_, std::move(request), this,
                                   fidl::kIgnoreBindingClosure);
}

void VsockUsb::Stop(fdf::StopCompleter completer) {
  Shutdown([completer = std::move(completer)]() mutable { completer(zx::ok()); });
}

void VsockUsb::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  auto setup = request.setup();
  uint16_t w_value = setup.w_value();
  uint16_t w_index = setup.w_index();
  uint16_t w_length = setup.w_length();

  FDF_LOG(
      DEBUG,
      "Control: bmRequestType=%02x bRequest=%02x wValue=%04x (%d) wIndex=%04x (%d) wLength=%04x (%d)",
      setup.bm_request_type(), setup.b_request(), w_value, w_value, w_index, w_index, w_length,
      w_length);

  if (setup.bm_request_type() == kStandardEndpointOut &&
      setup.b_request() == fdescriptor::StandardRequest::kClearFeature &&
      setup.w_value() == fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt) &&
      w_length == 0 && request.write().empty() &&
      (w_index == 0 || w_index == 0x80 ||
       (endpoints_configured_ && (w_index == BulkInAddress() || w_index == BulkOutAddress())))) {
    FDF_LOG(INFO, "clearing endpoint-halt");
    completer.Reply(zx::ok(std::vector<uint8_t>{}));
    return;
  }

  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

zx_status_t VsockUsb::ConfigureEndpoints() {
  // Reject configuration requests if the driver is in the process of shutting down.
  if (std::holds_alternative<ShuttingDown>(state_)) {
    return ZX_ERR_BAD_STATE;
  }

  if (endpoints_configured_) {
    FDF_LOG(DEBUG, "ConfigureEndpoints: endpoints already configured");
    if (std::holds_alternative<Unconfigured>(state_)) {
      return StartSocketSession();
    }
    return ZX_OK;
  }

  if (pending_endpoint_disable_) {
    if (zx_status_t status = DisableEndpoints(); status != ZX_OK) {
      return status;
    }
  }
  if (bulk_out_endpoint_dead_ || bulk_in_endpoint_dead_ || !bulk_out_ep_.client().is_valid() ||
      !bulk_in_ep_.client().is_valid()) {
    FDF_LOG(ERROR, "Cannot configure vsock endpoints while endpoint is dead or invalid");
    return (bulk_out_endpoint_dead_ || bulk_in_endpoint_dead_) ? ZX_ERR_PEER_CLOSED
                                                               : ZX_ERR_INTERNAL;
  }

  for (auto* ep_desc : {&descriptors_.in_ep, &descriptors_.out_ep}) {
    fuchsia_hardware_usb_function::EndpointConfiguration ep_config;
    fuchsia_hardware_usb_function::EndpointDescriptor desc;
    desc.b_interval(ep_desc->b_interval);
    desc.bm_attributes(ep_desc->bm_attributes);
    desc.w_max_packet_size(le16toh(ep_desc->w_max_packet_size));
    ep_config.descriptor(std::move(desc));
    fidl::Result result =
        function_->ConfigureEndpoint({ep_desc->b_endpoint_address, std::move(ep_config)});
    if (result.is_error()) {
      FDF_SLOG(ERROR, "ConfigureEndpoint failed",
               KV("status", result.error_value().FormatDescription()));
      if (ep_desc == &descriptors_.out_ep) {
        fidl::Result disable_res =
            function_->DisableEndpoint({descriptors_.in_ep.b_endpoint_address});
        if (disable_res.is_error() && !IsExpectedFidlDisconnect(disable_res.error_value())) {
          pending_endpoint_disable_ = true;
        }
      }
      return result.error_value().is_framework_error()
                 ? result.error_value().framework_error().status()
                 : result.error_value().domain_error();
    }
  }

  ZX_DEBUG_ASSERT(bulk_in_ep_.GetTotalCount() == 0);
  if (const size_t actual = bulk_in_ep_.AddRequests(kRequestPoolSize, kMtu); actual == 0) {
    FDF_SLOG(ERROR, "Could not allocate any requests for IN endpoint",
             KV("wanted", kRequestPoolSize));
    (void)DisableAndUnpinEndpoints();
    return ZX_ERR_NO_RESOURCES;
  } else if (actual < kRequestPoolSize) {
    FDF_SLOG(WARNING, "Allocated partial request pool for IN endpoint",
             KV("wanted", kRequestPoolSize), KV("got", actual));
  }
  ZX_DEBUG_ASSERT(bulk_out_ep_.GetTotalCount() == 0);
  if (const size_t actual = bulk_out_ep_.AddRequests(kRequestPoolSize, kMtu); actual == 0) {
    FDF_SLOG(ERROR, "Could not allocate any requests for OUT endpoint",
             KV("wanted", kRequestPoolSize));
    (void)DisableAndUnpinEndpoints();
    return ZX_ERR_NO_RESOURCES;
  } else if (actual < kRequestPoolSize) {
    FDF_SLOG(WARNING, "Allocated partial request pool for OUT endpoint",
             KV("wanted", kRequestPoolSize), KV("got", actual));
  }

  endpoints_configured_ = true;
  zx_status_t status = StartSocketSession();
  if (status != ZX_OK) {
    endpoints_configured_ = false;
    state_ = Unconfigured();
    SyncInspectState();
    (void)DisableAndUnpinEndpoints();
    return status;
  }
  bulk_out_inspect_.SetCancelled(false);
  bulk_in_inspect_.SetCancelled(false);
  return ZX_OK;
}

zx_status_t VsockUsb::StartSocketSession() {
  FDF_LOG(TRACE, "Setting state to Running");
  zx::socket socket;
  zx::socket peer_socket;

  zx_status_t status = zx::socket::create(ZX_SOCKET_DATAGRAM, &socket, &peer_socket);
  if (status != ZX_OK) {
    // There are two errors that can happen here: a kernel out of memory condition which the docs
    // say we shouldn't try to handle, and invalid arguments, which should be impossible.
    FDF_SLOG(FATAL, "Failed to create socket", KV("status", zx_status_get_string(status)));
  }
  state_ = Running(std::move(socket), std::move(peer_socket), this);
  SyncInspectState();
  HandleSocketAvailable();
  ProcessReadsFromSocket();

  std::vector<usb::FidlRequest> requests;
  while (auto req = bulk_out_ep_.GetRequest()) {
    req->reset_buffers(bulk_out_ep_.GetMapped());
    zx_status_t cache_status = req->CacheFlushInvalidate(bulk_out_ep_.GetMapped());
    if (cache_status != ZX_OK) {
      FDF_SLOG(ERROR, "Cache flush failed", KV("status", zx_status_get_string(cache_status)));
    }

    requests.emplace_back(std::move(*req));
  }
  if (!requests.empty()) {
    FDF_SLOG(TRACE, "Queueing read requests", KV("count", requests.size()));
    fidl::OneWayStatus result = bulk_out_ep_.QueueRequests(std::move(requests));
    if (!result.ok()) {
      FDF_SLOG(ERROR, "Failed to QueueRequests", KV("status", result.FormatDescription()));
      return result.status();
    }
  }

  return ZX_OK;
}

zx_status_t VsockUsb::UnconfigureEndpoints(bool disable_immediately) {
  // Defense-in-depth: If the driver is shutting down, unconfiguration is already
  // in progress and endpoints are being torn down. Return ZX_OK without
  // clobbering the ShuttingDown state (which holds completion callbacks). While
  // SetConfigured() already checks for ShuttingDown before calling here, this
  // guard ensures direct or re-entrant invocations safely no-op during teardown.
  if (std::holds_alternative<ShuttingDown>(state_)) {
    return ZX_OK;
  }

  if (!endpoints_configured_) {
    FDF_LOG(DEBUG, "UnconfigureEndpoints: Endpoints already unconfigured");
    return ZX_OK;
  }

  endpoints_configured_ = false;

  // Transition state to Unconfigured before disabling endpoints. As endpoints
  // are disabled, cancelled in-flight requests trigger ReadComplete(). Setting
  // Unconfigured first ensures ReadComplete() sees !Online() and returns
  // requests to the free pool rather than re-queueing them.
  FDF_LOG(TRACE, "UnconfigureEndpoints: Setting endpoint state to unconfigured");
  state_ = Unconfigured();
  SyncInspectState();

  CancelAllEndpoints();

  return disable_immediately ? DisableEndpoints() : ZX_OK;
}

zx_status_t VsockUsb::DisableEndpoints() {
  zx_status_t first_error = ZX_OK;
  // Disable Bulk OUT (RX) before Bulk IN (TX) to halt host-driven DMA ingress
  // before tearing down the transmit path and freeing request buffers.
  for (const uint8_t ep_addr : {BulkOutAddress(), BulkInAddress()}) {
    fidl::Result result = function_->DisableEndpoint({ep_addr});
    if (result.is_error()) {
      if (IsExpectedFidlDisconnect(result.error_value())) {
        FDF_SLOG(DEBUG, "DisableEndpoint failed (expected during disconnect/teardown)",
                 KV("endpoint", static_cast<uint32_t>(ep_addr)),
                 KV("error", result.error_value().FormatDescription()));
      } else {
        FDF_SLOG(ERROR, "DisableEndpoint failed", KV("endpoint", static_cast<uint32_t>(ep_addr)),
                 KV("error", result.error_value().FormatDescription()));
        if (first_error == ZX_OK) {
          first_error = result.error_value().is_framework_error()
                            ? result.error_value().framework_error().status()
                            : result.error_value().domain_error();
        }
      }
    }
  }
  pending_endpoint_disable_ = (first_error != ZX_OK);
  return first_error;
}

zx_status_t VsockUsb::DisableAndUnpinEndpoints() {
  zx_status_t status = DisableEndpoints();
  (void)bulk_out_ep_.DeleteFreeRequests();
  (void)bulk_in_ep_.DeleteFreeRequests();
  return status;
}

void VsockUsb::CancelAllEndpoints() {
  bulk_out_cancelled_ = false;
  bulk_in_cancelled_ = false;
  if (!bulk_out_endpoint_dead_ && bulk_out_ep_.client().is_valid()) {
    bulk_out_ep_->CancelAll().Then([this](fidl::Result<fendpoint::Endpoint::CancelAll>& result) {
      bulk_out_cancelled_ = true;
      bulk_out_inspect_.OnCancelAllComplete();
      if (result.is_error()) {
        if (IsExpectedFidlDisconnect(result.error_value())) {
          FDF_SLOG(
              DEBUG,
              "Failed to cancel all for bulk out endpoint (expected during disconnect/teardown)",
              KV("error", result.error_value().FormatDescription()));
        } else {
          FDF_LOG(WARNING, "Failed to cancel all for bulk out endpoint: %s",
                  result.error_value().FormatDescription().c_str());
        }
      }
      CheckUnconfigureComplete();
      if (std::holds_alternative<ShuttingDown>(state_) && !HasPendingRequests()) {
        ShutdownComplete();
      }
    });
  } else {
    bulk_out_cancelled_ = true;
    bulk_out_inspect_.SetCancelled(true);
  }
  if (!bulk_in_endpoint_dead_ && bulk_in_ep_.client().is_valid()) {
    bulk_in_ep_->CancelAll().Then([this](fidl::Result<fendpoint::Endpoint::CancelAll>& result) {
      bulk_in_cancelled_ = true;
      bulk_in_inspect_.OnCancelAllComplete();
      if (result.is_error()) {
        if (IsExpectedFidlDisconnect(result.error_value())) {
          FDF_SLOG(
              DEBUG,
              "Failed to cancel all for bulk in endpoint (expected during disconnect/teardown)",
              KV("error", result.error_value().FormatDescription()));
        } else {
          FDF_LOG(WARNING, "Failed to cancel all for bulk in endpoint: %s",
                  result.error_value().FormatDescription().c_str());
        }
      }
      CheckUnconfigureComplete();
      if (std::holds_alternative<ShuttingDown>(state_) && !HasPendingRequests()) {
        ShutdownComplete();
      }
    });
  } else {
    bulk_in_cancelled_ = true;
    bulk_in_inspect_.SetCancelled(true);
  }
}

void VsockUsb::CheckUnconfigureComplete() {
  if (!unconfigure_completer_.has_value()) {
    return;
  }
  if (!bulk_out_cancelled_ || !bulk_in_cancelled_ || HasPendingRequests()) {
    return;
  }
  zx_status_t status = DisableAndUnpinEndpoints();
  function_inspect_.RecordEvent("DisableEndpoints complete");
  function_inspect_.OnUnconfigureComplete();
  auto completer = std::move(*unconfigure_completer_);
  unconfigure_completer_.reset();
  completer.Reply(zx::make_result(status));

  if (pending_configure_completer_.has_value()) {
    auto cfg_completer = std::move(*pending_configure_completer_);
    pending_configure_completer_.reset();
    zx_status_t cfg_status = ConfigureEndpoints();
    if (cfg_status == ZX_OK) {
      function_inspect_.OnConfigured();
    }
    cfg_completer.Reply(zx::make_result(cfg_status));
  }
}

void VsockUsb::SetConfigured(SetConfiguredRequest& request,
                             SetConfiguredCompleter::Sync& completer) {
  bool configured = request.configured();
  if (std::holds_alternative<ShuttingDown>(state_)) {
    // We're already shutting down, so we can't configure the endpoints, no-op
    // succeed.
    if (configured) {
      fdf::warn("Received configured = true, but we're shutting down");
    } else {
      fdf::debug("Received configured = false while shutting down");
    }
    completer.Reply(zx::ok());
    return;
  }

  fdescriptor::UsbSpeed speed = request.speed();
  FDF_LOG(TRACE, "SetConfigured(%d, %d)", configured, static_cast<uint32_t>(speed));
  if (configured) {
    if (unconfigure_completer_.has_value()) {
      FDF_LOG(
          INFO,
          "SetConfigured(true) arrived while SetConfigured(false) drain in flight; deferring configure");
      if (pending_configure_completer_.has_value()) {
        pending_configure_completer_->Reply(zx::error(ZX_ERR_CANCELED));
        pending_configure_completer_.reset();
      }
      pending_configure_completer_.emplace(completer.ToAsync());
      return;
    }
    zx_status_t status = ConfigureEndpoints();
    if (status == ZX_OK) {
      function_inspect_.OnConfigured();
    }
    completer.Reply(zx::make_result(status));
    return;
  }

  if (pending_configure_completer_.has_value()) {
    FDF_LOG(INFO, "SetConfigured(false) supersedes pending SetConfigured(true)");
    pending_configure_completer_->Reply(zx::error(ZX_ERR_CANCELED));
    pending_configure_completer_.reset();
  }

  if (!endpoints_configured_) {
    if (!unconfigure_completer_.has_value() && pending_endpoint_disable_) {
      completer.Reply(zx::make_result(DisableEndpoints()));
      return;
    }
    completer.Reply(zx::ok());
    return;
  }

  function_inspect_.OnUnconfigureStart();
  UnconfigureEndpoints(/*disable_immediately=*/false);
  unconfigure_completer_.emplace(completer.ToAsync());
  CheckUnconfigureComplete();
}

void VsockUsb::SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) {
  if (!endpoints_configured_) {
    FDF_LOG(WARNING, "SetInterface called while endpoints are not configured");
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }
  if (request.interface() != descriptors_.data_interface.b_interface_number ||
      request.alt_setting() != descriptors_.data_interface.b_alternate_setting) {
    FDF_LOG(WARNING,
            "SetInterface unexpected parameters: got (interface=%u, alt=%u), expected (%u, %u)",
            request.interface(), request.alt_setting(),
            descriptors_.data_interface.b_interface_number,
            descriptors_.data_interface.b_alternate_setting);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }
  completer.Reply(zx::make_result(ConfigureEndpoints()));
}

void VsockUsb::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_usb_function::UsbFunctionInterface> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  FDF_LOG(ERROR, "Unknown method ordinal: %lu", metadata.method_ordinal);
}

std::optional<usb::FidlRequest> VsockUsb::PrepareTx() {
  if (!Online()) {
    return std::nullopt;
  }

  auto request = bulk_in_ep_.GetRequest();
  if (!request) {
    FDF_SLOG(DEBUG, "No available TX requests");
    return std::nullopt;
  }
  request->clear_buffers();

  return request;
}

void VsockUsb::HandleSocketReadable(async_dispatcher_t*, async::WaitBase*, zx_status_t status,
                                    const zx_packet_signal_t* signal) {
  FDF_LOG(TRACE, "HandleSocketReadable(..., %d, ...)", status);
  if (status != ZX_OK) {
    if (status != ZX_ERR_CANCELED) {
      FDF_SLOG(WARNING, "Unexpected error waiting on socket",
               KV("status", zx_status_get_string(status)));
    }

    return;
  }

  if (signal != nullptr && (signal->observed & ZX_SOCKET_PEER_CLOSED) &&
      !(signal->observed & ZX_SOCKET_READABLE)) {
    FDF_LOG(INFO, "Client socket closed, returning to ready state");
    ResetState();
    return;
  }

  auto request = PrepareTx();

  if (!request) {
    return;
  }

  // This should always be true because when we registered VMOs, we only registered one per
  // request.
  ZX_ASSERT((*request)->data()->size() == 1);

  std::optional<usb::MappedVmo> mapped = bulk_in_ep_.GetMappedRegion(request->request(), 0);

  if (!mapped.has_value()) {
    FDF_LOG(ERROR, "Failed to map request");
    ZX_ASSERT(!bulk_in_ep_.RequestsFull());
    bulk_in_ep_.PutRequest(std::move(*request));
    bulk_in_inspect_.UpdateTxQueue(bulk_in_ep_.GetInFlightCount());
    return;
  }

  size_t actual;
  uint8_t* data = reinterpret_cast<uint8_t*>(mapped->addr);

  const size_t old_index = state_.index();
  std::visit(
      [this, data, &actual, &status](auto&& state) {
        state_ = std::forward<decltype(state)>(state).SendData(data, kMtu, &actual, &status);
      },
      std::move(state_));
  if (state_.index() != old_index) {
    SyncInspectState();
  }

  if (status == ZX_OK) {
    (*request)->data()->at(0).size(actual);
    (*request)->short_(actual < kMtu);
    status = request->CacheFlush(bulk_in_ep_.GetMapped());
    if (status != ZX_OK) {
      FDF_SLOG(ERROR, "Cache flush failed", KV("status", zx_status_get_string(status)));
      ZX_ASSERT(!bulk_in_ep_.RequestsFull());
      bulk_in_ep_.PutRequest(std::move(*request));
    } else {
      FDF_LOG(DEBUG, "Queuing write request (data)");
      fidl::OneWayStatus result = bulk_in_ep_.QueueRequest(std::move(*request));
      if (!result.ok()) {
        FDF_SLOG(ERROR, "Failed to QueueRequests", KV("status", result.FormatDescription()));
      }
    }
  } else {
    if (status == ZX_ERR_PEER_CLOSED) {
      FDF_LOG(DEBUG, "SendData peer closed, returning request to pool");
    } else {
      FDF_LOG(WARNING, "SendData failed, returning request to pool");
    }
    ZX_ASSERT(!bulk_in_ep_.RequestsFull());
    bulk_in_ep_.PutRequest(std::move(*request));
  }

  std::visit(
      [this](auto& state) {
        if (state.ReadsWaiting()) {
          ProcessReadsFromSocket();
        }
      },
      state_);
  bulk_in_inspect_.UpdateTxQueue(bulk_in_ep_.GetInFlightCount());
}

VsockUsb::State VsockUsb::Running::SendData(uint8_t* data, size_t len, size_t* actual,
                                            zx_status_t* status) && {
  *status = socket_.read(0, data, len, actual);

  if (*status != ZX_OK && *status != ZX_ERR_SHOULD_WAIT) {
    if (*status != ZX_ERR_PEER_CLOSED) {
      FDF_SLOG(ERROR, "Failed to read from socket", KV("status", zx_status_get_string(*status)));
    }
    FDF_LOG(INFO, "Client socket closed, returning to ready state");
    return Unconfigured();
  }

  return std::move(*this);
}

void VsockUsb::HandleSocketWritable(async_dispatcher_t*, async::WaitBase*, zx_status_t status,
                                    const zx_packet_signal_t*) {
  FDF_LOG(TRACE, "HandleSocketWritable(..., %d, ...)", status);

  if (status != ZX_OK) {
    if (status != ZX_ERR_CANCELED) {
      FDF_SLOG(WARNING, "Unexpected error waiting on socket",
               KV("status", zx_status_get_string(status)));
    }

    return;
  }

  const size_t old_index = state_.index();
  std::visit([this](auto&& state) { state_ = std::forward<decltype(state)>(state).Writable(); },
             std::move(state_));
  if (state_.index() != old_index) {
    SyncInspectState();
  }
  std::visit(
      [this](auto& state) {
        if (state.WritesWaiting()) {
          ProcessWritesToSocket();
        }
      },
      state_);
}

VsockUsb::State VsockUsb::Running::Writable() && {
  while (!socket_out_queue_.empty()) {
    const auto& packet = socket_out_queue_.front();
    size_t actual;
    zx_status_t status = socket_.write(0, packet.data(), packet.size(), &actual);

    if (status == ZX_OK) {
      socket_out_queue_.pop();
    } else if (status == ZX_ERR_SHOULD_WAIT) {
      break;
    } else {
      if (status != ZX_ERR_PEER_CLOSED) {
        FDF_SLOG(ERROR, "Failed to write to socket", KV("status", zx_status_get_string(status)));
      }
      FDF_LOG(INFO, "Client socket closed, returning to ready state");
      return Unconfigured();
    }
  }

  return std::move(*this);
}

void VsockUsb::SetCallback(fuchsia_hardware_vsockbridge::wire::UsbSetCallbackRequest* request,
                           SetCallbackCompleter::Sync& completer) {
  FDF_LOG(TRACE, "SetCallback");
  uint64_t id = ++callback_id_;
  callback_ = Callback(fidl::WireSharedClient(std::move(request->callback), dispatcher_,
                                              fidl::ObserveTeardown([this, id]() {
                                                if (callback_id_ == id) {
                                                  callback_ = std::nullopt;
                                                }
                                              })));
  auto* running = std::get_if<Running>(&state_);
  if (endpoints_configured_ && (!running || !running->has_peer_socket()) &&
      !std::holds_alternative<ShuttingDown>(state_)) {
    zx_status_t status = StartSocketSession();
    if (status != ZX_OK) {
      FDF_SLOG(ERROR, "Failed to start socket session on SetCallback",
               KV("status", zx_status_get_string(status)));
    }
  } else {
    HandleSocketAvailable();
  }

  completer.Reply();
}

void VsockUsb::HandleSocketAvailable() {
  if (!callback_) {
    FDF_LOG(TRACE, "No callback set, deferring socket callback");
    return;
  }

  auto* running = std::get_if<Running>(&state_);
  if (!running || !running->has_peer_socket()) {
    FDF_LOG(TRACE, "No peer socket created yet, deferring socket callback");
    return;
  }

  FDF_LOG(TRACE, "Callback set and peer socket available, sending socket to callback");
  (*callback_)(*running->TakePeerSocket());
}

void VsockUsb::Callback::operator()(zx::socket socket) {
  if (!fidl_.is_valid()) {
    return;
  }

  fidl_->NewLink(std::move(socket))
      .Then([](fidl::WireUnownedResult<fuchsia_hardware_vsockbridge::Callback::NewLink>& result) {
        if (!result.ok()) {
          auto res = result.FormatDescription();
          if (IsExpectedFidlDisconnect(result.error())) {
            FDF_SLOG(DEBUG, "Failed to share socket with disconnecting component",
                     KV("status", res));
          } else {
            FDF_SLOG(ERROR, "Failed to share socket with component", KV("status", res));
          }
        }
      });
}

VsockUsb::State VsockUsb::Unconfigured::ReceiveData(uint8_t*, size_t len, VsockUsb* owner) && {
  if (owner->endpoints_configured_) {
    FDF_SLOG(DEBUG, "Dropped incoming data (no client socket connected)", KV("bytes", len));
  } else {
    FDF_SLOG(WARNING, "Dropped incoming data (device not configured)", KV("bytes", len));
  }
  return std::move(*this);
}

VsockUsb::State VsockUsb::ShuttingDown::ReceiveData(uint8_t*, size_t len, VsockUsb* owner) && {
  FDF_SLOG(WARNING, "Dropped incoming data (device shutting down)", KV("bytes", len));
  return std::move(*this);
}

VsockUsb::State VsockUsb::Running::ReceiveData(uint8_t* data, size_t len, VsockUsb* owner) && {
  FDF_LOG(TRACE, "Running::ReceiveData(%zu)", len);

  if (len == 0) {
    return std::move(*this);
  }

  if (socket_out_queue_.empty()) {
    size_t actual;
    zx_status_t status = socket_.write(0, data, len, &actual);

    if (status == ZX_OK) {
      return std::move(*this);
    }

    if (status != ZX_ERR_SHOULD_WAIT) {
      if (status != ZX_ERR_PEER_CLOSED) {
        FDF_SLOG(ERROR, "Failed to write to socket", KV("status", zx_status_get_string(status)));
      }
      FDF_LOG(INFO, "Client socket closed, returning to ready state");
      return Unconfigured();
    }
  }

  bool was_empty = socket_out_queue_.empty();
  socket_out_queue_.emplace(data, data + len);
  if (was_empty) {
    owner->ProcessWritesToSocket();
  }

  return std::move(*this);
}

void VsockUsb::ReadBatchComplete(std::vector<fendpoint::Completion> completions) {
  for (auto& c : completions) {
    ReadComplete(std::move(c));
  }
}

void VsockUsb::ReadComplete(fendpoint::Completion completion) {
  FDF_LOG(TRACE, "ReadComplete (status: %d, size: %zu)", *completion.status(),
          *completion.transfer_size());

  const zx_status_t status = *completion.status();
  auto request = usb::FidlRequest(std::move(completion.request().value()));
  if (status == ZX_ERR_IO_NOT_PRESENT) {
    FDF_LOG(
        INFO,
        "Device disconnected from host or requires reconfiguration. Unconfiguring endpoints and returning request to pool");
    ZX_ASSERT(!bulk_out_ep_.RequestsFull());
    bulk_out_ep_.PutRequest(std::move(request));
    bulk_out_inspect_.UpdateRxQueue(bulk_out_ep_.GetInFlightCount());
    if (!std::holds_alternative<ShuttingDown>(state_)) {
      state_ = Unconfigured();
      SyncInspectState();
    }
    CheckUnconfigureComplete();
    if (std::holds_alternative<ShuttingDown>(state_) && !HasPendingRequests()) {
      ShutdownComplete();
    }
    return;
  }

  // Set when the RX buffer of |request| cannot be resolved, so the request is returned to the pool
  // below instead of being re-queued with an unmapped buffer.
  bool buffer_unavailable = false;
  if (status == ZX_OK) {
    if (zx_status_t flush_status = request.CacheFlushInvalidate(bulk_out_ep_.GetMapped());
        flush_status != ZX_OK) {
      FDF_SLOG(ERROR, "Cache flush invalidate failed",
               KV("status", zx_status_get_string(flush_status)));
      buffer_unavailable = true;
    } else {
      // This should always be true because when we registered VMOs, we only registered one per
      // request.
      ZX_ASSERT(request->data()->size() == 1);
      std::optional<usb::MappedVmo> mapped = bulk_out_ep_.GetMappedRegion(request.request(), 0);
      const size_t data_length = completion.transfer_size().value_or(0);
      if (!mapped.has_value()) {
        FDF_SLOG(ERROR, "Failed to map RX data");
        buffer_unavailable = true;
      } else if (data_length > mapped->size) {
        FDF_SLOG(ERROR, "RX transfer size exceeds request buffer", KV("transfer_size", data_length),
                 KV("buffer_size", mapped->size));
        bulk_out_inspect_.AddFailedRxBytes(data_length);
      } else {
        uint8_t* data = reinterpret_cast<uint8_t*>(mapped->addr);
        bulk_out_inspect_.AddRxBytes(data_length);

        const size_t old_index = state_.index();
        std::visit(
            [this, data, data_length](auto&& state) {
              state_ = std::forward<decltype(state)>(state).ReceiveData(data, data_length, this);
            },
            std::move(state_));
        if (state_.index() != old_index) {
          SyncInspectState();
        }
      }
    }
  } else if (status != ZX_ERR_CANCELED && status != ZX_ERR_BAD_STATE) {
    FDF_SLOG(ERROR, "Read failed", KV("status", zx_status_get_string(status)));
    bulk_out_inspect_.AddFailedRxBytes(request.length());
  }

  if (!buffer_unavailable && Online() && status != ZX_ERR_CANCELED && status != ZX_ERR_BAD_STATE) {
    request.reset_buffers(bulk_out_ep_.GetMapped());
    FDF_LOG(TRACE, "Re-queuing read request");
    fidl::OneWayStatus result = bulk_out_ep_.QueueRequest(std::move(request));
    if (!result.ok()) {
      FDF_SLOG(ERROR, "Failed to QueueRequests", KV("status", result.FormatDescription()));
    }
  } else {
    ZX_ASSERT(!bulk_out_ep_.RequestsFull());
    bulk_out_ep_.PutRequest(std::move(request));
    CheckUnconfigureComplete();
    if (std::holds_alternative<ShuttingDown>(state_)) {
      FDF_LOG(DEBUG, "Shutting down from ReadComplete");
      bulk_out_inspect_.UpdateRxQueue(bulk_out_ep_.GetInFlightCount());
      if (!HasPendingRequests()) {
        ShutdownComplete();
      }
      return;
    }
    if (!Online()) {
      FDF_LOG(DEBUG, "ReadComplete while unconnected");
    }
  }
  bulk_out_inspect_.UpdateRxQueue(bulk_out_ep_.GetInFlightCount());
}

void VsockUsb::WriteBatchComplete(std::vector<fendpoint::Completion> completions) {
  for (auto& c : completions) {
    WriteComplete(std::move(c));
  }
}

void VsockUsb::WriteComplete(fendpoint::Completion completion) {
  FDF_LOG(TRACE, "WriteComplete");
  zx_status_t status = *completion.status();
  auto request = usb::FidlRequest(std::move(completion.request().value()));
  size_t size = request.length();
  if (status == ZX_OK) {
    bulk_in_inspect_.AddTxBytes(completion.transfer_size().value_or(0));
  } else if (status != ZX_ERR_CANCELED) {
    bulk_in_inspect_.AddFailedTxBytes(size);
  }
  ZX_ASSERT(!bulk_in_ep_.RequestsFull());
  bulk_in_ep_.PutRequest(std::move(request));
  CheckUnconfigureComplete();
  if (std::holds_alternative<ShuttingDown>(state_)) {
    FDF_LOG(DEBUG, "Shutting down from WriteComplete");
    bulk_in_inspect_.UpdateTxQueue(bulk_in_ep_.GetInFlightCount());
    if (!HasPendingRequests()) {
      ShutdownComplete();
    }
    return;
  }

  FDF_LOG(DEBUG, "Write completed");
  ProcessReadsFromSocket();
  bulk_in_inspect_.UpdateTxQueue(bulk_in_ep_.GetInFlightCount());
}

void VsockUsb::Shutdown(fit::function<void()> callback) {
  if (auto* state = std::get_if<ShuttingDown>(&state_)) {
    state->AddCallback(std::move(callback));
    return;
  }

  if (throughput_tracker_) {
    throughput_tracker_->Stop();
  }

  if (pending_configure_completer_.has_value()) {
    pending_configure_completer_->Reply(zx::error(ZX_ERR_CANCELED));
    pending_configure_completer_.reset();
  }

  // Transition to ShuttingDown before canceling endpoints so any completions delivered
  // as a result of CancelAll observe the ShuttingDown state and drain into the pool.
  state_ = ShuttingDown(std::move(callback));
  SyncInspectState();
  CancelAllEndpoints();

  if (!HasPendingRequests()) {
    ShutdownComplete();
  }
}

void VsockUsb::ShutdownComplete() {
  if (auto state = std::get_if<ShuttingDown>(&state_)) {
    if (state->IsFinished() || !bulk_out_cancelled_ || !bulk_in_cancelled_ ||
        HasPendingRequests()) {
      return;
    }
    if (unconfigure_completer_.has_value()) {
      (void)DisableAndUnpinEndpoints();
      endpoints_configured_ = false;
      function_inspect_.RecordEvent("DisableEndpoints complete");
      function_inspect_.OnUnconfigureComplete();
      unconfigure_completer_->Reply(zx::ok());
      unconfigure_completer_.reset();
    } else {
      if (endpoints_configured_) {
        (void)DisableAndUnpinEndpoints();
        endpoints_configured_ = false;
      } else {
        (void)bulk_out_ep_.DeleteFreeRequests();
        (void)bulk_in_ep_.DeleteFreeRequests();
      }
      function_inspect_.SetConfigured(false);
    }
    bulk_in_ep_.SetOnUnbind(nullptr);
    bulk_out_ep_.SetOnUnbind(nullptr);
    bulk_in_ep_.Close();
    bulk_out_ep_.Close();
    state->FinishWithCallback();
  } else {
    FDF_SLOG(ERROR, "ShutdownComplete called outside of shutdown path");
  }
}

FUCHSIA_DRIVER_EXPORT2(VsockUsb);
