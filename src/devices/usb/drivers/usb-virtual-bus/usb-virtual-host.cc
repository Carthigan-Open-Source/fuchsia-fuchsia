// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-virtual-bus/usb-virtual-host.h"

#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <optional>

#include <fbl/auto_lock.h>
#include <usb/request-fidl.h>
#include <usb/usb-request.h>

#include "src/devices/usb/drivers/usb-virtual-bus/usb-virtual-bus.h"

namespace usb_virtual_bus {

UsbVirtualHost::~UsbVirtualHost() { CancelPendingControls(ZX_ERR_IO_NOT_PRESENT); }

void UsbVirtualHost::CancelPendingControls(zx_status_t status) {
  std::map<uint64_t, ControlCompleter::Async> pending;
  {
    fbl::AutoLock lock(&pending_controls_->lock);
    pending.swap(pending_controls_->pending);
  }
  for (auto& [id, completer] : pending) {
    completer.Reply(zx::error(status));
  }
}

void UsbVirtualHost::on_fidl_error(fidl::UnbindInfo error) { bus_->FinishRemove<UsbVirtualHost>(); }
fuchsia_hardware_usb_hci::UsbHciService::InstanceHandler UsbVirtualHost::GetInstanceHandler() {
  return fuchsia_hardware_usb_hci::UsbHciService::InstanceHandler({
      .device =
          bindings_.CreateHandler(this, bus_->async_dispatcher(), fidl::kIgnoreBindingClosure),
  });
}

void UsbVirtualHost::UsbHciRequestQueue(usb_request_t* req,
                                        const usb_request_complete_callback_t* complete_cb) {
  Request request(req, *complete_cb, sizeof(usb_request_t));

  uint8_t index = EpAddressToIndex(request.request()->header.ep_address);
  if (index >= USB_MAX_EPS) {
    fdf::error("usb_virtual_bus_host_queue bad endpoint {}\n",
               request.request()->header.ep_address);
    request.Complete(ZX_ERR_INVALID_ARGS, 0);
    return;
  }

  async::PostTask(bus_->async_dispatcher(), [this, index, request = std::move(request)]() mutable {
    bus_->ep(index).host().QueueRequest(std::move(request));
  });
}

void UsbVirtualHost::UsbHciSetBusInterface(const usb_bus_interface_protocol_t* bus_intf) {}

void UsbVirtualHost::SetInterface(SetInterfaceRequest& request,
                                  SetInterfaceCompleter::Sync& completer) {
  zx::result result = bus_->SetBusInterface(std::move(request.interface()));
  if (result.is_error()) {
    fdf::error("Failed to set bus interface {}", result);
    completer.Reply(result.take_error());
    return;
  }
  completer.Reply(zx::ok());
}

size_t UsbVirtualHost::UsbHciGetMaxDeviceCount() { return 1; }

void UsbVirtualHost::GetMaxDeviceCount(GetMaxDeviceCountCompleter::Sync& completer) {
  completer.Reply(UsbHciGetMaxDeviceCount());
}

zx_status_t UsbVirtualHost::UsbHciEnableEndpoint(uint32_t device_id,
                                                 const usb_endpoint_descriptor_t* ep_desc,
                                                 const usb_ss_ep_comp_descriptor_t* ss_com_desc,
                                                 bool enable) {
  return ZX_OK;
}

void UsbVirtualHost::EnableEndpoint(EnableEndpointRequest& request,
                                    EnableEndpointCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

uint64_t UsbVirtualHost::UsbHciGetCurrentFrame() { return 0; }

void UsbVirtualHost::GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) {
  completer.Reply(UsbHciGetCurrentFrame());
}

zx_status_t UsbVirtualHost::UsbHciConfigureHub(uint32_t device_id, usb_speed_t speed,
                                               const usb_hub_descriptor_t* desc, bool multi_tt) {
  return ZX_OK;
}

void UsbVirtualHost::ConfigureHub(ConfigureHubRequest& request,
                                  ConfigureHubCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

zx_status_t UsbVirtualHost::UsbHciHubDeviceAdded(uint32_t device_id, uint32_t port,
                                                 usb_speed_t speed) {
  return ZX_OK;
}

void UsbVirtualHost::HubDeviceAdded(HubDeviceAddedRequest& request,
                                    HubDeviceAddedCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

zx_status_t UsbVirtualHost::UsbHciHubDeviceRemoved(uint32_t device_id, uint32_t port) {
  return ZX_OK;
}

void UsbVirtualHost::HubDeviceRemoved(HubDeviceRemovedRequest& request,
                                      HubDeviceRemovedCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

zx_status_t UsbVirtualHost::UsbHciHubDeviceReset(uint32_t device_id, uint32_t port) {
  return ZX_ERR_NOT_SUPPORTED;
}

void UsbVirtualHost::HubDeviceReset(HubDeviceResetRequest& request,
                                    HubDeviceResetCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

zx_status_t UsbVirtualHost::UsbHciResetEndpoint(uint32_t device_id, uint8_t ep_address) {
  return ZX_ERR_NOT_SUPPORTED;
}

void UsbVirtualHost::ResetEndpoint(ResetEndpointRequest& request,
                                   ResetEndpointCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

zx_status_t UsbVirtualHost::UsbHciResetDevice(uint32_t hub_address, uint32_t device_id) {
  return ZX_ERR_NOT_SUPPORTED;
}

void UsbVirtualHost::ResetDevice(ResetDeviceRequest& request,
                                 ResetDeviceCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

size_t UsbVirtualHost::UsbHciGetMaxTransferSize(uint32_t device_id, uint8_t ep_address) {
  return 65536;
}

void UsbVirtualHost::GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                                        GetMaxTransferSizeCompleter::Sync& completer) {
  completer.Reply(zx::ok(UsbHciGetMaxTransferSize(request.device_id(), request.ep_address())));
}

void UsbVirtualHost::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  if (bus_->GetConnectedState() != UsbVirtualBus::ConnectedState::kConnected &&
      bus_->GetConnectedState() != UsbVirtualBus::ConnectedState::kConnecting) {
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  if (request.device_id() >= UsbHciGetMaxDeviceCount()) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  const auto& setup = request.setup();
  const bool is_in = usb_request_is_in(setup.bm_request_type());
  const uint16_t length = setup.w_length();
  if (is_in) {
    if (!request.write().empty() || length > fuchsia_hardware_usb_hci::kMaxControlRequestLen) {
      completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
      return;
    }
  } else if (request.write().size() != length) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (!bus_->dci_intf().is_valid()) {
    fdf::error("Dci Interface not ready");
    completer.Reply(zx::error(ZX_ERR_UNAVAILABLE));
    return;
  }

  uint64_t control_id = 0;
  {
    fbl::AutoLock lock(&pending_controls_->lock);
    control_id = pending_controls_->next_id++;
    pending_controls_->pending.emplace(control_id, completer.ToAsync());
  }

  bus_->dci_intf()
      ->Control({setup, std::move(request.write())})
      .ThenExactlyOnce(
          [state = pending_controls_, control_id, is_in, length](
              fidl::Result<fuchsia_hardware_usb_dci::UsbDciInterface::Control>& result) mutable {
            std::optional<ControlCompleter::Async> async_completer;
            {
              fbl::AutoLock lock(&state->lock);
              auto it = state->pending.find(control_id);
              if (it == state->pending.end()) {
                return;
              }
              async_completer.emplace(std::move(it->second));
              state->pending.erase(it);
            }
            if (result.is_error()) {
              async_completer->Reply(zx::error(result.error_value().is_framework_error()
                                                   ? ZX_ERR_IO_NOT_PRESENT
                                                   : result.error_value().domain_error()));
              return;
            }
            if (result->read().size() > length) {
              fdf::error("Buffer overflow!");
              async_completer->Reply(zx::error(ZX_ERR_NO_MEMORY));
              return;
            }
            async_completer->Reply(fit::ok(fuchsia_hardware_usb_hci::UsbHciControlResponse{
                {.read = is_in ? std::move(result->read()) : std::vector<uint8_t>{}}}));
          });
}

void UsbVirtualHost::CancelControl(CancelControlRequest& request,
                                   CancelControlCompleter::Sync& completer) {
  if (bus_->GetConnectedState() != UsbVirtualBus::ConnectedState::kConnected &&
      bus_->GetConnectedState() != UsbVirtualBus::ConnectedState::kConnecting) {
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  if (request.device_id() >= UsbHciGetMaxDeviceCount()) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  CancelPendingControls(ZX_ERR_CANCELED);
  bus_->ep(0).host().CommonCancelAll(ZX_ERR_CANCELED);
  completer.Reply(zx::ok());
}

void UsbVirtualHost::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_usb_hci::UsbHci> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::warn("Unknown UsbHci method ordinal: {}", metadata.method_ordinal);
}

zx_status_t UsbVirtualHost::UsbHciCancelAll(uint32_t device_id, uint8_t ep_address) {
  uint8_t index = EpAddressToIndex(ep_address);
  if (index >= USB_MAX_EPS) {
    return ZX_ERR_INVALID_ARGS;
  }

  if (index == 0 && device_id < UsbHciGetMaxDeviceCount()) {
    CancelPendingControls(ZX_ERR_CANCELED);
  }
  bus_->ep(index).host().CommonCancelAll(ZX_ERR_CANCELED);
  return ZX_OK;
}

size_t UsbVirtualHost::UsbHciGetRequestSize() {
  return Request::RequestSize(sizeof(usb_request_t));
}

void UsbVirtualHost::ConnectToEndpoint(ConnectToEndpointRequest& request,
                                       ConnectToEndpointCompleter::Sync& completer) {
  uint8_t index = EpAddressToIndex(request.ep_addr());
  if (index >= USB_MAX_EPS) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  zx_status_t status = bus_->ep(index).host().Connect(std::move(request.ep()));
  completer.Reply(zx::make_result(status));
}

}  // namespace usb_virtual_bus
