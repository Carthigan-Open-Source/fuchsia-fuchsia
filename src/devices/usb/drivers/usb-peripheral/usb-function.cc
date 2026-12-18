// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-peripheral/usb-function.h"

#include <endian.h>
#include <fidl/fuchsia.driver.framework/cpp/natural_types.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/trace/event.h>

#include <cstring>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <fbl/alloc_checker.h>

#include "src/devices/usb/drivers/usb-peripheral/usb-peripheral.h"

namespace usb_peripheral {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace ffunction = fuchsia_hardware_usb_function;

void UsbFunction::AddChild(
    fidl::Client<fuchsia_driver_framework::Node>& parent,
    const std::shared_ptr<fdf::OutgoingDirectory>& outgoing,
    const std::optional<fuchsia_boot_metadata::MacAddressMetadata>& mac_address_metadata,
    const std::optional<fuchsia_boot_metadata::SerialNumberMetadata>& serial_number_metadata,
    fit::callback<void(zx::result<>)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);
  outgoing_ = outgoing;
  inspect_.Init(peripheral_->inspect_node(), name_, static_cast<uint8_t>(index_));
  if (child_.is_valid() || add_child_in_progress_) {
    callback(zx::error(ZX_ERR_ALREADY_BOUND));
    return;
  }

  {
    auto& compat_server = compat_server_.emplace();
    compat_server.Initialize(name_);
    if (zx_status_t status = compat_server.Serve(dispatcher_, outgoing.get()); status != ZX_OK) {
      fdf::error("Failed to serve compat server: {}", zx_status_get_string(status));
      compat_server_.reset();
      callback(zx::error(status));
      return;
    }
  }

  if (mac_address_metadata.has_value()) {
    auto& mac_address_metadata_server = mac_address_metadata_server_.emplace(name_);
    if (zx::result result =
            mac_address_metadata_server.Serve(*outgoing, dispatcher_, *mac_address_metadata);
        result.is_error()) {
      fdf::error("Failed to serve mac address metadata: {}", result);
      mac_address_metadata_server_.reset();
      callback(result.take_error());
      return;
    }
  }

  if (serial_number_metadata.has_value()) {
    auto& serial_number_metadata_server = serial_number_metadata_server_.emplace(name_);
    if (zx::result result =
            serial_number_metadata_server.Serve(*outgoing, dispatcher_, *serial_number_metadata);
        result.is_error()) {
      fdf::error("Failed to serve serial number metadata: {}", result);
      serial_number_metadata_server_.reset();
      callback(result.take_error());
      return;
    }
  }

  bindings_.set_empty_set_handler([weak_this = weak_from_this()]() {
    std::shared_ptr self = weak_this.lock();
    if (!self) {
      return;
    }
    // We need to release all allocated resources when our channel is closed.
    // Which also means that we need to close our connection with the function
    // interface to make sure that resources are not used after they've been
    // released.
    self->CloseFunctionInterface(/*intentional=*/false);
    if (self->alloc_in_progress_) {
      self->alloc_in_progress_ = false;
      ++self->alloc_generation_;
    }
    self->peripheral_->ReleaseResources(self->index_);
  });

  zx::result result = outgoing->AddService<ffunction::UsbFunctionService>(
      ffunction::UsbFunctionService::InstanceHandler({
          .device = bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure),
      }),
      name_);
  if (result.is_error()) {
    fdf::error("Failed to add usb-function service: {}", result);
    callback(result.take_error());
    return;
  }
  usb_function_service_added_ = true;

  auto& desc = GetFunctionDescriptor();

  std::vector props = {
      fdf::MakeProperty2(bind_fuchsia::PROTOCOL, bind_fuchsia_usb::BIND_PROTOCOL_FUNCTION),
      fdf::MakeProperty2(bind_fuchsia_usb::CLASS, static_cast<uint32_t>(desc.interface_class)),
      fdf::MakeProperty2(bind_fuchsia_usb::SUBCLASS,
                         static_cast<uint32_t>(desc.interface_subclass)),
      fdf::MakeProperty2(bind_fuchsia_usb::PROTOCOL,
                         static_cast<uint32_t>(desc.interface_protocol)),
      fdf::MakeProperty2(bind_fuchsia_usb::VID,
                         static_cast<uint32_t>(peripheral_->device_desc().id_vendor)),
      fdf::MakeProperty2(bind_fuchsia_usb::PID,
                         static_cast<uint32_t>(peripheral_->device_desc().id_product)),
  };

  std::vector offers = compat_server_->CreateOffers2();
  offers.push_back(fdf::MakeOffer2<ffunction::UsbFunctionService>(name_));
  if (mac_address_metadata_server_.has_value()) {
    if (std::optional offer = mac_address_metadata_server_->CreateOffer(); offer.has_value()) {
      offers.push_back(std::move(offer.value()));
    }
  }
  if (serial_number_metadata_server_.has_value()) {
    if (std::optional offer = serial_number_metadata_server_->CreateOffer(); offer.has_value()) {
      offers.push_back(std::move(offer.value()));
    }
  }

  auto bus_info = fuchsia_driver_framework::BusInfo{{
      .bus = fuchsia_driver_framework::BusType::kUsbPeripheral,
      .address =
          fuchsia_driver_framework::DeviceAddress::WithIntValue(static_cast<uint8_t>(index_)),
      .address_stability =
          fuchsia_driver_framework::DeviceAddressStability::kUnstableBetweenSoftwareUpdate,
  }};

  fuchsia_driver_framework::NodeAddArgs args{{
      .name = {std::string(name_)},
      .offers2 = std::move(offers),
      .bus_info = std::move(bus_info),
      .properties2 = std::move(props),
  }};

  auto [node_controller_client_end, node_controller_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();

  add_child_in_progress_ = true;
  parent->AddChild({std::move(args), std::move(node_controller_server_end), {}})
      .Then([weak_this = weak_from_this(),
             node_controller_client_end = std::move(node_controller_client_end),
             callback = std::move(callback)](
                fidl::Result<fuchsia_driver_framework::Node::AddChild>& add_child_result) mutable {
        std::shared_ptr self = weak_this.lock();
        if (!self) {
          if (add_child_result.is_ok()) {
            (void)fidl::WireCall(node_controller_client_end)->Remove();
          }
          callback(zx::error(ZX_ERR_CANCELED));
          return;
        }

        self->add_child_in_progress_ = false;
        if (add_child_result.is_error()) {
          fdf::error("Failed to add child: {}", add_child_result.error_value().FormatDescription());
          callback(zx::error(add_child_result.error_value().is_framework_error()
                                 ? add_child_result.error_value().framework_error().status()
                                 : ZX_ERR_INTERNAL));
          return;
        }

        self->child_.Bind(std::move(node_controller_client_end), self->dispatcher_,
                          std::make_unique<NodeControllerEventHandler>(self.get()));
        callback(zx::ok());
      });
}

UsbFunction::~UsbFunction() {
  remove_task_.Cancel();

  if (outgoing_ && !name_.empty()) {
    // We explicitly remove the child node and its associated services here to ensure
    // that they are scrubbed before the UsbFunction is destroyed. This prevents
    // resource name collisions if the driver re-initializes new functions without
    // a full driver restart (e.g. during a ClearFunctions/SetConfiguration cycle).
    // This also ensures teardown synchronization in the parent, keeping the system
    // clean by the time the parent's completion callbacks execute.
    fdf::debug("UsbFunction destructor: cleaning up child {}", name_);
    if (usb_function_service_added_) {
      if (zx::result result = outgoing_->RemoveService<ffunction::UsbFunctionService>(name_);
          result.is_error()) {
        fdf::warn("Failed to remove usb-function service for {}: {}", name_, result);
      }
    }
    if (mac_address_metadata_server_) {
      if (zx::result result = outgoing_->RemoveService(
              fuchsia_boot_metadata::MacAddressMetadata::kSerializableName, name_);
          result.is_error()) {
        fdf::warn("Failed to remove mac address metadata service for {}: {}", name_, result);
      }
    }
    if (serial_number_metadata_server_) {
      if (zx::result result = outgoing_->RemoveService(
              fuchsia_boot_metadata::SerialNumberMetadata::kSerializableName, name_);
          result.is_error()) {
        fdf::warn("Failed to remove serial number metadata service for {}: {}", name_, result);
      }
    }

    if (child_.is_valid()) {
      fidl::Status result = child_->Remove();
      if (!result.ok()) {
        fdf::error("Failed to send Remove request to child node {}: {}", name_,
                   result.FormatDescription());
      }
    }
  }
  function_intf_ = {};
  CompletePendingUnconfigures(ZX_OK);
}

void UsbFunction::ConnectToEndpoint(ConnectToEndpointRequest& request,
                                    ConnectToEndpointCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  if (!peripheral_->ValidateEndpoint(index_, request.ep_addr())) {
    completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    return;
  }
  auto async_completer = completer.ToAsync();
  peripheral_->ConnectToEndpoint(
      request.ep_addr(), std::move(request.ep()),
      [async_completer = std::move(async_completer)](zx_status_t status) mutable {
        if (status != ZX_OK) {
          async_completer.Reply(fit::as_error(status));
          return;
        }
        async_completer.Reply(fit::ok());
      });
}

void UsbFunction::DisconnectEndpoint(DisconnectEndpointRequest& request,
                                     DisconnectEndpointCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", request.endpoint_address());
  const uint8_t ep_address = request.endpoint_address();
  auto async_completer = completer.ToAsync();
  peripheral_->DisconnectFunctionEndpoint(
      index_, ep_address,
      [ep_address, async_completer = std::move(async_completer)](zx_status_t status) mutable {
        if (status != ZX_OK) {
          if (status != ZX_ERR_NOT_SUPPORTED && status != ZX_ERR_CANCELED &&
              status != ZX_ERR_NOT_FOUND && status != ZX_ERR_PEER_CLOSED) {
            fdf::error("Failed to disconnect endpoint 0x{:02x}: {}", ep_address,
                       zx_status_get_string(status));
          }
          async_completer.Reply(fit::as_error(status));
          return;
        }
        async_completer.Reply(fit::ok());
      });
}

void UsbFunction::AllocResources(AllocResourcesRequest& request,
                                 AllocResourcesCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  if (function_intf_.is_valid() || alloc_in_progress_) {
    fdf::error("AllocResources failed: {}",
               alloc_in_progress_ ? "allocation already in progress" : "already configured");
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }

  alloc_in_progress_ = true;
  const uint64_t alloc_gen = ++alloc_generation_;
  auto async_completer = completer.ToAsync();
  peripheral_->AllocResources(
      index_, request.interface_count(), std::move(request.endpoints()),
      std::move(request.strings()),
      [weak_this = weak_from_this(), alloc_gen, async_completer = std::move(async_completer)](
          zx::result<UsbPeripheral::ResourceAllocations> result) mutable {
        if (std::shared_ptr self = weak_this.lock(); self && self->alloc_generation_ == alloc_gen) {
          self->alloc_in_progress_ = false;
        }
        if (result.is_error()) {
          async_completer.Reply(fit::as_error(result.error_value()));
          return;
        }

        ffunction::UsbFunctionAllocResourcesResponse response;
        response.interface_nums(std::move(result->interface_nums));
        response.endpoint_addrs(std::move(result->endpoint_addrs));
        response.string_indices(std::move(result->string_indices));

        async_completer.Reply(fit::ok(std::move(response)));
      });
}

void UsbFunction::EndpointSetStall(EndpointSetStallRequest& request,
                                   EndpointSetStallCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", request.endpoint_address());
  if (!function_intf_.is_valid()) {
    fdf::error("EndpointSetStall failed: not configured");
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }
  const uint8_t ep_address = request.endpoint_address();
  if (!peripheral_->ValidateEndpoint(index_, ep_address)) {
    completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    return;
  }

  peripheral_->UsbDciEndpointSetStall(
      ep_address, [weak_this = weak_from_this(),
                   async_completer = completer.ToAsync()](zx_status_t status) mutable {
        std::shared_ptr self = weak_this.lock();
        if (!self) {
          fdf::warn("UsbFunction destroyed while EndpointSetStall was pending.");
          async_completer.Reply(fit::as_error(ZX_ERR_PEER_CLOSED));
          return;
        }
        if (status != ZX_OK) {
          async_completer.Reply(fit::as_error(status));
          return;
        }
        async_completer.Reply(fit::ok());
      });
}

void UsbFunction::EndpointClearStall(EndpointClearStallRequest& request,
                                     EndpointClearStallCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", request.endpoint_address());
  if (!function_intf_.is_valid()) {
    fdf::error("EndpointClearStall failed: not configured");
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }
  const uint8_t ep_address = request.endpoint_address();
  if (!peripheral_->ValidateEndpoint(index_, ep_address)) {
    completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    return;
  }

  peripheral_->UsbDciEndpointClearStall(
      ep_address, [weak_this = weak_from_this(), ep_address,
                   async_completer = completer.ToAsync()](zx_status_t status) mutable {
        std::shared_ptr self = weak_this.lock();
        if (!self) {
          fdf::warn("UsbFunction destroyed while EndpointClearStall was pending.");
          async_completer.Reply(fit::as_error(ZX_ERR_PEER_CLOSED));
          return;
        }
        if (status != ZX_OK) {
          fdf::error("EndpointClearStall(0x{:02x}) failed: {}", ep_address,
                     zx_status_get_string(status));
          async_completer.Reply(fit::as_error(status));
          return;
        }
        async_completer.Reply(fit::ok());
      });
}

void UsbFunction::ConfigureEndpoint(ConfigureEndpointRequest& request,
                                    ConfigureEndpointCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", request.endpoint_address());
  if (!function_intf_.is_valid()) {
    fdf::error("ConfigureEndpoint failed: not configured");
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }
  const auto& endpoint_configuration = request.endpoint_configuration();
  if (!endpoint_configuration.descriptor().has_value()) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  const uint8_t ep_address = request.endpoint_address();
  if (!peripheral_->ValidateEndpoint(index_, ep_address)) {
    completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    return;
  }

  fdescriptor::wire::UsbEndpointDescriptor fep_desc = {
      .b_endpoint_address = ep_address,
      .bm_attributes = endpoint_configuration.descriptor()->bm_attributes(),
      // TODO(https://fxbug.dev/497048374): FIDL types should use host
      // endianness.
      .w_max_packet_size = htole16(endpoint_configuration.descriptor()->w_max_packet_size()),
      .b_interval = endpoint_configuration.descriptor()->b_interval(),
  };
  fdescriptor::wire::UsbSsEpCompDescriptor fss_comp_desc = {};
  if (endpoint_configuration.super_speed_companion().has_value()) {
    fss_comp_desc = {
        .b_max_burst = endpoint_configuration.super_speed_companion()->b_max_burst(),
        .bm_attributes = endpoint_configuration.super_speed_companion()->bm_attributes(),
        // TODO(https://fxbug.dev/497048374): FIDL types should use host
        // endianness.
        .w_bytes_per_interval =
            htole16(endpoint_configuration.super_speed_companion()->w_bytes_per_interval()),
    };
  }
  peripheral_->UsbDciConfigureEndpoint(
      fep_desc, fss_comp_desc,
      [weak_this = weak_from_this(),
       async_completer = completer.ToAsync()](zx_status_t status) mutable {
        std::shared_ptr self = weak_this.lock();
        if (!self) {
          fdf::warn("UsbFunction destroyed while ConfigureEndpoint was pending.");
          async_completer.Reply(fit::as_error(ZX_ERR_PEER_CLOSED));
          return;
        }
        if (status != ZX_OK) {
          async_completer.Reply(fit::as_error(status));
          return;
        }
        async_completer.Reply(fit::ok());
      });
}

void UsbFunction::DisableEndpoint(DisableEndpointRequest& request,
                                  DisableEndpointCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", request.endpoint_address());
  const uint8_t ep_address = request.endpoint_address();
  // During peripheral teardown, CompleteFunctionsTeardown() stops the DCI controller and resets
  // endpoint_map_ entries before child function drivers finish their PrepareStop() callbacks.
  // Treat DisableEndpoint() as an idempotent success when teardown has already cleared the
  // endpoint mapping or function interface.
  if (peripheral_->IsPeripheralStopping() || state_ == FunctionState::kCleared) {
    if (!function_intf_.is_valid() || !peripheral_->ValidateEndpoint(index_, ep_address)) {
      peripheral_->dci_inspect().RecordEvent(
          std::format("endpoint 0x{:02x} already disabled", ep_address));
      completer.Reply(fit::ok());
      return;
    }
  }
  if (!function_intf_.is_valid()) {
    fdf::debug("DisableEndpoint called with invalid function interface");
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }
  if (!peripheral_->ValidateEndpoint(index_, ep_address)) {
    completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    return;
  }

  peripheral_->UsbDciDisableEndpoint(
      ep_address, [weak_this = weak_from_this(),
                   async_completer = completer.ToAsync()](zx_status_t status) mutable {
        std::shared_ptr self = weak_this.lock();
        if (!self) {
          fdf::warn("UsbFunction destroyed while DisableEndpoint was pending.");
          async_completer.Reply(fit::as_error(ZX_ERR_PEER_CLOSED));
          return;
        }
        if (status != ZX_OK) {
          async_completer.Reply(fit::as_error(status));
          return;
        }
        async_completer.Reply(fit::ok());
      });
}

void UsbFunction::Configure(ConfigureRequest& request, ConfigureCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  if (peripheral_->IsPeripheralStopping() || state_ == FunctionState::kCleared) {
    fdf::warn("Configure rejected: Peripheral is stopping or function is cleared.");
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }

  if (alloc_in_progress_) {
    fdf::error("Configure rejected: AllocResources is still in progress.");
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }

  if (function_intf_.is_valid()) {
    fdf::error("Function interface already bound");
    completer.Reply(fit::as_error(ZX_ERR_ALREADY_BOUND));
    return;
  }

  size_t length = request.configuration().size();
  fbl::AllocChecker ac;
  auto* descriptors = new (&ac) uint8_t[length];
  if (!ac.check()) {
    fdf::error("UsbFunction::Configure failed due to no memory.");
    completer.Reply(fit::as_error(ZX_ERR_NO_MEMORY));
    return;
  }

  memcpy(descriptors, request.configuration().data(), length);
  num_interfaces_ = 0;

  zx::result validate_result = peripheral_->ValidateFunction(index_, descriptors, length);
  if (validate_result.is_error()) {
    fdf::error("UsbFunctionInterfaceClient::ValidateFunction() failed: {}", validate_result);
    delete[] descriptors;
    completer.Reply(fit::as_error(validate_result.error_value()));
    return;
  }
  num_interfaces_ = validate_result.value();

  SetDescriptors(descriptors, length);
  const uint64_t bind_gen = ++bind_generation_;
  function_intf_.Bind(std::move(request.iface()), dispatcher_, &function_event_handler_);
  state_ = FunctionState::kBound;

  auto async_completer = completer.ToAsync();
  peripheral_->FunctionRegistered(
      [weak_this = weak_from_this(), bind_gen,
       async_completer = std::move(async_completer)](zx_status_t status) mutable {
        if (status != ZX_OK) {
          fdf::error("FunctionRegistered failed: {}", zx_status_get_string(status));
          if (std::shared_ptr self = weak_this.lock(); self && self->bind_generation_ == bind_gen) {
            ++self->bind_generation_;
            self->function_intf_ = {};
            self->ClearDescriptors();
            self->inspect_.UpdateConfiguration(0, false);
            self->CompletePendingUnconfigures(ZX_OK);
          }
          async_completer.Reply(fit::as_error(status));
          return;
        }
        async_completer.Reply(fit::ok());
      });
}

void UsbFunction::Deconfigure(DeconfigureCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (deconfigure_in_progress_) {
    completer.Reply(fit::as_error(ZX_ERR_UNAVAILABLE));
    return;
  }
  if (!function_intf_.is_valid()) {
    fdf::warn("Deconfigure called with no function interface bound");
    completer.Reply(fit::ok());
    return;
  }
  CloseFunctionInterface(/*intentional=*/true, completer.ToAsync());
}

void UsbFunction::FunctionEventHandler::on_fidl_error(fidl::UnbindInfo info) {
  if (info.status() != ZX_ERR_PEER_CLOSED && info.status() != ZX_OK &&
      info.status() != ZX_ERR_CANCELED) {
    fdf::error("Unexpected FIDL error on function interface: {}",
               zx_status_get_string(info.status()));
  }
  parent_->CloseFunctionInterface(/*intentional=*/false);
}

void UsbFunction::FunctionEventHandler::handle_unknown_event(
    fidl::UnknownEventMetadata<ffunction::UsbFunctionInterface> metadata) {
  fdf::error("Unknown event on function interface: {}", metadata.event_ordinal);
}

void UsbFunction::CompletePendingUnconfigures(zx_status_t status) {
  ++rpc_generation_;
  if (state_ == FunctionState::kUnconfiguring) {
    const zx_time_t start = std::exchange(unconfigure_start_time_, ZX_TIME_INFINITE_PAST);
    if (start != ZX_TIME_INFINITE_PAST) {
      zx::duration duration = zx::clock::get_boot() - zx::time_boot(start);
      last_unconfigure_duration_ns_ = duration.to_nsecs();
    }
    if (status != ZX_OK) {
      unconfigure_error_count_++;
    }
  }
  if (state_ != FunctionState::kCleared) {
    state_ =
        function_intf_.is_valid() ? FunctionState::kUnconfigured : FunctionState::kWaitingForBind;
  }
  fit::callback<void(zx_status_t)> canceled_active_configure =
      std::move(active_configure_completer_);
  auto completers = std::move(pending_unconfigure_completers_);
  auto pending_config = std::move(pending_configure_);
  pending_configure_.reset();

  if (canceled_active_configure) {
    canceled_active_configure(ZX_ERR_CANCELED);
  }

  for (auto& cb : completers) {
    if (cb) {
      cb(status);
    }
  }

  if (pending_config.has_value()) {
    if (status != ZX_OK) {
      pending_config->completer(status);
    } else if (!function_intf_.is_valid()) {
      pending_config->completer(ZX_ERR_BAD_STATE);
    } else {
      Configure(pending_config->speed, std::move(pending_config->completer));
    }
  }
}

void UsbFunction::CloseFunctionInterface(
    bool intentional, std::optional<DeconfigureCompleter::Async> deconfigure_completer) {
  if (!function_intf_.is_valid() && !active_configure_completer_ &&
      pending_unconfigure_completers_.empty() && !pending_configure_.has_value() &&
      (state_ == FunctionState::kWaitingForBind || state_ == FunctionState::kCleared)) {
    if (deconfigure_completer.has_value()) {
      deconfigure_completer->Reply(fit::ok());
    }
    return;
  }
  ++bind_generation_;
  function_intf_ = {};
  ClearDescriptors();
  inspect_.UpdateConfiguration(0, false);
  CompletePendingUnconfigures(ZX_OK);
  fit::callback<void()> on_complete;
  if (deconfigure_completer.has_value()) {
    deconfigure_in_progress_ = true;
    on_complete = [weak_this = weak_from_this(),
                   completer = std::move(*deconfigure_completer)] mutable {
      if (std::shared_ptr self = weak_this.lock()) {
        self->deconfigure_in_progress_ = false;
      }
      completer.Reply(fit::ok());
    };
  }
  peripheral_->FunctionUnregistered(index_, intentional, std::move(on_complete));
}

void UsbFunction::RequestRemoval() {
  if (!remove_task_.is_pending()) {
    remove_task_.Post(dispatcher_);
  }
}

void UsbFunction::HandleRemoval() {
  std::shared_ptr<UsbFunction> self = shared_from_this();
  if (state_ == FunctionState::kCleared) {
    return;
  }
  if (!child_.is_valid()) {
    // If there is no child, we're already effectively cleared. Since child_ is invalid,
    // active_functions_count_ was either never incremented or already decremented.
    state_ = FunctionState::kCleared;
    peripheral_->FunctionCleared(function_index(), config_generation());
    return;
  }

  fdf::debug("UsbFunction: Sending Remove() to node Controller for {}.", name_);
  fidl::Status result = child_->Remove();
  if (!result.ok()) {
    fdf::error("UsbFunction: Failed to send Remove request to child node {}: {}", name_,
               result.FormatDescription());
  }
}

void UsbFunction::OnNodeControllerUnbound(fidl::UnbindInfo info) {
  fdf::debug("UsbFunction: OnNodeControllerUnbound called for {}.", name_);
  if (info.is_peer_closed()) {
    fdf::info("UsbFunction: Node for {} unbound (peer closed).", name_);
  } else if (!info.is_user_initiated()) {
    fdf::error("UsbFunction: Node for {} unbound with error: {}", name_, info.FormatDescription());
  } else {
    fdf::info("UsbFunction: Node for {} unbound (user initiated).", name_);
  }
  child_ = {};
  CloseFunctionInterface(/*intentional=*/false);
  if (state_ != FunctionState::kCleared) {
    state_ = FunctionState::kCleared;
    peripheral_->DecrementActiveFunctions(config_generation());
    peripheral_->FunctionCleared(function_index(), config_generation());
  }
}

void UsbFunction::StartUnconfigure(fdescriptor::wire::UsbSpeed fspeed) {
  unconfigure_start_time_ = zx::clock::get_boot().get();
  state_ = FunctionState::kUnconfiguring;
  const uint64_t generation = ++rpc_generation_;
  fit::callback<void(zx_status_t)> canceled_active_configure =
      std::move(active_configure_completer_);
  function_intf_->SetConfigured(false, fspeed)
      .Then([this,
             generation](fidl::WireUnownedResult<ffunction::UsbFunctionInterface::SetConfigured>&
                             result) mutable {
        if (state_ != FunctionState::kUnconfiguring || rpc_generation_ != generation) {
          return;
        }
        zx_status_t status = ZX_OK;
        if (!result.ok()) {
          if (result.status() != ZX_ERR_CANCELED && result.status() != ZX_ERR_PEER_CLOSED) {
            fdf::error("UsbFunctionInterface.SetConfigured FIDL call failed: {}",
                       result.FormatDescription());
            status = result.status();
          }
        } else if (result->is_error()) {
          if (result->error_value() != ZX_ERR_BAD_STATE &&
              result->error_value() != ZX_ERR_NOT_CONNECTED &&
              result->error_value() != ZX_ERR_CANCELED) {
            fdf::error("UsbFunctionInterface.SetConfigured error: {}",
                       zx_status_get_string(result->error_value()));
            status = result->error_value();
          }
        }
        if (status == ZX_OK) {
          inspect_.UpdateConfiguration(configuration_ + 1, false);
        }
        CompletePendingUnconfigures(status);
      });
  if (canceled_active_configure) {
    canceled_active_configure(ZX_ERR_CANCELED);
  }
}

void UsbFunction::SendSetConfiguredTrue(fdescriptor::wire::UsbSpeed fspeed,
                                        fit::callback<void(zx_status_t)> completer) {
  if (!function_intf_.is_valid()) {
    fdf::error("Configure failed as the interface is invalid.");
    completer(ZX_ERR_BAD_STATE);
    return;
  }
  state_ = FunctionState::kConfiguring;
  const uint64_t generation = ++rpc_generation_;
  active_configure_completer_ = std::move(completer);
  function_intf_->SetConfigured(true, fspeed)
      .Then([this, generation, end_reason = peripheral_->ep0_session_end_reason()](
                fidl::WireUnownedResult<ffunction::UsbFunctionInterface::SetConfigured>&
                    result) mutable {
        if (state_ != FunctionState::kConfiguring || rpc_generation_ != generation) {
          return;
        }
        auto completer = std::move(active_configure_completer_);
        const bool intentional_teardown = peripheral_->IsIntentionalTeardownFor(*end_reason);
        if (!result.ok()) {
          const zx_status_t status = result.status();
          if ((status == ZX_ERR_CANCELED || status == ZX_ERR_PEER_CLOSED) && intentional_teardown) {
            fdf::debug("UsbFunctionInterface.SetConfigured canceled during intentional teardown");
          } else {
            fdf::error("UsbFunctionInterface.SetConfigured FIDL call failed: {}",
                       result.FormatDescription());
          }
          state_ = FunctionState::kUnconfigured;
          if (completer) {
            completer(status);
          }
          return;
        }
        if (result->is_error()) {
          const zx_status_t status = result->error_value();
          if (status == ZX_ERR_CANCELED && intentional_teardown) {
            fdf::debug("UsbFunctionInterface.SetConfigured canceled during intentional teardown");
          } else {
            fdf::error("UsbFunctionInterface.SetConfigured error: {}",
                       zx_status_get_string(status));
          }
          state_ = FunctionState::kUnconfigured;
          if (completer) {
            completer(status);
          }
          return;
        }
        state_ = FunctionState::kConfigured;
        inspect_.UpdateConfiguration(configuration_ + 1, true);
        if (completer) {
          completer(ZX_OK);
        }
      });
}

void UsbFunction::Configure(fdescriptor::UsbSpeed speed,
                            fit::callback<void(zx_status_t)> completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  if (peripheral_->IsIntentionalTeardown()) {
    fdf::debug("Configure rejected during intentional teardown");
    completer(ZX_ERR_NOT_SUPPORTED);
    return;
  }
  if (!function_intf_.is_valid()) {
    fdf::error("Configure failed as the interface is invalid.");
    completer(ZX_ERR_BAD_STATE);
    return;
  }

  switch (state_) {
    case FunctionState::kBound:
    case FunctionState::kUnconfigured:
      SendSetConfiguredTrue(speed, std::move(completer));
      return;
    case FunctionState::kConfiguring:
    case FunctionState::kConfigured:
      // From the USB 2.0 specification, section 9.1.1.5:
      //
      //    Before a USB device’s function may be used, the device must be
      //    configured. From the device’s perspective, configuration involves
      //    correctly processing a SetConfiguration() request with a non-zero
      //    configuration value. Configuring a device or changing an alternate
      //    setting causes all of the status and configuration values associated
      //    with endpoints in the affected interfaces to be set to their default
      //    values. This includes setting the data toggle of any endpoint using
      //    data toggles to the value DATA0.
      //
      // To reset endpoint state across all function drivers, unconfigure and
      // reconfigure the function before acknowledging the configuration change.
      fdf::info("Configure called twice with configured = true; reconfiguring function {}", index_);
      [[fallthrough]];
    case FunctionState::kUnconfiguring: {
      fit::callback<void(zx_status_t)> canceled_configure;
      if (pending_configure_.has_value()) {
        canceled_configure = std::move(pending_configure_->completer);
      }
      pending_configure_ = PendingConfigure{
          .speed = speed,
          .completer = std::move(completer),
      };
      if (state_ != FunctionState::kUnconfiguring) {
        StartUnconfigure(speed);
      }
      if (canceled_configure) {
        canceled_configure(ZX_ERR_CANCELED);
      }
      return;
    }
    case FunctionState::kWaitingForBind:
    case FunctionState::kCleared:
      completer(ZX_ERR_BAD_STATE);
      return;
  }
}

void UsbFunction::Unconfigure(fit::callback<void(zx_status_t)> completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  fit::callback<void(zx_status_t)> canceled_configure;
  if (pending_configure_.has_value()) {
    canceled_configure = std::move(pending_configure_->completer);
    pending_configure_.reset();
  }

  if (!function_intf_.is_valid()) {
    CompletePendingUnconfigures(ZX_OK);
    if (canceled_configure) {
      canceled_configure(ZX_ERR_CANCELED);
    }
    completer(ZX_OK);
    return;
  }

  switch (state_) {
    case FunctionState::kWaitingForBind:
    case FunctionState::kUnconfigured:
    case FunctionState::kCleared:
      if (canceled_configure) {
        canceled_configure(ZX_ERR_CANCELED);
      }
      completer(ZX_OK);
      return;
    case FunctionState::kBound:
    case FunctionState::kConfiguring:
    case FunctionState::kConfigured:
      pending_unconfigure_completers_.push_back(std::move(completer));
      StartUnconfigure(fdescriptor::wire::UsbSpeed::kUndefined);
      if (canceled_configure) {
        canceled_configure(ZX_ERR_CANCELED);
      }
      return;
    case FunctionState::kUnconfiguring:
      pending_unconfigure_completers_.push_back(std::move(completer));
      if (canceled_configure) {
        canceled_configure(ZX_ERR_CANCELED);
      }
      return;
  }
}

void UsbFunction::SetInterface(uint8_t interface, uint8_t alt_setting,
                               fit::callback<void(zx_status_t)> completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  if (!function_intf_.is_valid()) {
    fdf::error("SetInterface failed as the interface is invalid.");
    completer(ZX_ERR_BAD_STATE);
    return;
  }

  function_intf_->SetInterface(interface, alt_setting)
      .Then([this, end_reason = peripheral_->ep0_session_end_reason(),
             completer = std::move(completer)](
                fidl::WireUnownedResult<ffunction::UsbFunctionInterface::SetInterface>&
                    result) mutable {
        const bool intentional_teardown = peripheral_->IsIntentionalTeardownFor(*end_reason);
        if (!result.ok()) {
          if ((result.status() == ZX_ERR_CANCELED || result.status() == ZX_ERR_PEER_CLOSED) &&
              intentional_teardown) {
            fdf::debug("UsbFunctionInterface.SetInterface canceled during intentional teardown: {}",
                       result.status_string());
          } else {
            fdf::error("UsbFunctionInterface.SetInterface FIDL call failed: {}",
                       result.FormatDescription());
          }
          completer(result.status());
          return;
        }
        if (result->is_error()) {
          const zx_status_t status = result->error_value();
          if (status == ZX_ERR_CANCELED && intentional_teardown) {
            fdf::debug("UsbFunctionInterface.SetInterface canceled during intentional teardown");
          } else {
            fdf::error("UsbFunctionInterface.SetInterface error: {}", zx_status_get_string(status));
          }
          completer(status);
          return;
        }
        completer(ZX_OK);
      });
}

void UsbFunction::Control(const fdescriptor::wire::UsbSetup& setup,
                          std::span<const uint8_t> write_buffer,
                          fit::callback<void(ControlResult)> completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  if (!function_intf_.is_valid()) {
    fdf::error("Control failed as the interface is invalid.");
    completer({.result = zx::error(ZX_ERR_BAD_STATE)});
    return;
  }

  fidl::Arena arena;
  fidl::VectorView<uint8_t> write_data(arena, write_buffer.size());
  if (!write_buffer.empty()) {
    std::memcpy(write_data.data(), write_buffer.data(), write_buffer.size());
  }
  size_t expected_read_size = le16toh(setup.w_length);

  function_intf_->Control(setup, write_data)
      .Then([this, setup, expected_read_size, end_reason = peripheral_->ep0_session_end_reason(),
             completer = std::move(completer)](
                fidl::WireUnownedResult<ffunction::UsbFunctionInterface::Control>& result) mutable {
        const bool intentional_teardown = peripheral_->IsIntentionalTeardownFor(*end_reason);
        if (!result.ok()) {
          if ((result.status() == ZX_ERR_CANCELED || result.status() == ZX_ERR_PEER_CLOSED) &&
              intentional_teardown) {
            fdf::debug("UsbFunctionInterface.Control canceled during intentional teardown: {}",
                       result.status_string());
          } else {
            fdf::error(
                "UsbFunctionInterface.Control([type=0x{:02x} req=0x{:02x} val=0x{:04x} "
                "idx=0x{:04x} len={}]) FIDL call failed: {}",
                setup.bm_request_type, setup.b_request, le16toh(setup.w_value),
                le16toh(setup.w_index), le16toh(setup.w_length), result.FormatDescription());
          }
          zx_status_t status = result.status();
          if (result.is_peer_closed() && status == ZX_ERR_NOT_SUPPORTED) {
            status = ZX_ERR_PEER_CLOSED;
          }
          completer({
              .result = zx::error(status),
              .transport_error = result.reason() != fidl::Reason::kUnknownMethod,
          });
          return;
        }
        if (result->is_error()) {
          const zx_status_t status = result->error_value();
          if (status == ZX_ERR_CANCELED && intentional_teardown) {
            fdf::debug("UsbFunctionInterface.Control canceled during intentional teardown");
          } else if (status == ZX_ERR_NOT_SUPPORTED) {
            fdf::debug("UsbFunctionInterface.Control not supported: {}",
                       zx_status_get_string(status));
          } else {
            fdf::error(
                "UsbFunctionInterface.Control([type=0x{:02x} req=0x{:02x} val=0x{:04x} "
                "idx=0x{:04x} len={}]) error: {}",
                setup.bm_request_type, setup.b_request, le16toh(setup.w_value),
                le16toh(setup.w_index), le16toh(setup.w_length), zx_status_get_string(status));
          }
          completer({.result = zx::error(status)});
          return;
        }

        ffunction::wire::UsbFunctionInterfaceControlResponse* response = result->value();
        size_t actual_read = response->read.size();
        if (actual_read > expected_read_size) {
          fdf::error("Control read too much data: {} > {}", actual_read, expected_read_size);
          completer({.result = zx::error(ZX_ERR_BUFFER_TOO_SMALL)});
          return;
        }

        std::vector<uint8_t> read_data_vec(response->read.begin(), response->read.end());
        completer({.result = zx::ok(std::move(read_data_vec))});
      });
}

void UsbFunction::SetDescriptors(uint8_t* descriptors, size_t length) {
  descriptors_.reset(descriptors, length);
  inspect_.SetDescriptors(
      std::vector<uint8_t>(descriptors_.data(), descriptors_.data() + descriptors_.size()));
}

void UsbFunction::ClearDescriptors() {
  descriptors_.reset();
  num_interfaces_ = 0;
  inspect_.SetDescriptors({});
}

std::optional<std::vector<uint8_t>> UsbFunction::GetEndpointsForInterface(
    uint8_t interface_num, uint8_t alt_setting) const {
  if (descriptors_.size() < sizeof(usb_descriptor_header_t)) {
    return std::nullopt;
  }
  std::vector<uint8_t> endpoints;

  const uint8_t* ptr = descriptors_.data();
  const uint8_t* end = ptr + descriptors_.size();

  std::optional<uint8_t> cur_interface;
  std::optional<uint8_t> cur_alt;

  while (ptr + sizeof(usb_descriptor_header_t) <= end) {
    usb_descriptor_header_t header{};
    std::memcpy(&header, ptr, sizeof(header));
    if (header.b_length < sizeof(usb_descriptor_header_t) || ptr + header.b_length > end) {
      break;
    }
    if (header.b_descriptor_type == fdescriptor::DescriptorType::kInterface) {
      if (header.b_length >= sizeof(usb_interface_info_descriptor_t)) {
        usb_interface_info_descriptor_t desc{};
        std::memcpy(&desc, ptr, sizeof(desc));
        cur_interface = desc.b_interface_number;
        cur_alt = desc.b_alternate_setting;
      } else {
        cur_interface.reset();
        cur_alt.reset();
      }
    } else if (header.b_descriptor_type == fdescriptor::DescriptorType::kEndpoint &&
               cur_interface == interface_num && cur_alt == alt_setting &&
               header.b_length >= sizeof(usb_endpoint_info_descriptor_t)) {
      usb_endpoint_info_descriptor_t desc{};
      std::memcpy(&desc, ptr, sizeof(desc));
      endpoints.push_back(desc.b_endpoint_address);
    }
    ptr += header.b_length;
  }

  return endpoints;
}

}  // namespace usb_peripheral
