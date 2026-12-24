// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/composite/c/banjo.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <zircon/assert.h>

#include <algorithm>
#include <bit>

#include <fbl/alloc_checker.h>
#include <fbl/auto_lock.h>
#include <usb/descriptors.h>
#include <usb/usb-request.h>

#include "src/devices/usb/drivers/usb-composite/usb-composite.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_composite {

namespace {

constexpr uint8_t kEndpointReservedMask = 0x70;

bool IsValidNonZeroEndpointAddress(uint8_t ep_address) {
  return (ep_address & kEndpointReservedMask) == 0 && usb_ep_num(ep_address) != 0;
}

// Maps a valid endpoint address to an index in [0, USB_MAX_EPS).
// Bits [3:0] are the endpoint number (0..15) and bit 7 is the direction (shifted to bit 4).
uint8_t GetEndpointIndex(uint8_t ep_address) {
  const unsigned addr = ep_address;
  return static_cast<uint8_t>((addr & fdescriptor::kEndpointNumberMask) |
                              ((addr & fdescriptor::kEndpointDirectionMask) >> 3u));
}

constexpr size_t InterfaceWordIndex(uint8_t interface_id) { return interface_id / 64u; }

constexpr uint64_t InterfaceBitMask(uint8_t interface_id) {
  return uint64_t{1} << (static_cast<unsigned>(interface_id) % 64u);
}

}  // namespace

zx::result<std::unique_ptr<UsbInterface>> UsbInterface::Create(
    UsbComposite* composite, const ddk::UsbProtocolClient& usb,
    fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_new,
    const usb_interface_descriptor_t* interface_desc, size_t desc_length,
    async_dispatcher_t* dispatcher) {
  fbl::AllocChecker ac;
  auto interface =
      fbl::make_unique_checked<UsbInterface>(&ac, composite, usb, std::move(usb_new), dispatcher);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  auto* device_desc = composite->device_descriptor();
  uint8_t usb_class, usb_subclass, usb_protocol;

  if (interface_desc->b_interface_class == fdescriptor::UsbClass::kPerInterface) {
    usb_class = device_desc->b_device_class;
    usb_subclass = device_desc->b_device_sub_class;
    usb_protocol = device_desc->b_device_protocol;
  } else {
    // class/subclass/protocol defined per-interface
    usb_class = interface_desc->b_interface_class;
    usb_subclass = interface_desc->b_interface_sub_class;
    usb_protocol = interface_desc->b_interface_protocol;
  }

  auto status = interface->Init(interface_desc, desc_length, interface_desc->b_interface_number,
                                usb_class, usb_subclass, usb_protocol);
  if (status != ZX_OK) {
    return zx::error(status);
  }

  status = interface->ConfigureEndpoints(interface_desc->b_interface_number, 0);
  if (status != ZX_OK) {
    return zx::error(status);
  }

  return zx::ok(std::move(interface));
}

zx::result<std::unique_ptr<UsbInterface>> UsbInterface::Create(
    UsbComposite* composite, const ddk::UsbProtocolClient& usb,
    fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_new,
    const usb_interface_assoc_descriptor_t* assoc_desc, size_t desc_length,
    async_dispatcher_t* dispatcher) {
  fbl::AllocChecker ac;
  auto interface =
      fbl::make_unique_checked<UsbInterface>(&ac, composite, usb, std::move(usb_new), dispatcher);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  auto* device_desc = composite->device_descriptor();
  uint8_t usb_class, usb_subclass, usb_protocol;

  if (assoc_desc->b_function_class == 0) {
    usb_class = device_desc->b_device_class;
    usb_subclass = device_desc->b_device_sub_class;
    usb_protocol = device_desc->b_device_protocol;
  } else {
    // class/subclass/protocol defined per-interface
    usb_class = assoc_desc->b_function_class;
    usb_subclass = assoc_desc->b_function_sub_class;
    usb_protocol = assoc_desc->b_function_protocol;
  }

  // Interfaces in an IAD interface collection must be contiguous.
  auto last_interface_id = assoc_desc->b_first_interface + assoc_desc->b_interface_count - 1;
  auto status = interface->Init(assoc_desc, desc_length, static_cast<uint8_t>(last_interface_id),
                                usb_class, usb_subclass, usb_protocol);
  if (status != ZX_OK) {
    return zx::error(status);
  }

  usb::UnownedInterfaceList assoc_list(const_cast<usb_interface_assoc_descriptor_t*>(assoc_desc),
                                       desc_length, true);
  for (const auto& intf : assoc_list) {
    if (!intf.association() || intf.association() != assoc_desc) {
      break;
    }
    if (!intf.descriptor()) {
      fdf::error("Malformed USB descriptor detected!");
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    zx_status_t status = interface->ConfigureEndpoints(intf.descriptor()->b_interface_number, 0);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }

  return zx::ok(std::move(interface));
}

UsbInterface::~UsbInterface() {
  if (controller_.is_valid() && !node_removed_) {
    fidl::OneWayStatus result = fidl::WireCall(controller_)->Remove();
    if (!result.ok()) {
      fdf::debug("Failed to remove node {}: {}", name_, result.FormatDescription());
    }
  }
  if (outgoing_ != nullptr) {
    if (zx::result result = outgoing_->RemoveService<fuchsia_hardware_usb::UsbService>(name_);
        result.is_error()) {
      fdf::warn("Failed to remove UsbService instance {}: {}", name_, result);
    }
    if (zx::result result =
            outgoing_->RemoveService<fuchsia_hardware_usb_composite::Service>(name_);
        result.is_error()) {
      fdf::warn("Failed to remove composite Service instance {}: {}", name_, result);
    }
  }
}

zx::result<fidl::ClientEnd<fuchsia_driver_framework::NodeController>> UsbInterface::AddChild(
    fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
    const std::shared_ptr<fdf::OutgoingDirectory>& outgoing, std::string_view name,
    std::vector<fuchsia_driver_framework::NodeProperty2> properties) {
  if (controller_.is_valid()) {
    return zx::error(ZX_ERR_ALREADY_BOUND);
  }
  name_ = name;

  // Serve the Banjo protocols that DFv1 returned from DdkGetProtocol().
  compat::DeviceServer::BanjoConfig banjo_config{.default_proto_id = ZX_PROTOCOL_USB};
  banjo_config.callbacks[ZX_PROTOCOL_USB] = usb_banjo_server_.callback();
  banjo_config.callbacks[ZX_PROTOCOL_USB_COMPOSITE] = usb_composite_banjo_server_.callback();
  compat_server_.Initialize(name_, std::nullopt, std::move(banjo_config));
  if (zx_status_t status = compat_server_.Serve(dispatcher_, outgoing.get()); status != ZX_OK) {
    fdf::error("Failed to serve compat device server: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  zx::result result = outgoing->AddService<fuchsia_hardware_usb::UsbService>(
      fuchsia_hardware_usb::UsbService::InstanceHandler({
          .device = bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure),
      }),
      name_);
  if (result.is_error()) {
    fdf::error("Failed to add UsbService: {}", result);
    return result.take_error();
  }
  auto remove_usb_service = fit::defer([&] {
    if (zx::result res = outgoing->RemoveService<fuchsia_hardware_usb::UsbService>(name_);
        res.is_error()) {
      fdf::warn("Failed to remove UsbService instance {}: {}", name_, res);
    }
  });

  zx::result composite_result = outgoing->AddService<fuchsia_hardware_usb_composite::Service>(
      fuchsia_hardware_usb_composite::Service::InstanceHandler({
          .device =
              composite_bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure),
      }),
      name_);
  if (composite_result.is_error()) {
    fdf::error("Failed to add composite Service: {}", composite_result);
    return composite_result.take_error();
  }
  remove_usb_service.cancel();
  outgoing_ = outgoing;

  std::vector offers = compat_server_.CreateOffers2();
  offers.push_back(fdf::MakeOffer2<fuchsia_hardware_usb::UsbService>(name_));
  offers.push_back(fdf::MakeOffer2<fuchsia_hardware_usb_composite::Service>(name_));

  fuchsia_driver_framework::NodeAddArgs args{{
      .name = name_,
      .offers2 = std::move(offers),
      .properties2 = std::move(properties),
  }};

  auto [controller_client_end, controller_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  fidl::Result add_child_result =
      fidl::Call(parent)->AddChild({std::move(args), std::move(controller_server_end), {}});
  if (add_child_result.is_error()) {
    fdf::error("Failed to add child {}: {}", name_,
               add_child_result.error_value().FormatDescription());
    return zx::error(add_child_result.error_value().is_framework_error()
                         ? add_child_result.error_value().framework_error().status()
                         : ZX_ERR_INTERNAL);
  }

  return zx::ok(std::move(controller_client_end));
}

zx_status_t UsbInterface::SetController(
    fidl::ClientEnd<fuchsia_driver_framework::NodeController> controller) {
  controller_ = std::move(controller);
  controller_wait_.set_object(controller_.channel().get());
  controller_wait_.set_trigger(ZX_CHANNEL_PEER_CLOSED);
  if (zx_status_t status = controller_wait_.Begin(dispatcher_); status != ZX_OK) {
    fdf::error("Failed to wait on node controller for {}: {}", name_, zx_status_get_string(status));
    // The destructor removes the node, since |controller_| is valid.
    return status;
  }
  if (removed_.load(std::memory_order_acquire)) {
    // AsyncRemove() was called before the controller was available.
    AsyncRemove();
  }
  return ZX_OK;
}

void UsbInterface::AsyncRemove() {
  removed_.store(true, std::memory_order_release);
  if (!controller_.is_valid()) {
    // SetController() will request the removal.
    return;
  }
  fidl::OneWayStatus result = fidl::WireCall(controller_)->Remove();
  if (!result.ok()) {
    fdf::warn("Failed to remove node {}: {}", name_, result.FormatDescription());
  }
}

void UsbInterface::OnControllerClosed(async_dispatcher_t* dispatcher, async::WaitBase* wait,
                                      zx_status_t status, const zx_packet_signal_t* signal) {
  if (status != ZX_OK) {
    // The wait was cancelled, e.g. because the dispatcher is shutting down.
    return;
  }
  OnNodeRemoved();
}

void UsbInterface::OnNodeRemoved() {
  node_removed_ = true;
  // This destroys |this|, so it must be the last thing done here. That is safe from within
  // OnControllerClosed() because |controller_wait_| is no longer pending when its handler runs.
  composite_->RemoveInterface(this);
}

void UsbInterface::ConnectToEndpoint(ConnectToEndpointRequest& request,
                                     ConnectToEndpointCompleter::Sync& completer) {
  if (zx_status_t status = CheckEndpointAccess(request.ep_addr()); status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  fidl::WireResult<fuchsia_hardware_usb::Usb::ConnectToEndpoint> result =
      usb_new_->ConnectToEndpoint(request.ep_addr(), std::move(request.ep()));
  if (!result.ok()) {
    fdf::error("Failed to call ConnectToEndpoint(): {}", result.FormatDescription());
    completer.Reply(fit::as_error(result.status()));
    return;
  }
  if (result->is_error()) {
    fdf::error("ConnectToEndpoint() error: {}", zx_status_get_string(result->error_value()));
    completer.Reply(fit::as_error(result->error_value()));
    return;
  }
  completer.Reply(fit::ok());
}

void UsbInterface::GetDescriptors(GetDescriptorsCompleter::Sync& completer) {
  std::vector<uint8_t> descriptors;
  bool too_large = false;
  {
    fbl::AutoLock lock(composite_->lock());
    if (descriptors_.size() > fuchsia_hardware_usb::kMaxDescriptorLen) {
      too_large = true;
    } else {
      descriptors.assign(descriptors_.begin(), descriptors_.end());
    }
  }
  if (too_large) {
    completer.Reply(fit::as_error(ZX_ERR_OUT_OF_RANGE));
    return;
  }
  completer.Reply(fit::ok(
      fuchsia_hardware_usb::UsbGetDescriptorsResponse{{.descriptors = std::move(descriptors)}}));
}

void UsbInterface::GetStringDescriptor(GetStringDescriptorRequest& request,
                                       GetStringDescriptorCompleter::Sync& completer) {
  if (removed_.load(std::memory_order_acquire)) {
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  if (request.desc_id() == 0) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  uint8_t buffer[fuchsia_hardware_usb::kMaxStringDescLen];
  uint16_t actual_lang_id = 0;
  size_t actual = 0;
  zx_status_t status = UsbGetStringDescriptor(request.desc_id(), request.lang_id(), &actual_lang_id,
                                              buffer, sizeof(buffer), &actual);
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  if (actual > sizeof(buffer)) {
    completer.Reply(fit::as_error(ZX_ERR_INTERNAL));
    return;
  }
  completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetStringDescriptorResponse{{
      .descriptor = std::string(reinterpret_cast<const char*>(buffer), actual),
      .actual_lang_id = actual_lang_id,
  }}));
}

void UsbInterface::GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                                      GetMaxTransferSizeCompleter::Sync& completer) {
  if (zx_status_t status = CheckEndpointOrEp0Access(request.ep_address()); status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  const size_t size = usb_.GetMaxTransferSize(request.ep_address());
  if (size == 0) {
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetMaxTransferSizeResponse{{.size = size}}));
}

void UsbInterface::ClaimInterface(ClaimInterfaceRequest& request,
                                  ClaimInterfaceCompleter::Sync& completer) {
  zx::result<ValidatedClaim> validated = FindClaimableInterface(request.interface_number());
  if (validated.is_error()) {
    completer.Reply(fit::as_error(validated.error_value()));
    return;
  }
  zx_status_t status = composite_->ClaimInterface(request.interface_number(), this, validated->desc,
                                                  validated->length);
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  completer.Reply(fit::ok());
}

zx_status_t UsbInterface::Init(const void* descriptors, size_t desc_length,
                               uint8_t last_interface_id, uint8_t usb_class, uint8_t usb_subclass,
                               uint8_t usb_protocol) {
  fbl::AllocChecker ac;
  auto desc_bytes = new (&ac) uint8_t[desc_length];
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  if (desc_length > 0) {
    memcpy(desc_bytes, descriptors, desc_length);
  }
  descriptors_.reset(desc_bytes, desc_length);
  last_interface_id_.store(last_interface_id, std::memory_order_release);
  RecordOwnedEndpoints();
  usb_class_ = usb_class;
  usb_subclass_ = usb_subclass;
  usb_protocol_ = usb_protocol;

  return ZX_OK;
}

void UsbInterface::RecordOwnedEndpoints() {
  // Collect alt-0 interface IDs first so alternate settings for interfaces absent at alt 0 are
  // ignored, then publish monotonically via release atomics.
  std::array<uint64_t, 4> interfaces{};
  usb::UnownedInterfaceList alt0_list(descriptors_.data(), descriptors_.size(), /*skip_alt=*/true);
  for (const auto& intf : alt0_list) {
    const uint8_t id = intf.descriptor()->b_interface_number;
    interfaces[InterfaceWordIndex(id)] |= InterfaceBitMask(id);
  }
  uint32_t endpoints = 0;
  usb::UnownedInterfaceList intf_list(descriptors_.data(), descriptors_.size(), /*skip_alt=*/false);
  for (const auto& intf : intf_list) {
    const uint8_t id = intf.descriptor()->b_interface_number;
    if ((interfaces[InterfaceWordIndex(id)] & InterfaceBitMask(id)) == 0) {
      continue;
    }
    for (const auto& ep : intf.GetEndpointList()) {
      const uint8_t ep_addr = ep.descriptor()->b_endpoint_address;
      if (IsValidNonZeroEndpointAddress(ep_addr)) {
        endpoints |= uint32_t{1} << GetEndpointIndex(ep_addr);
      }
    }
  }
  for (size_t i = 0; i < owned_interfaces_.size(); ++i) {
    if (interfaces[i] != 0) {
      owned_interfaces_[i].fetch_or(interfaces[i], std::memory_order_release);
    }
  }
  if (endpoints != 0) {
    owned_endpoints_.fetch_or(endpoints, std::memory_order_release);
  }
}

zx_status_t UsbInterface::ConfigureEndpoints(uint8_t interface_id, uint8_t alt_setting) {
  if (zx_status_t status = CheckInterfaceAccess(interface_id); status != ZX_OK) {
    return status;
  }
  std::optional<usb::Endpoint> new_endpoints[USB_MAX_EPS];
  bool interface_endpoints[USB_MAX_EPS] = {};
  zx_status_t status = ZX_OK;

  // iterate through our descriptors to find which endpoints should be active
  usb::UnownedInterfaceList intf_list(reinterpret_cast<void*>(descriptors_.data()),
                                      descriptors_.size(), false);

  bool enable_endpoints = false;

  for (const auto& intf : intf_list) {
    if (!intf.descriptor()) {
      fdf::error("Malformed USB descriptor detected!");
      return ZX_ERR_INTERNAL;
    }
    if (intf.descriptor()->b_interface_number != interface_id) {
      continue;
    }
    enable_endpoints = (intf.descriptor()->b_alternate_setting == alt_setting);
    for (const auto& ep : intf.GetEndpointList()) {
      const uint8_t ep_addr = ep.descriptor()->b_endpoint_address;
      if (!IsValidNonZeroEndpointAddress(ep_addr)) {
        fdf::error("Invalid endpoint address 0x{:02x}", ep_addr);
        return ZX_ERR_INTERNAL;
      }
      auto ep_index = GetEndpointIndex(ep_addr);
      interface_endpoints[ep_index] = true;
      if (enable_endpoints) {
        new_endpoints[ep_index] = ep;
      }
    }
  }

  // update to new set of endpoints
  // FIXME - how do we recover if we fail half way through processing the endpoints?
  const uint8_t* const base = descriptors_.data();
  for (size_t i = 0; i < std::size(new_endpoints); i++) {
    if (interface_endpoints[i]) {
      const std::optional<size_t> old_offset = active_endpoints_[i];
      auto new_ep = new_endpoints[i];
      const std::optional<size_t> new_offset =
          new_ep.has_value()
              ? std::optional<size_t>(reinterpret_cast<const uint8_t*>(new_ep->descriptor()) - base)
              : std::nullopt;
      if (old_offset != new_offset) {
        if (old_offset.has_value()) {
          const auto* old_ep =
              reinterpret_cast<const usb_endpoint_descriptor_t*>(base + *old_offset);
          zx_status_t ret = usb_.EnableEndpoint(old_ep, nullptr, false);
          if (ret != ZX_OK) {
            fdf::error("EnableEndpoint failed: {}", zx_status_get_string(ret));
            status = ret;
          }
        }
        if (new_ep) {
          zx_status_t ret = usb_.EnableEndpoint(new_ep->descriptor(),
                                                new_ep->ss_companion().value_or(nullptr), true);
          if (ret != ZX_OK) {
            fdf::error("EnableEndpoint failed: {}", zx_status_get_string(ret));
            status = ret;
          }
        }
        active_endpoints_[i] = new_offset;
      }
    }
  }
  return status;
}

zx_status_t UsbInterface::ValidateControlRequest(uint8_t request_type, uint8_t request,
                                                 uint16_t value, uint16_t index) const {
  if (removed_.load(std::memory_order_acquire)) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  const uint8_t req_type = request_type & fdescriptor::kRequestTypeMask;
  if (req_type == fdescriptor::kRequestTypeMask) {
    return ZX_ERR_INVALID_ARGS;
  }
  const uint8_t recipient = request_type & fdescriptor::kRequestRecipientMask;
  switch (recipient) {
    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kDevice):
      if (request_type == kStandardDeviceOut) {
        return ZX_ERR_NOT_SUPPORTED;
      }
      if (request_type == kStandardDeviceIn) {
        const bool is_read_only_request =
            request == fdescriptor::StandardRequest::kGetStatus ||
            request == fdescriptor::StandardRequest::kGetDescriptor ||
            request == fdescriptor::StandardRequest::kGetConfiguration;
        if (!is_read_only_request) {
          return ZX_ERR_INVALID_ARGS;
        }
      }
      return ZX_OK;

    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kInterface):
      if (usb_request_type(request_type) == fdescriptor::RequestType::kStandard &&
          index > UINT8_MAX) {
        return ZX_ERR_INVALID_ARGS;
      }
      if (!IsOwnedInterface(static_cast<uint8_t>(index))) {
        return ZX_ERR_INVALID_ARGS;
      }
      // Block standard SET_INTERFACE regardless of direction bit (D7 is ignored when wLength == 0).
      if (usb_request_type(request_type) == fdescriptor::RequestType::kStandard &&
          request == fdescriptor::StandardRequest::kSetInterface) {
        return request_type == kStandardInterfaceOut ? ZX_ERR_NOT_SUPPORTED : ZX_ERR_INVALID_ARGS;
      }
      return ZX_OK;

    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kEndpoint): {
      const uint8_t ep_address = static_cast<uint8_t>(index);
      if (ep_address == 0) {
        if (index > UINT8_MAX) {
          return ZX_ERR_INVALID_ARGS;
        }
      } else if (!IsOwnedEndpoint(ep_address)) {
        return ZX_ERR_INVALID_ARGS;
      }
      if (usb_request_type(request_type) == fdescriptor::RequestType::kStandard) {
        if (index > UINT8_MAX) {
          return ZX_ERR_INVALID_ARGS;
        }
        if (request_type == kStandardEndpointIn) {
          if (request == fdescriptor::StandardRequest::kGetStatus) {
            return ZX_OK;
          }
          if (request == fdescriptor::StandardRequest::kSynchFrame && ep_address != 0) {
            return ZX_OK;
          }
          return ZX_ERR_INVALID_ARGS;
        }
        if (request_type == kStandardEndpointOut && ep_address != 0 &&
            (request == fdescriptor::StandardRequest::kClearFeature ||
             request == fdescriptor::StandardRequest::kSetFeature) &&
            value == fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt)) {
          return ZX_OK;
        }
        return ZX_ERR_INVALID_ARGS;
      }
      return ZX_OK;
    }

    default:
      return ZX_ERR_INVALID_ARGS;
  }
}

zx_status_t UsbInterface::UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value,
                                        uint16_t index, zx_time_t timeout,
                                        const uint8_t* write_buffer, size_t write_size) {
  if (removed_.load(std::memory_order_acquire)) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  if (!usb_request_is_out(request_type)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (zx_status_t status = ValidateControlRequest(request_type, request, value, index);
      status != ZX_OK) {
    return status;
  }
  return usb_.ControlOut(request_type, request, value, index, timeout, write_buffer, write_size);
}

zx_status_t UsbInterface::UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value,
                                       uint16_t index, zx_time_t timeout, uint8_t* out_read_buffer,
                                       size_t read_size, size_t* out_read_actual) {
  if (removed_.load(std::memory_order_acquire)) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  if (!usb_request_is_in(request_type)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (zx_status_t status = ValidateControlRequest(request_type, request, value, index);
      status != ZX_OK) {
    return status;
  }
  return usb_.ControlIn(request_type, request, value, index, timeout, out_read_buffer, read_size,
                        out_read_actual);
}

void UsbInterface::UsbRequestQueue(usb_request_t* usb_request,
                                   const usb_request_complete_callback_t* complete_cb) {
  if (usb_request == nullptr) {
    return;
  }
  if (usb_request->reset) {
    if (zx_status_t status = CheckEndpointOrEp0Access(usb_request->reset_address);
        status != ZX_OK) {
      usb_request_complete(usb_request, status, 0, complete_cb);
      return;
    }
  } else if (usb_request->header.ep_address == 0) {
    zx_status_t status =
        ValidateControlRequest(usb_request->setup.bm_request_type, usb_request->setup.b_request,
                               usb_request->setup.w_value, usb_request->setup.w_index);
    if (status == ZX_OK && usb_request->header.length != usb_request->setup.w_length) {
      status = ZX_ERR_INVALID_ARGS;
    }
    if (status != ZX_OK) {
      usb_request_complete(usb_request, status, 0, complete_cb);
      return;
    }
  } else if (zx_status_t status = CheckEndpointAccess(usb_request->header.ep_address);
             status != ZX_OK) {
    usb_request_complete(usb_request, status, 0, complete_cb);
    return;
  }
  usb_.RequestQueue(usb_request, complete_cb);
}

usb_speed_t UsbInterface::UsbGetSpeed() { return usb_.GetSpeed(); }

zx_status_t UsbInterface::UsbSetInterface(uint8_t interface_number, uint8_t alt_setting) {
  if (zx_status_t status = CheckInterfaceAccess(interface_number); status != ZX_OK) {
    return status;
  }
  return composite_->SetInterface(interface_number, alt_setting, this);
}

uint8_t UsbInterface::UsbGetConfiguration() { return usb_.GetConfiguration(); }

zx_status_t UsbInterface::UsbSetConfiguration(uint8_t configuration) {
  return ZX_ERR_NOT_SUPPORTED;
}

zx_status_t UsbInterface::UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                            const usb_ss_ep_comp_descriptor_t* ss_com_desc,
                                            bool enable) {
  return ZX_ERR_NOT_SUPPORTED;
}

zx_status_t UsbInterface::UsbResetEndpoint(uint8_t ep_address) {
  if (zx_status_t status = CheckEndpointOrEp0Access(ep_address); status != ZX_OK) {
    return status;
  }
  return usb_.ResetEndpoint(ep_address);
}

zx_status_t UsbInterface::UsbResetDevice() { return ZX_ERR_NOT_SUPPORTED; }

size_t UsbInterface::UsbGetMaxTransferSize(uint8_t ep_address) {
  if (CheckEndpointOrEp0Access(ep_address) != ZX_OK) {
    return 0;
  }
  return usb_.GetMaxTransferSize(ep_address);
}

uint32_t UsbInterface::UsbGetDeviceId() { return usb_.GetDeviceId(); }

void UsbInterface::UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) {
  return usb_.GetDeviceDescriptor(out_desc);
}

zx_status_t UsbInterface::UsbGetConfigurationDescriptorLength(uint8_t configuration,
                                                              size_t* out_length) {
  return usb_.GetConfigurationDescriptorLength(configuration, out_length);
}

zx_status_t UsbInterface::UsbGetConfigurationDescriptor(uint8_t configuration,
                                                        uint8_t* out_desc_buffer, size_t desc_size,
                                                        size_t* out_desc_actual) {
  return usb_.GetConfigurationDescriptor(configuration, out_desc_buffer, desc_size,
                                         out_desc_actual);
}

size_t UsbInterface::UsbGetDescriptorsLength() {
  fbl::AutoLock lock(composite_->lock());
  return descriptors_.size();
}

void UsbInterface::UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size,
                                     size_t* out_descs_actual) {
  fbl::AutoLock lock(composite_->lock());
  size_t length = descriptors_.size();
  if (length > descs_size) {
    length = descs_size;
  }
  if (length > 0) {
    memcpy(out_descs_buffer, descriptors_.data(), length);
  }
  *out_descs_actual = length;
}

size_t UsbInterface::UsbCompositeGetAdditionalDescriptorLength() {
  const uint8_t last_interface_id = last_interface_id_.load(std::memory_order_acquire);
  const std::span<const uint8_t> config_bytes = composite_->GetConfigurationDescriptorBytes();
  if (config_bytes.empty()) {
    return 0;
  }
  usb::UnownedInterfaceList intf_list(const_cast<uint8_t*>(config_bytes.data()),
                                      config_bytes.size(), true);
  for (const auto& intf : intf_list) {
    if (!intf.descriptor()) {
      fdf::error("Malformed USB descriptor detected!");
      return 0;
    }
    // We are only interested in descriptors past the last stored descriptor
    // for the current interface.
    if (intf.descriptor()->b_interface_number > last_interface_id) {
      const size_t offset =
          reinterpret_cast<const uint8_t*>(intf.descriptor()) - config_bytes.data();
      return config_bytes.size() - offset;
    }
  }
  return 0;
}

zx_status_t UsbInterface::UsbCompositeGetAdditionalDescriptorList(uint8_t* out_desc_list,
                                                                  size_t desc_count,
                                                                  size_t* out_desc_actual) {
  const uint8_t last_interface_id = last_interface_id_.load(std::memory_order_acquire);
  return composite_->GetAdditionalDescriptorList(last_interface_id, out_desc_list, desc_count,
                                                 out_desc_actual);
}

zx_status_t UsbInterface::UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id,
                                                 uint16_t* out_lang_id, uint8_t* out_string_buffer,
                                                 size_t string_size, size_t* out_string_actual) {
  return usb_.GetStringDescriptor(desc_id, lang_id, out_lang_id, out_string_buffer, string_size,
                                  out_string_actual);
}

zx_status_t UsbInterface::UsbCancelAll(uint8_t ep_address) {
  if (zx_status_t status = CheckEndpointAccess(ep_address); status != ZX_OK) {
    return status;
  }
  return usb_.CancelAll(ep_address);
}

uint64_t UsbInterface::UsbGetCurrentFrame() { return usb_.GetCurrentFrame(); }

size_t UsbInterface::UsbGetRequestSize() { return usb_.GetRequestSize(); }

zx::result<UsbInterface::ValidatedClaim> UsbInterface::FindClaimableInterface(
    uint8_t target_interface) const {
  if (removed_.load(std::memory_order_acquire)) {
    return zx::error(ZX_ERR_IO_NOT_PRESENT);
  }
  if (IsOwnedInterface(target_interface)) {
    return zx::error(ZX_ERR_ALREADY_BOUND);
  }

  const std::span<const uint8_t> config_bytes = composite_->GetConfigurationDescriptorBytes();
  if (config_bytes.empty()) {
    return zx::error(ZX_ERR_INTERNAL);
  }

  const uint8_t* config_end = config_bytes.data() + config_bytes.size();
  const usb_interface_descriptor_t* authentic_desc = nullptr;
  size_t authentic_len = 0;

  usb::UnownedInterfaceList intf_list(const_cast<uint8_t*>(config_bytes.data()),
                                      config_bytes.size(), /*skip_alt=*/true);
  for (const auto& intf : intf_list) {
    if (intf.descriptor()->b_interface_number == target_interface) {
      if (intf.association() != nullptr) {
        return zx::error(ZX_ERR_ALREADY_BOUND);
      }
      authentic_desc = intf.descriptor();
      authentic_len = intf.length(true);
      break;
    }
  }
  if (authentic_desc == nullptr) {
    fdf::warn("ClaimInterface rejected: interface {} not found in configuration descriptor",
              target_interface);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  const uint8_t* authentic_bytes = reinterpret_cast<const uint8_t*>(authentic_desc);
  const size_t remaining = static_cast<size_t>(config_end - authentic_bytes);
  if (authentic_len < sizeof(usb_interface_descriptor_t) || authentic_len > remaining) {
    fdf::warn("ClaimInterface rejected for interface {}: invalid authentic length {}",
              target_interface, authentic_len);
    return zx::error(ZX_ERR_INTERNAL);
  }

  return zx::ok(ValidatedClaim{.desc = authentic_desc, .length = authentic_len});
}

zx::result<UsbInterface::ValidatedClaim> UsbInterface::ValidateClaimedDescriptors(
    const usb_interface_descriptor_t* desc, uint32_t length) const {
  if (desc == nullptr || length < sizeof(usb_interface_descriptor_t)) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  const usb_interface_descriptor_t header = *desc;
  if (header.b_length < sizeof(usb_interface_descriptor_t) || header.b_length > length ||
      header.b_descriptor_type != fdescriptor::DescriptorType::kInterface ||
      header.b_alternate_setting != 0) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  zx::result<ValidatedClaim> authentic = FindClaimableInterface(header.b_interface_number);
  if (authentic.is_error()) {
    return authentic.take_error();
  }

  const uint8_t* authentic_bytes = reinterpret_cast<const uint8_t*>(authentic->desc);
  if (length != authentic->length) {
    fdf::warn("ClaimInterface rejected for interface {}: length {} does not match authentic {}",
              header.b_interface_number, length, authentic->length);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (memcmp(desc, authentic_bytes, length) != 0) {
    fdf::warn("ClaimInterface rejected for interface {}: descriptor bytes mismatch configuration",
              header.b_interface_number);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  return authentic;
}

UsbInterface::ActiveEndpointOffsetsArray UsbInterface::ActiveEndpointOffsets() const {
  return active_endpoints_;
}

zx::result<fbl::Array<uint8_t>> UsbInterface::AllocateClaimedDescriptorsBuffer(
    size_t copy_length) const {
  ZX_DEBUG_ASSERT(!removed_.load(std::memory_order_acquire));
  fbl::AllocChecker ac;
  const size_t new_length = descriptors_.size() + copy_length;
  auto* new_descriptors = new (&ac) uint8_t[new_length];
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  return zx::ok(fbl::Array<uint8_t>(new_descriptors, new_length));
}

void UsbInterface::CommitClaimedDescriptors(
    fbl::Array<uint8_t> new_descriptors, const usb_interface_descriptor_t* desc, size_t copy_length,
    const ActiveEndpointOffsetsArray& active_endpoint_offsets) {
  const size_t old_length = descriptors_.size();
  ZX_DEBUG_ASSERT(new_descriptors.size() == old_length + copy_length);

  uint8_t* new_base = new_descriptors.data();
  const uint8_t* old_base = descriptors_.data();
  if (old_length > 0) {
    memcpy(new_base, old_base, old_length);
  }
  if (copy_length > 0) {
    memcpy(new_base + old_length, desc, copy_length);
  }

  descriptors_ = std::move(new_descriptors);
  if (desc->b_interface_number > last_interface_id_.load(std::memory_order_relaxed)) {
    last_interface_id_.store(desc->b_interface_number, std::memory_order_release);
  }

  for (size_t i = 0; i < active_endpoint_offsets.size(); ++i) {
    const std::optional<size_t> offset = active_endpoint_offsets[i];
    if (offset.has_value() && copy_length >= sizeof(usb_endpoint_descriptor_t) &&
        *offset <= copy_length - sizeof(usb_endpoint_descriptor_t)) {
      active_endpoints_[i] = old_length + *offset;
    }
  }
  RecordOwnedEndpoints();
}

zx_status_t UsbInterface::UsbCompositeClaimInterface(const usb_interface_descriptor_t* desc,
                                                     uint32_t length) {
  zx::result<ValidatedClaim> validated = ValidateClaimedDescriptors(desc, length);
  if (validated.is_error()) {
    return validated.error_value();
  }
  return composite_->ClaimInterface(validated->desc->b_interface_number, this, validated->desc,
                                    validated->length);
}

bool UsbInterface::IsOwnedInterface(uint8_t interface_id) const {
  return (owned_interfaces_[InterfaceWordIndex(interface_id)].load(std::memory_order_acquire) &
          InterfaceBitMask(interface_id)) != 0;
}

bool UsbInterface::IsOwnedEndpoint(uint8_t ep_address) const {
  return IsValidNonZeroEndpointAddress(ep_address) &&
         (owned_endpoints_.load(std::memory_order_acquire) &
          (uint32_t{1} << GetEndpointIndex(ep_address))) != 0;
}

zx_status_t UsbInterface::CheckInterfaceAccess(uint8_t interface_id) const {
  if (removed_.load(std::memory_order_acquire)) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return IsOwnedInterface(interface_id) ? ZX_OK : ZX_ERR_INVALID_ARGS;
}

zx_status_t UsbInterface::CheckEndpointAccess(uint8_t ep_address) const {
  if (removed_.load(std::memory_order_acquire)) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return IsOwnedEndpoint(ep_address) ? ZX_OK : ZX_ERR_INVALID_ARGS;
}

zx_status_t UsbInterface::CheckEndpointOrEp0Access(uint8_t ep_address) const {
  if (removed_.load(std::memory_order_acquire)) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return (ep_address == 0 || IsOwnedEndpoint(ep_address)) ? ZX_OK : ZX_ERR_INVALID_ARGS;
}

bool UsbInterface::ContainsInterface(uint8_t interface_id) const {
  return CheckInterfaceAccess(interface_id) == ZX_OK;
}

std::bitset<UINT8_MAX + 1> UsbInterface::OwnedInterfaces() const {
  if (removed_.load(std::memory_order_acquire)) {
    return {};
  }
  std::bitset<UINT8_MAX + 1> result;
  for (size_t word = 0; word < owned_interfaces_.size(); ++word) {
    uint64_t mask = owned_interfaces_[word].load(std::memory_order_acquire);
    while (mask != 0) {
      const unsigned bit = static_cast<unsigned>(std::countr_zero(mask));
      result.set((word * 64) + bit);
      mask &= mask - 1;
    }
  }
  return result;
}

bool UsbInterface::ContainsEndpoint(uint8_t ep_address) const {
  return CheckEndpointAccess(ep_address) == ZX_OK;
}

zx_status_t UsbInterface::SetAltSetting(uint8_t interface_id, uint8_t alt_setting) {
  zx_status_t status = ConfigureEndpoints(interface_id, alt_setting);
  if (status != ZX_OK) {
    return status;
  }

  return usb_.ControlOut(kStandardInterfaceOut,
                         fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
                         alt_setting, interface_id, ZX_TIME_INFINITE, nullptr, 0);
}

}  // namespace usb_composite
