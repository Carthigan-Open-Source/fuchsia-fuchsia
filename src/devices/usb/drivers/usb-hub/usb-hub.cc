// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-hub/usb-hub.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/fit/defer.h>
#include <lib/zx/time.h>
#include <stdlib.h>
#include <unistd.h>
#include <zircon/assert.h>
#include <zircon/listnode.h>
#include <zircon/syscalls.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <algorithm>
#include <atomic>
#include <cstring>
#include <optional>
#include <span>
#include <utility>

#include <usb/interface-list.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace fusb = fuchsia_hardware_usb;

namespace usb_hub {

usb_speed_t PortStatus::GetSpeed(usb_speed_t hub_speed) const {
  usb_speed_t speed;
  if (hub_speed == fidl::ToUnderlying(fdescriptor::UsbSpeed::kSuper)) {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kSuper);
  } else if (status.w_port_status & USB_PORT_LOW_SPEED) {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kLow);
  } else if (status.w_port_status & USB_PORT_HIGH_SPEED) {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kHigh);
  } else {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kFull);
  }
  return speed;
}

void PortStatus::Reset() {
  connected = false;
  reset_pending = false;
  link_active = false;
}

UsbHubDevice::~UsbHubDevice() { Shutdown(); }

zx_status_t UsbHubDevice::UsbHubInterfaceResetPort(uint32_t port) {
  // Synchronous ControlOut/ControlTransfer runs on the shared usb-bus synchronized dispatcher;
  // usb-bus needs EP0 offload (fxr/1997780) before wiring up UsbHciInterface.ResetPort to avoid
  // self-deadlock.
  return SetFeature(kClassPortOut, USB_FEATURE_PORT_RESET, static_cast<uint8_t>(port));
}

zx_status_t UsbHubDevice::GetPortStatus() {
  std::vector<zx::result<usb_port_status_t>> pending_actions;
  pending_actions.reserve(hub_descriptor_.b_nbr_ports);
  for (uint8_t i = 1; i <= hub_descriptor_.b_nbr_ports; i++) {
    pending_actions.push_back(GetPortStatus(PortNumber(i)));
  }
  size_t index = 0;
  for (auto& result : pending_actions) {
    if (result.is_error()) {
      return result.error_value();
    }
    fbl::AutoLock l(&async_execution_context_);
    ZX_ASSERT(index < port_status_.size());
    port_status_[index].status = result.value();
    index++;
  }
  return ZX_OK;
}

zx::result<> UsbHubDevice::InitInterruptEndpoint() {
  zx::result interfaces = usb_descriptors::InterfaceList::Create(usb_.borrow(), /*skip_alt=*/false);
  if (interfaces.is_error()) {
    fdf::error("Failed to fetch USB descriptors: {}", interfaces);
    return interfaces.take_error();
  }
  bool found_ep = false;
  usb_endpoint_info_descriptor_t interrupt_endpoint{};
  const usb_ss_ep_comp_descriptor_info_t* interrupt_ss_comp = nullptr;
  // According to USB 2.0 Specification section 11.12.1 a hub should have exactly one
  // interrupt endpoint and no other endpoints.
  for (const auto& interface : *interfaces) {
    if (interface.descriptor()->b_num_endpoints == 1) {
      auto eplist = interface.GetEndpointList();
      auto ep = eplist.begin();
      if (ep == eplist.end() || !usb_ep_is_int(ep->descriptor()) ||
          !usb_ep_is_in(ep->descriptor())) {
        continue;
      }
      interrupt_endpoint = *ep->descriptor();
      interrupt_ss_comp = ep->ss_companion().value_or(nullptr);
      found_ep = true;
      break;
    }
  }
  if (!found_ep) {
    fdf::error("Initialization failed: no interrupt endpoint found");
    return zx::error(ZX_ERR_IO);
  }
  const size_t max_packet = usb_ep_max_packet(&interrupt_endpoint);
  if (max_packet == 0) {
    fdf::error("Initialization failed: interrupt endpoint has zero max packet size");
    return zx::error(ZX_ERR_IO);
  }
  interrupt_max_packet_ = max_packet;
  const fdescriptor::wire::UsbEndpointDescriptor fidl_ep_desc{
      .b_length = interrupt_endpoint.b_length,
      .b_descriptor_type = interrupt_endpoint.b_descriptor_type,
      .b_endpoint_address = interrupt_endpoint.b_endpoint_address,
      .bm_attributes = interrupt_endpoint.bm_attributes,
      .w_max_packet_size = le16toh(interrupt_endpoint.w_max_packet_size),
      .b_interval = interrupt_endpoint.b_interval,
  };
  fdescriptor::wire::UsbSsEpCompDescriptor fidl_ss_comp_desc{};
  if (interrupt_ss_comp != nullptr) {
    fidl_ss_comp_desc = {
        .b_length = interrupt_ss_comp->b_length,
        .b_descriptor_type = interrupt_ss_comp->b_descriptor_type,
        .b_max_burst = interrupt_ss_comp->b_max_burst,
        .bm_attributes = interrupt_ss_comp->bm_attributes,
        .w_bytes_per_interval = le16toh(interrupt_ss_comp->w_bytes_per_interval),
    };
  }
  const uint8_t ep_addr = interrupt_endpoint.b_endpoint_address;
  const auto enable_endpoint = [&](bool enable) -> zx_status_t {
    const fidl::WireResult result =
        fidl::WireCall(usb_)->EnableEndpoint(fidl_ep_desc, fidl_ss_comp_desc, enable);
    if (!result.ok()) {
      if (!enable && result.is_peer_closed()) {
        fdf::debug("EnableEndpoint(0x{:02x}, false) on closed channel: {}", ep_addr,
                   result.FormatDescription());
        return ZX_ERR_PEER_CLOSED;
      }
      fdf::error("EnableEndpoint(0x{:02x}, {}) transport error: {}", ep_addr, enable,
                 result.FormatDescription());
      return result.status();
    }
    if (result->is_error()) {
      const zx_status_t err = result->error_value();
      return err == ZX_OK ? ZX_ERR_INTERNAL : err;
    }
    return ZX_OK;
  };
  zx_status_t status = enable_endpoint(true);
  if (status != ZX_OK) {
    fdf::error("Initialization failed due to {}", zx_status_get_string(status));
    return zx::error(status);
  }
  auto disable_endpoint = fit::defer([&] {
    zx_status_t disable_status = enable_endpoint(false);
    if (disable_status != ZX_OK && disable_status != ZX_ERR_IO_NOT_PRESENT &&
        disable_status != ZX_ERR_PEER_CLOSED) {
      fdf::warn("Failed to disable interrupt endpoint 0x{:02x} during cleanup: {}", ep_addr,
                zx_status_get_string(disable_status));
    }
  });

  status = interrupt_ep_.Init(ep_addr, usb_, dispatcher());
  if (status != ZX_OK) {
    fdf::error("Failed to initialize interrupt endpoint client: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  // Once the Endpoint channel is bound, closing it triggers controller-side endpoint disable.
  disable_endpoint.cancel();
  return zx::ok();
}

zx::result<> UsbHubDevice::Start(fdf::DriverContext context) {
  std::shared_ptr<fdf::Namespace> incoming(context.take_incoming());

  zx::result usb = incoming->Connect<fusb::UsbService::Device>();
  if (usb.is_error()) {
    fdf::error("Failed to connect to parent USB FIDL service: {}", usb);
    return usb.take_error();
  }
  usb_ = std::move(*usb);

  zx::result bus = compat::ConnectBanjo<ddk::UsbBusProtocolClient>(incoming);
  if (bus.is_error()) {
    fdf::error("Failed to connect to parent USB bus protocol: {}", bus);
    return bus.take_error();
  }
  bus_ = *bus;
  if (!bus_.is_valid()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  // First -- configure all endpoints and initialize the hub interface
  if (zx::result ep_status = InitInterruptEndpoint(); ep_status.is_error()) {
    return ep_status.take_error();
  }
  interrupt_ep_.SetOnUnbind([this](fidl::UnbindInfo info) { OnInterruptEndpointUnbind(info); });
  {
    fbl::AutoLock l(&interrupt_queue_lock_);
    interrupt_endpoint_initialized_ = true;
  }
  auto shutdown_on_error = fit::defer([this] { Shutdown(); });

  if (interrupt_ep_.AddRequests(1, interrupt_max_packet_) != 1) {
    fdf::error("Initialization failed: could not register interrupt endpoint request");
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  {
    std::optional<usb::FidlRequest> request = interrupt_ep_.GetRequest();
    if (!request.has_value()) {
      fdf::error("Could not get interrupt request from endpoint pool");
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    zx::result<uint64_t> vmo_id = PrepareInterruptRequest(*request);
    interrupt_ep_.PutRequest(std::move(*request));
    if (vmo_id.is_error()) {
      fdf::error("Could not prepare interrupt request: {}", vmo_id);
      return vmo_id.take_error();
    }
    interrupt_vmo_id_ = *vmo_id;
  }
  const fidl::WireResult speed_result = fidl::WireCall(usb_)->GetDeviceSpeed();
  if (!speed_result.ok()) {
    fdf::error("Failed to get device speed: {}", speed_result.FormatDescription());
    return zx::error(speed_result.status());
  }
  speed_ = fidl::ToUnderlying(speed_result->speed);
  uint16_t desc_type = (speed_ == fdescriptor::UsbSpeed::kSuper
                            ? fidl::ToUnderlying(fdescriptor::DescriptorType::kHubSuperSpeed)
                            : fidl::ToUnderlying(fdescriptor::DescriptorType::kHub));

  auto result = GetUsbHubDescriptor(desc_type);
  if (result.is_error()) {
    fdf::error("Could not create usb hub descriptor");
    return result.take_error();
  }
  usb_hub_descriptor_t descriptor = result.value();
  fbl::AutoLock l(&async_execution_context_);
  hub_descriptor_ = descriptor;
  {
    port_status_ = fbl::Array<PortStatus>(new PortStatus[hub_descriptor_.b_nbr_ports],
                                          hub_descriptor_.b_nbr_ports);
  }
  auto raw_desc = descriptor;

  // Config bus
  zx_status_t status = bus_.SetHubInterface(this, &usb_hub_interface_protocol_ops_);
  if (status != ZX_OK) {
    fdf::error("Could not set hub interface");
    return zx::error(status);
  }
  // TODO(https://fxbug.dev/42133694): Support multi-TT hubs properly. Currently, we
  // operate in single-TT mode even if the hub supports multiple TTs.
  status = bus_.ConfigureHub(speed_, &raw_desc, false);
  if (status != ZX_OK) {
    fdf::error("Could not configure hub");
    return zx::error(status);
  }

  // Once the hub is initialized, power on the ports and wait as per spec

  status = PowerOnPorts();
  if (status != ZX_OK) {
    fdf::error("Could not power on all ports");
    return zx::error(status);
  }

  status = zx::nanosleep(zx::deadline_after(zx::msec(2 * hub_descriptor_.b_power_on2_pwr_good)));
  if (status != ZX_OK) {
    fdf::error("Failed to sleep");
    return zx::error(status);
  }

  // Next -- we retrieve the port status
  status = GetPortStatus();
  if (status != ZX_OK) {
    fdf::error("Could not get port status");
    return zx::error(status);
  }

  // Finally -- we can start the interrupt loop
  // and bringup our initial set of devices
  status = StartInterruptLoop();
  if (status != ZX_OK) {
    return zx::error(status);
  }
  shutdown_on_error.cancel();
  return zx::ok();
}

void UsbHubDevice::HandlePortStatusChanged(PortNumber port) {
  const auto& status = port_status_[PortNumberToIndex(port).value()];
  if (status.status.w_port_change & USB_C_PORT_CONNECTION) {
    if (status.status.w_port_status & USB_C_PORT_CONNECTION) {
      if (HandleDeviceConnected(port)) {
        // Wait for a post-reset GetPortStatus() instead of matching the stale
        // pre-reset w_port_status snapshot against the new reset_pending.
        return;
      }
    } else if (status.connected) {
      HandleDeviceDisconnected(port);
    }
  }
  if (status.reset_pending && (status.status.w_port_status & USB_C_PORT_ENABLE) &&
      !(status.status.w_port_status & USB_C_PORT_RESET)) {
    HandleResetComplete(port);
  }
}

void UsbHubDevice::OnInterruptEndpointUnbind(fidl::UnbindInfo info) {
  endpoint_unbound_.store(true, std::memory_order_release);
  if (shutting_down_) {
    fdf::debug("Interrupt endpoint unbound during shutdown: {}", info.FormatDescription());
    return;
  }
  if (info.is_peer_closed() && info.status() == ZX_ERR_IO_NOT_PRESENT) {
    fdf::debug("Interrupt endpoint unbound: {}", info.FormatDescription());
  } else {
    fdf::warn("Interrupt endpoint unbound unexpectedly: {}", info.FormatDescription());
  }
  DisconnectAllPorts();
}

zx::result<uint64_t> UsbHubDevice::PrepareInterruptRequest(usb::FidlRequest& request) {
  auto& data = request->data();
  if (!data.has_value() || data->size() != 1) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  auto& region = data->at(0);
  const std::optional<uint64_t> vmo_id = region.vmo_id();
  const std::optional<uint64_t> expected_vmo_id = interrupt_vmo_id_;
  if (!vmo_id.has_value() || (expected_vmo_id.has_value() && *vmo_id != *expected_vmo_id)) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  request.set_interrupt();
  request->defer_completion().reset();
  region.offset(0).size(interrupt_max_packet_);
  std::optional<usb::MappedVmo> mapped = interrupt_ep_.GetMappedRegion(request.request(), 0);
  if (!mapped.has_value() || mapped->size < interrupt_max_packet_) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  // Clean and invalidate before DMA write so stale dirty cache lines cannot overwrite data
  // written by the host controller on non-coherent architectures.
  zx_status_t status = zx_cache_flush(reinterpret_cast<void*>(mapped->addr), interrupt_max_packet_,
                                      ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(*vmo_id);
}

void UsbHubDevice::InterruptComplete(std::vector<fendpoint::Completion> completions) {
  auto is_stopped = [this] {
    fbl::AutoLock l(&async_execution_context_);
    return interrupt_stopped_ || shutting_down_ ||
           endpoint_unbound_.load(std::memory_order_acquire);
  };
  auto mark_stopped = [this] {
    fbl::AutoLock l(&async_execution_context_);
    interrupt_stopped_ = true;
  };
  std::optional<usb::FidlRequest> requeue_req;

  for (auto& completion : completions) {
    if (!completion.request().has_value()) {
      mark_stopped();
      if (!shutting_down_) {
        fdf::error("Interrupt completion missing request");
        DisconnectAllPorts();
      }
      continue;
    }

    usb::FidlRequest request(std::move(*completion.request()));
    bool valid_region = false;
    if (const auto& regions = request.request().data();
        regions.has_value() && regions->size() == 1 && interrupt_vmo_id_.has_value()) {
      const std::optional<uint64_t>& vmo_id = regions->at(0).vmo_id();
      valid_region = vmo_id.has_value() && *vmo_id == *interrupt_vmo_id_;
    }
    if (!valid_region) {
      mark_stopped();
      if (!shutting_down_) {
        fdf::error("Interrupt completion returned unexpected buffer");
        DisconnectAllPorts();
      }
      continue;
    }

    {
      fbl::AutoLock l(&async_execution_context_);
      if (!interrupt_in_flight_) {
        interrupt_stopped_ = true;
        if (!shutting_down_) {
          fdf::error("Received unexpected duplicate interrupt completion");
          DisconnectAllPorts();
        }
        continue;
      }
      interrupt_in_flight_ = false;
    }

    if (is_stopped()) {
      interrupt_ep_.PutRequest(std::move(request));
      mark_stopped();
      continue;
    }

    if (!completion.status().has_value()) {
      fdf::error("Interrupt completion missing status");
      interrupt_ep_.PutRequest(std::move(request));
      mark_stopped();
      DisconnectAllPorts();
      continue;
    }

    const zx_status_t status = *completion.status();
    if (status != ZX_OK) {
      if (status == ZX_ERR_IO_NOT_PRESENT) {
        fdf::debug("Interrupt request completed with {}", zx_status_get_string(status));
      } else {
        fdf::warn("Interrupt request failed: {}", zx_status_get_string(status));
      }
      interrupt_ep_.PutRequest(std::move(request));
      mark_stopped();
      DisconnectAllPorts();
      continue;
    }

    if (!completion.transfer_size().has_value()) {
      fdf::error("Interrupt completion missing transfer_size");
      interrupt_ep_.PutRequest(std::move(request));
      mark_stopped();
      DisconnectAllPorts();
      continue;
    }

    // Data to be extracted from the request
    const size_t hub_bit_count =
        hub_descriptor_.b_nbr_ports + 1;  // Number of ports including the hub itself
    const uint64_t transfer_size = *completion.transfer_size();
    if (transfer_size > hub_bit_count) {
      fdf::error("Data received from request is more than number of ports");
      interrupt_ep_.PutRequest(std::move(request));
      mark_stopped();
      DisconnectAllPorts();
      continue;
    }

    std::optional<usb::MappedVmo> mapped = interrupt_ep_.GetMappedRegion(request.request(), 0);
    if (!mapped.has_value() || transfer_size > interrupt_max_packet_ ||
        transfer_size > mapped->size) {
      fdf::error("Could not copy data correctly");
      interrupt_ep_.PutRequest(std::move(request));
      mark_stopped();
      DisconnectAllPorts();
      continue;
    }

    const size_t data_length = static_cast<size_t>(transfer_size);
    const size_t byte_padding =
        ((hub_bit_count - 1) / sizeof(uint8_t)) + 1;  // byte padding for handling response
    std::vector<uint8_t> data(hub_bit_count + byte_padding, 0);
    if (data_length > 0) {
      zx_status_t flush_status = zx_cache_flush(reinterpret_cast<void*>(mapped->addr), data_length,
                                                ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
      if (flush_status != ZX_OK) {
        fdf::error("Failed to invalidate interrupt buffer cache: {}",
                   zx_status_get_string(flush_status));
        interrupt_ep_.PutRequest(std::move(request));
        mark_stopped();
        DisconnectAllPorts();
        continue;
      }
      memcpy(data.data(), reinterpret_cast<const void*>(mapped->addr), data_length);
    }
    mapped.reset();

    // bit zero is hub status
    if (data[0] & hubStatusBit) {
      // TODO(https://fxbug.dev/42136073) what to do here?
      fdf::error("usb_hub_interrupt_complete hub status changed");
    }
    // Iterate through the bitmap (bitmap length and port count is the same)
    bool port_error = false;
    for (uint8_t port = 1; port <= hub_descriptor_.b_nbr_ports; port++) {
      uint8_t bit = port % 8;
      uint8_t byte = port / 8;
      if (data[byte] & (1 << bit)) {
        auto port_number = PortNumber(port);
        auto port_result = GetPortStatus(port_number);
        if (port_result.is_error()) {
          fdf::error("Could not get port status");
          DisconnectAllPorts();
          port_error = true;
          break;
        }
        fbl::AutoLock l(&async_execution_context_);
        port_status_[PortNumberToIndex(port_number).value()].status = port_result.value();
        HandlePortStatusChanged(port_number);
      }
    }
    if (port_error || is_stopped()) {
      interrupt_ep_.PutRequest(std::move(request));
      mark_stopped();
      continue;
    }

    requeue_req.emplace(std::move(request));
  }

  if (requeue_req.has_value()) {
    if (is_stopped()) {
      interrupt_ep_.PutRequest(std::move(*requeue_req));
      return;
    }
    zx::result<uint64_t> prep_status = PrepareInterruptRequest(*requeue_req);
    if (prep_status.is_error()) {
      interrupt_ep_.PutRequest(std::move(*requeue_req));
      mark_stopped();
      if (!shutting_down_) {
        fdf::error("Could not prepare interrupt request: {}", prep_status);
        DisconnectAllPorts();
      }
      return;
    }
    QueueInterruptRequest(std::move(*requeue_req));
  }
}

void UsbHubDevice::QueueInterruptRequest(usb::FidlRequest request) {
  {
    fbl::AutoLock l(&async_execution_context_);
    if (interrupt_stopped_) {
      interrupt_ep_.PutRequest(std::move(request));
      return;
    }
  }
  fidl::OneWayStatus status(fidl::Status::Ok());
  {
    fbl::AutoLock l(&interrupt_queue_lock_);
    if (shutting_down_ || endpoint_unbound_.load(std::memory_order_acquire) ||
        !interrupt_endpoint_initialized_) {
      l.release();
      interrupt_ep_.PutRequest(std::move(request));
      return;
    }
    // Hold interrupt_queue_lock_ across the non-blocking one-way channel write so
    // Shutdown()'s CancelAll() is always written strictly after QueueRequests().
    status = interrupt_ep_.QueueRequest(std::move(request));
  }
  {
    fbl::AutoLock l(&async_execution_context_);
    if (status.ok()) {
      interrupt_in_flight_ = true;
      return;
    }
    interrupt_stopped_ = true;
  }
  if (!shutting_down_) {
    fdf::error("Failed to queue interrupt request: {}", status.FormatDescription());
    DisconnectAllPorts();
  }
}

zx_status_t UsbHubDevice::StartInterruptLoop() {
  zx_status_t status = async::PostTask(dispatcher(), [this] {
    auto is_stopped = [this] {
      fbl::AutoLock l(&async_execution_context_);
      return interrupt_stopped_ || shutting_down_ ||
             endpoint_unbound_.load(std::memory_order_acquire);
    };
    if (is_stopped()) {
      return;
    }
    // Process any pre-attached ports
    {
      fbl::AutoLock l(&async_execution_context_);
      for (size_t i = 0; i < port_status_.size(); i++) {
        HandlePortStatusChanged(IndexToPortNumber(PortArrayIndex(static_cast<uint8_t>(i))));
      }
    }
    if (is_stopped()) {
      return;
    }
    std::optional<usb::FidlRequest> req = interrupt_ep_.GetRequest();
    if (!req.has_value()) {
      fdf::error("Interrupt request unavailable when starting loop");
      DisconnectAllPorts();
      return;
    }
    QueueInterruptRequest(std::move(*req));
  });
  if (status != ZX_OK) {
    fdf::error("Could not post interrupt loop task: {}", zx_status_get_string(status));
  }
  return status;
}

void UsbHubDevice::DisconnectAllPorts() {
  // Tell the rest of the system that any devices connected to this hub are no longer present.
  fbl::AutoLock l(&async_execution_context_);
  for (size_t i = 0; i < port_status_.size(); i++) {
    if (port_status_[i].connected) {
      port_status_[i].connected = false;
      port_status_[i].status.w_port_status &= ~USB_C_PORT_CONNECTION;
      HandleDeviceDisconnected(IndexToPortNumber(PortArrayIndex(static_cast<uint8_t>(i))),
                               DisconnectMode::kTeardown);
    }
  }
}

zx_status_t UsbHubDevice::ResetPort(PortNumber port) {
  zx_status_t status = SetFeature(kClassPortOut, USB_FEATURE_PORT_RESET, port.value());
  if (status != ZX_OK) {
    return status;
  }
  fbl::AutoLock l(&async_execution_context_);
  port_status_[PortNumberToIndex(port).value()].reset_pending = true;
  return ZX_OK;
}

PortNumber UsbHubDevice::GetPortNumber(const PortStatus& status) {
  // This is safe even from non-async context as we are not actually accessing
  // the data in port_status, just fetching the pointer.
  fbl::AutoLock l(&async_execution_context_);
  return PortNumber(static_cast<uint8_t>(&status - port_status_.data()) + 1);
}

void UsbHubDevice::EnumerateNext() {
  if (!pending_enumeration_list_.is_empty()) {
    BeginEnumeration(GetPortNumber(pending_enumeration_list_.front()));
  }
}

void UsbHubDevice::BeginEnumeration(PortNumber port) {
  zx_status_t status = ResetPort(port);
  if (status == ZX_OK) {
    return;
  }
  if (!shutting_down_) {
    if (status == ZX_ERR_IO_NOT_PRESENT) {
      fdf::debug("Hub disconnected while resetting port {}: {}", port.value(),
                 zx_status_get_string(status));
    } else {
      fdf::error("Failed to reset port {}: {}", port.value(), zx_status_get_string(status));
    }
  }
  // Port reset failed -- remove the port and advance unless shutting down or
  // hub disconnected.
  fbl::AutoLock l(&async_execution_context_);
  pending_enumeration_list_.erase(port_status_[PortNumberToIndex(port).value()]);
  if (!shutting_down_ && status != ZX_ERR_IO_NOT_PRESENT) {
    EnumerateNext();
  }
}

bool UsbHubDevice::HandleDeviceConnected(PortNumber port) {
  auto& status = port_status_[PortNumberToIndex(port).value()];
  if (status.connected) {
    if (status.reset_pending && ((uint32_t{status.status.w_port_status} &
                                  (uint32_t{USB_PORT_ENABLE} | uint32_t{USB_PORT_RESET})) != 0)) {
      // A reset is still active or just finished for the attached device; keep
      // it at the head so two ports are not enabled at Address 0 together.
      return false;
    }
    // Disconnect existing device.
    HandleDeviceDisconnected(port);
  }

  // Connect new device.
  status.connected = true;
  bool was_empty = pending_enumeration_list_.is_empty();
  pending_enumeration_list_.push_back(&status);
  if (was_empty) {
    EnumerateNext();
  }
  return true;
}

void UsbHubDevice::HandleDeviceDisconnected(PortNumber port, DisconnectMode mode) {
  auto& status = port_status_[PortNumberToIndex(port).value()];
  bool was_front = false;
  if (status.InContainer()) {
    was_front = (&pending_enumeration_list_.front() == &status);
    pending_enumeration_list_.erase(status);
  }
  bool link_status = status.link_active;
  status.Reset();
  if (link_status) {
    bus_.DeviceRemoved(port.value());
  }
  if (was_front && mode == DisconnectMode::kAdvanceEnumeration) {
    EnumerateNext();
  }
}

void UsbHubDevice::HandleResetComplete(PortNumber port) {
  port_status_[PortNumberToIndex(port).value()].reset_pending = false;
  auto speed = port_status_[PortNumberToIndex(port).value()].GetSpeed(speed_);
  zx_status_t status = bus_.DeviceAdded(port.value(), speed);
  if (status != ZX_OK && !shutting_down_) {
    fdf::error("Failed to add device on port {}: {}", port.value(), zx_status_get_string(status));
    // On USB 2.0 hubs, disable the downstream port so the unenumerated device does not remain
    // active at Default Address 0 (USB 2.0 section 11.24.2.2; per USB 3.2 section 10.16.2.4,
    // ClearPortFeature(PORT_ENABLE) is not supported on Enhanced SuperSpeed hubs), and clear the
    // hub's TT buffer for Low/Full-Speed devices behind a High-Speed hub (USB 2.0 section
    // 11.24.2.3).
    if (speed_ != fdescriptor::UsbSpeed::kSuper &&
        speed_ != fdescriptor::UsbSpeed::kEnhancedSuper) {
      zx_status_t disable_status =
          ClearFeature(kClassPortOut, USB_FEATURE_PORT_ENABLE, port.value());
      if (disable_status != ZX_OK && disable_status != ZX_ERR_IO_NOT_PRESENT) {
        fdf::error("Failed to disable port {} after DeviceAdded error: {}", port.value(),
                   zx_status_get_string(disable_status));
      }
    }
    if (speed_ == fdescriptor::UsbSpeed::kHigh &&
        (speed == fdescriptor::UsbSpeed::kLow || speed == fdescriptor::UsbSpeed::kFull)) {
      constexpr uint8_t kClearTtBuffer = 8;
      // USB 2.0 section 11.24.2.3 Table 11-18: Clear TT Buffer for Control EP0 at Default
      // Address 0 in both OUT (bit 15 = 0) and IN (bit 15 = 1) directions on Single-TT
      // (wIndex = 1).
      constexpr uint16_t kClearTtEp0Addr0Out = 0x0000;
      constexpr uint16_t kClearTtEp0Addr0In = 0x8000;
      for (uint16_t tt_value : {kClearTtEp0Addr0Out, kClearTtEp0Addr0In}) {
        zx_status_t tt_status = ControlOut(kClassPortOut, kClearTtBuffer, tt_value, 1);
        if (tt_status != ZX_OK && tt_status != ZX_ERR_IO_NOT_PRESENT) {
          fdf::error("Failed to clear TT buffer ({:#06x}) for port {}: {}", tt_value, port.value(),
                     zx_status_get_string(tt_status));
        }
      }
    }
  }

  port_status_[PortNumberToIndex(port).value()].link_active = (status == ZX_OK);
  pending_enumeration_list_.erase(port_status_[PortNumberToIndex(port).value()]);
  EnumerateNext();
}

zx_status_t UsbHubDevice::PowerOnPorts() {
  std::vector<zx_status_t> port_statuses;
  port_statuses.reserve(hub_descriptor_.b_nbr_ports);
  for (uint8_t i = 0; i < hub_descriptor_.b_nbr_ports; i++) {
    port_statuses.push_back(SetFeature(kClassPortOut, USB_FEATURE_PORT_POWER, i + 1));
  }

  for (auto& status : port_statuses) {
    if (status != ZX_OK) {
      return status;
    }
  }
  return ZX_OK;
}

zx::result<usb_port_status_t> UsbHubDevice::GetPortStatus(PortNumber port) {
  usb_port_status_t status{};
  zx::result<size_t> actual = ControlIn(
      kClassPortIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0, port.value(),
      std::span<uint8_t>(reinterpret_cast<uint8_t*>(&status), sizeof(status)));
  if (actual.is_error()) {
    return actual.take_error();
  }
  if (*actual != sizeof(status)) {
    fdf::error("ERROR: Request response size does not match port_status size");
    return zx::error(ZX_ERR_BAD_STATE);
  }
  uint16_t port_change = status.w_port_change;
  std::vector<zx_status_t> pending_operations;
  if (port_change & USB_C_PORT_CONNECTION) {
    fdf::debug("USB_C_PORT_CONNECTION ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_CONNECTION, port.value()));
  }
  if (port_change & USB_C_PORT_ENABLE) {
    fdf::debug("USB_C_PORT_ENABLE ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_ENABLE, port.value()));
  }
  if (port_change & USB_C_PORT_SUSPEND) {
    fdf::debug("USB_C_PORT_SUSPEND ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_SUSPEND, port.value()));
  }
  if (port_change & USB_C_PORT_OVER_CURRENT) {
    fdf::debug("USB_C_PORT_OVER_CURRENT ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_OVER_CURRENT, port.value()));
  }
  if (port_change & USB_C_PORT_RESET) {
    fdf::debug("USB_C_PORT_RESET");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_RESET, port.value()));
  }
  if (port_change & USB_C_BH_PORT_RESET) {
    fdf::debug("USB_C_BH_PORT_RESET");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_BH_PORT_RESET, port.value()));
  }
  if (port_change & USB_C_PORT_LINK_STATE) {
    fdf::debug("USB_C_PORT_LINK_STATE");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_LINK_STATE, port.value()));
  }
  if (port_change & USB_C_PORT_CONFIG_ERROR) {
    fdf::debug("USB_C_PORT_CONFIG_ERROR");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_CONFIG_ERROR, port.value()));
  }
  for (auto& feature_status : pending_operations) {
    if (feature_status != ZX_OK) {
      return zx::error(ZX_ERR_BAD_STATE);
    }
  }
  return zx::ok(status);
}

void UsbHubDevice::Stop(fdf::StopCompleter completer) {
  zx_status_t status = Shutdown();
  if (status != ZX_OK) {
    fdf::error("Shutdown() failed during stop: {}", zx_status_get_string(status));
  }
  interrupt_ep_.Close();
  DisconnectAllPorts();
  completer(zx::ok());
}

zx_status_t UsbHubDevice::Shutdown() {
  if (shutting_down_.exchange(true)) {
    return ZX_OK;
  }
  bool cancel_endpoint = false;
  {
    // shutting_down_ is set, so no request is queued once this lock releases.
    fbl::AutoLock l(&interrupt_queue_lock_);
    cancel_endpoint = interrupt_endpoint_initialized_;
  }
  zx_status_t cancel_status = ZX_OK;
  if (cancel_endpoint && interrupt_ep_.client().is_valid()) {
    fidl::WireResult result = interrupt_ep_.client().wire_sync()->CancelAll();
    if (!result.ok()) {
      if (result.is_peer_closed() || result.is_canceled()) {
        fdf::debug("CancelAll() on closed endpoint: {}", result.FormatDescription());
      } else {
        fdf::error("CancelAll() transport error: {}", result.FormatDescription());
        cancel_status = result.status();
      }
    } else if (result->is_error()) {
      zx_status_t status = result->error_value();
      if (status == ZX_ERR_IO_NOT_PRESENT) {
        fdf::debug("CancelAll() for endpoint of disconnected device");
      } else {
        fdf::error("CancelAll() error: {}", zx_status_get_string(status));
        cancel_status = status;
      }
    }
  }
  // TODO(https://fxbug.dev/42163107): Cancel Control endpoint when supported
  const bool on_dispatcher = dispatcher() == nullptr ||
                             (fdf::Dispatcher::GetCurrent()->get() != nullptr &&
                              fdf::Dispatcher::GetCurrent()->async_dispatcher() == dispatcher());
  if (on_dispatcher) {
    if (cancel_endpoint) {
      interrupt_ep_.Close();
    }
    DisconnectAllPorts();
  } else {
    // Defer Close() to the driver dispatcher so calling Shutdown() while InterruptComplete()
    // blocks in a synchronous callback (such as bus_.DeviceAdded()) cannot deadlock waiting
    // for EndpointClient's in-flight callback to drain.
    async::PostTask(dispatcher(), [this, cancel_endpoint] {
      if (cancel_endpoint) {
        interrupt_ep_.Close();
      }
      DisconnectAllPorts();
    });
  }
  return cancel_status;
}

zx_status_t UsbHubDevice::SetFeature(uint8_t request_type, uint16_t feature, uint16_t index) {
  return ControlOut(request_type, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
                    feature, index);
}

zx_status_t UsbHubDevice::ClearFeature(uint8_t request_type, uint16_t feature, uint16_t index) {
  return ControlOut(request_type, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                    feature, index);
}

zx::result<size_t> UsbHubDevice::ControlTransfer(uint8_t request_type, uint8_t request,
                                                 uint16_t value, uint16_t index,
                                                 std::span<uint8_t> read_buffer) {
  if (!usb_.is_valid()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }

  const fdescriptor::wire::UsbSetup setup{
      .bm_request_type = request_type,
      .b_request = request,
      .w_value = value,
      .w_index = index,
      .w_length = static_cast<uint16_t>(read_buffer.size()),
  };
  const fidl::WireResult result =
      fidl::WireCall(usb_)->ControlTransfer(setup, /*timeout_ns=*/0, {});
  if (!result.ok()) {
    if (result.is_peer_closed() || result.is_canceled()) {
      fdf::debug("ControlTransfer on closed channel: {}", result.FormatDescription());
    } else {
      fdf::error("ControlTransfer transport error: {}", result.FormatDescription());
    }
    return zx::error(result.status());
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    return zx::error(err == ZX_OK ? ZX_ERR_INTERNAL : err);
  }
  const fidl::VectorView<uint8_t>& read_data = result->value()->read_data;
  if (read_data.size() > read_buffer.size()) {
    fdf::error("ControlTransfer returned {} bytes, exceeding buffer size {}", read_data.size(),
               read_buffer.size());
    return zx::error(ZX_ERR_IO_OVERRUN);
  }
  if (!read_data.empty()) {
    memcpy(read_buffer.data(), read_data.data(), read_data.size());
  }
  return zx::ok(read_data.size());
}

zx::result<size_t> UsbHubDevice::ControlIn(uint8_t request_type, uint8_t request, uint16_t value,
                                           uint16_t index, std::span<uint8_t> read_buffer) {
  if (!usb_request_is_in(request_type) || read_buffer.size() > kMaxRequestLength) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  return ControlTransfer(request_type, request, value, index, read_buffer);
}

zx_status_t UsbHubDevice::ControlOut(uint8_t request_type, uint8_t request, uint16_t value,
                                     uint16_t index) {
  if (!usb_request_is_out(request_type)) {
    return ZX_ERR_INVALID_ARGS;
  }
  return ControlTransfer(request_type, request, value, index, {}).status_value();
}

}  // namespace usb_hub

FUCHSIA_DRIVER_EXPORT2(usb_hub::UsbHubDevice);
