// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-peripheral/usb-peripheral.h"

#include <assert.h>
#include <lib/async/cpp/task.h>
#include <lib/async/default.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/metadata/cpp/metadata.h>
#include <lib/fdf/dispatcher.h>
#include <lib/stdcompat/span.h>
#include <lib/trace/event.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <threads.h>
#include <zircon/errors.h>
#include <zircon/listnode.h>
#include <zircon/types.h>

#include <algorithm>
#include <memory>
#include <sstream>
#include <string>
#include <vector>

#include <fbl/auto_lock.h>
#include <usb/cdc.h>
#include <usb/descriptors.h>
#include <usb/peripheral.h>
#include <usb/usb.h>

#include "src/devices/usb/drivers/usb-peripheral/config-parser.h"
#include "src/devices/usb/drivers/usb-peripheral/usb-function.h"

namespace usb_peripheral {

namespace fdci = fuchsia_hardware_usb_dci;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace ffunction = fuchsia_hardware_usb_function;
namespace fperipheral = fuchsia_hardware_usb_peripheral;

}  // namespace usb_peripheral

namespace fendpoint = fuchsia_hardware_usb_endpoint;

namespace std {

template <>
struct formatter<fendpoint::wire::EndpointInfo> : formatter<string_view> {
  auto format(const fendpoint::wire::EndpointInfo& info, format_context& ctx) const {
    string_view name = "unknown";
    switch (info.Which()) {
      case fendpoint::wire::EndpointInfo::Tag::kBulk:
        name = "bulk";
        break;
      case fendpoint::wire::EndpointInfo::Tag::kControl:
        name = "control";
        break;
      case fendpoint::wire::EndpointInfo::Tag::kIsochronous:
        name = "isochronous";
        break;
      case fendpoint::wire::EndpointInfo::Tag::kInterrupt:
        name = "interrupt";
        break;
      default:
        break;
    }
    return formatter<string_view>::format(name, ctx);
  }
};

}  // namespace std

namespace usb_peripheral {

UsbPeripheral::~UsbPeripheral() {
  intf_srv_.Stop();
  bindings_.RemoveAll();
  CompleteStart(zx::error(ZX_ERR_CANCELED));
  CompleteStop(zx::ok());
}

void UsbPeripheral::CompleteStart(zx::result<> status) {
  if (auto completer = std::exchange(start_completer_, std::nullopt)) {
    (*completer)(status);
  }
}

void UsbPeripheral::CompleteStop(zx::result<> status) {
  if (auto completer = std::exchange(stop_completer_, std::nullopt)) {
    (*completer)(status);
  }
}

bool UsbPeripheral::OnDispatcher() const {
  fdf_dispatcher_t* current = fdf_dispatcher_get_current_dispatcher();
  return (current && fdf_dispatcher_get_async_dispatcher(current) == dispatcher()) ||
         (!current && async_get_default_dispatcher() == dispatcher());
}

void UsbPeripheral::RunOnDispatcher(fit::closure task) {
  if (OnDispatcher()) {
    task();
  } else {
    async::PostTask(dispatcher(), std::move(task));
  }
}

bool UsbPeripheral::IsPeripheralStopping() const {
  fbl::AutoLock lock(&lock_);
  return IsStoppingOrClearingLocked();
}

void UsbPeripheral::UsbDciCancelAll(uint8_t ep_address, fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->CancelAll(ep_address)
      .Then([this, ep_address, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::CancelAll>&
                    result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("CancelAll failed (framework): {}", result.status_string());
          }
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          zx_status_t status = result->error_value();
          fdf::error("CancelAll failed (DCI error): {}", zx_status_get_string(status));
          if (callback) {
            callback(status);
          }
          return;
        }
        dci_inspect_.RecordEvent(
            std::format("endpoint 0x{:02x} cancelled all requests", ep_address));
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::UsbDciEndpointSetStall(uint8_t ep_address,
                                           fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  uint64_t seq = 0;
  if (ep_index.has_value()) {
    fbl::AutoLock _(&lock_);
    seq = ++ep_stall_next_seq_[*ep_index];
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->EndpointSetStall(ep_address)
      .Then([this, ep_address, ep_index, seq, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::EndpointSetStall>&
                    result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("Failed to send EndpointSetStall(0x{:02x}) request: {}", ep_address,
                       result.status_string());
          }
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          fdf::error("EndpointSetStall(0x{:02x}) failed: {}", ep_address,
                     zx_status_get_string(result->error_value()));
          if (callback) {
            callback(result->error_value());
          }
          return;
        }
        {
          fbl::AutoLock _(&lock_);
          if (!IsStoppingOrClearingLocked() && !unconfiguring_functions_ && ep_index.has_value() &&
              *ep_index != 0 && *ep_index != 16 && endpoint_map_[*ep_index].has_value() &&
              seq > ep_stall_clear_seq_[*ep_index]) {
            stalled_eps_.insert(ep_address);
            if (seq > ep_stall_set_seq_[*ep_index]) {
              ep_stall_set_seq_[*ep_index] = seq;
            }
          }
        }
        dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} stalled", ep_address));
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::UsbDciEndpointClearStall(uint8_t ep_address,
                                             fit::callback<void(zx_status_t)> callback) {
  UsbDciEndpointClearStallInternal(ep_address, /*record_inspect_event=*/true, std::move(callback));
}

void UsbPeripheral::UsbDciEndpointClearStallInternal(uint8_t ep_address, bool record_inspect_event,
                                                     fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  uint64_t seq = 0;
  if (ep_index.has_value()) {
    fbl::AutoLock _(&lock_);
    seq = ++ep_stall_next_seq_[*ep_index];
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->EndpointClearStall(ep_address)
      .Then([this, ep_address, ep_index, seq, record_inspect_event, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::EndpointClearStall>&
                    result) mutable {
        if (!result.ok()) {
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          if (result->error_value() != ZX_ERR_NOT_SUPPORTED) {
            if (callback) {
              callback(result->error_value());
            }
            return;
          }
          // Some DCI drivers (such as dwc2) do not implement EndpointClearStall and return
          // ZX_ERR_NOT_SUPPORTED. Treat that as non-fatal so CLEAR_FEATURE(ENDPOINT_HALT)
          // and function stall clearing still clear tracked stall state.
          fdf::debug(
              "EndpointClearStall(0x{:02x}) returned ZX_ERR_NOT_SUPPORTED; clearing tracked stall",
              ep_address);
        }
        {
          fbl::AutoLock _(&lock_);
          CompleteAsyncClearStallLocked(ep_address, ep_index, seq);
        }
        if (record_inspect_event) {
          dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} stall cleared", ep_address));
        }
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::UsbDciDisableEndpoint(uint8_t ep_address,
                                          fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  uint64_t seq = 0;
  if (ep_index.has_value()) {
    fbl::AutoLock _(&lock_);
    seq = ++ep_stall_next_seq_[*ep_index];
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->DisableEndpoint(ep_address)
      .Then([this, ep_address, ep_index, seq, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::DisableEndpoint>&
                    result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("Failed to send DisableEndpoint(0x{:02x}) request: {}", ep_address,
                       result.status_string());
          }
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          // When the USB peripheral is disconnected or the DCI controller transitions
          // to an unpowered/stopped state, hardware endpoints are no longer present,
          // and the DCI driver returns ZX_ERR_IO_NOT_PRESENT. Because the endpoint
          // is already inactive/inaccessible in hardware, treating this as a success (ZX_OK)
          // allows teardown and disconnect cleanups to complete cleanly without logging
          // spurious errors, while recording the inspect event.
          if (result->error_value() != ZX_ERR_IO_NOT_PRESENT) {
            fdf::error("Failed to disable endpoint 0x{:02x}: {}", ep_address,
                       zx_status_get_string(result->error_value()));
            if (callback) {
              callback(result->error_value());
            }
            return;
          }
        }
        {
          fbl::AutoLock _(&lock_);
          CompleteAsyncClearStallLocked(ep_address, ep_index, seq);
        }
        dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} disabled", ep_address));
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::ClearEndpointStalls(std::vector<uint8_t> eps_to_clear,
                                        std::set<uint8_t> previously_stalled_eps,
                                        fit::callback<void()> on_complete) {
  if (eps_to_clear.empty()) {
    if (on_complete) {
      on_complete();
    }
    return;
  }
  struct ClearState {
    size_t remaining;
    fit::callback<void()> on_complete;
  };
  auto state = std::make_shared<ClearState>(ClearState{
      .remaining = eps_to_clear.size(),
      .on_complete = std::move(on_complete),
  });
  for (uint8_t ep_addr : eps_to_clear) {
    bool was_stalled = previously_stalled_eps.contains(ep_addr);
    UsbDciEndpointClearStallInternal(ep_addr, /*record_inspect_event=*/was_stalled,
                                     [state](zx_status_t) {
                                       if (--state->remaining == 0 && state->on_complete) {
                                         state->on_complete();
                                       }
                                     });
  }
}

void UsbPeripheral::ConnectToEndpoint(uint8_t ep_address, fidl::ServerEnd<fendpoint::Endpoint> ep,
                                      fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);

  if (!dci_.is_valid()) {
    callback(ZX_ERR_BAD_STATE);
    return;
  }
  dci_->ConnectToEndpoint(ep_address, std::move(ep))
      .Then([callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::ConnectToEndpoint>&
                    result) mutable {
        if (!result.ok()) {
          callback(ZX_ERR_INTERNAL);  // framework error.
          return;
        }
        if (result->is_error()) {
          callback(result->error_value());
          return;
        }
        callback(ZX_OK);
      });
}

void UsbPeripheral::DisconnectEndpoint(uint8_t ep_address,
                                       fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);

  if (!dci_.is_valid()) {
    callback(ZX_ERR_BAD_STATE);
    return;
  }
  dci_->DisconnectEndpoint(ep_address)
      .Then([callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::DisconnectEndpoint>&
                    result) mutable {
        if (!result.ok()) {
          if (result.status() == ZX_ERR_NOT_SUPPORTED) {
            callback(ZX_ERR_NOT_SUPPORTED);
            return;
          }
          if (!result.is_canceled()) {
            fdf::error("Failed to send DisconnectEndpoint request: {}", result.status_string());
          }
          callback(result.status());
          return;
        }
        if (result->is_error()) {
          callback(result->error_value());
          return;
        }
        callback(ZX_OK);
      });
}

void UsbPeripheral::Start(fdf::DriverContext context, fdf::StartCompleter completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  start_completer_.emplace(std::move(completer));
  inspector_ = context.CreateInspector(this);
  incoming_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());
  executor_ = std::make_unique<async::Executor>(fdf::Dispatcher::GetCurrent()->async_dispatcher());
  usb_peripheral_node_ = inspector_->root().CreateChild("usb-peripheral");
  dci_inspect_.Init(usb_peripheral_node_, "dci_metrics");
  InitInspect();
  {
    fbl::AutoLock lock(&lock_);
    dci_inspect_.UpdateState(std::format("{}", state_));
    dci_inspect_.UpdateUsbMode(cur_usb_mode_);
  }

  auto config = context.take_config<usb_peripheral_config::Config>();

  zx::result dci_fidl = incoming_->Connect<fdci::UsbDciService::Device>();
  if (dci_fidl.is_error()) {
    fdf::error("Failed to connect dci fidl protocol: {}", dci_fidl);
    CompleteStart(dci_fidl.take_error());
    return;
  }

  dci_.Bind(std::move(*dci_fidl), dispatcher());

  // Register our UsbDciInterface server with the parent DCI driver.
  auto client_end = intf_srv_.AddBinding();
  dci_->SetInterface(std::move(client_end))
      .Then([this, config = std::move(config)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::SetInterface>&
                    result) mutable {
        if (!result.ok()) {
          fdf::error("SetInterface failed (framework): {}", result.status_string());
          intf_srv_.Stop();
          CompleteStart(zx::error(result.status()));
          return;
        }
        if (result->is_error()) {
          fdf::error("SetInterface failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          intf_srv_.Stop();
          CompleteStart(zx::error(result->error_value()));
          return;
        }
        InitializeDciAsync(std::move(config));
      });
}

void UsbPeripheral::CompleteInit(usb_peripheral_config::Config config) {
  TRACE_DURATION("usb-peripheral", __func__);
  auto fail = [this](zx_status_t status) {
    intf_srv_.Stop();
    CompleteStart(zx::error(status));
  };

  // Create child.
  zx::result child = AddOwnedChild(kChildNodeName);
  if (child.is_error()) {
    fdf::error("Failed to add child: {}", child);
    fail(child.error_value());
    return;
  }
  child_ = std::move(child.value());

  // Advertise a service:
  fperipheral::Service::InstanceHandler handler({
      .device = bindings_.CreateHandler(this, dispatcher(), fidl::kIgnoreBindingClosure),
  });
  zx::result add_result = outgoing()->AddService<fperipheral::Service>(std::move(handler));
  if (add_result.is_error()) {
    fdf::error("Failed to add service: {}", add_result);
    fail(add_result.error_value());
    return;
  }

  PeripheralConfigParser peripheral_config = {};
  zx_status_t status;
  if (!config.kboot_functions().empty()) {
    fdf::debug("-driver.usb.peripheral kboot overrides: {}", config.kboot_functions());
    status = peripheral_config.AddFunctions(config.kboot_functions() | std::views::split(','));
  } else {
    status = peripheral_config.AddFunctions(config.functions());
  }

  if (status != ZX_OK) {
    fdf::error("Failed to add usb functions from structured config: {}",
               zx_status_get_string(status));
    fail(status);
    return;
  }

  device_desc_.id_vendor = peripheral_config.vid();
  device_desc_.id_product = peripheral_config.pid();

  status =
      AllocStringDesc(std::nullopt, peripheral_config.manufacturer(), &device_desc_.i_manufacturer);
  if (status != ZX_OK) {
    fdf::error("Failed to allocate manufacturer string descriptor: {}",
               zx_status_get_string(status));
    fail(status);
    return;
  }

  status = AllocStringDesc(std::nullopt, peripheral_config.product(), &device_desc_.i_product);
  if (status != ZX_OK) {
    fdf::error("Failed to allocate product string descriptor: {}", zx_status_get_string(status));
    fail(status);
    return;
  }

  zx::result serial = GetSerialNumber();
  if (serial.is_error()) {
    fdf::error("Failed to get serial number: {}", serial);
    fail(serial.error_value());
    return;
  }
  status = AllocStringDesc(std::nullopt, std::move(serial.value()), &device_desc_.i_serial_number);
  if (status != ZX_OK) {
    fdf::error("Failed to add serial number descriptor: {}", zx_status_get_string(status));
    fail(status);
    return;
  }

  if (!peripheral_config.functions().empty()) {
    status = SetDefaultConfig(peripheral_config.functions());
    if (status != ZX_OK) {
      fdf::error("Failed to set default config: {}", zx_status_get_string(status));
      fail(status);
      return;
    }
  } else {
    fdf::warn("No functions found in config");
  }

  usb_monitor_.Start();
  CompleteStart(zx::ok());
}

zx::result<std::string> UsbPeripheral::GetSerialNumber() {
  TRACE_DURATION("usb-peripheral", __func__);
  zx::result serial_number_result =
      fdf_metadata::GetMetadataIfExists<fuchsia_boot_metadata::SerialNumberMetadata>(incoming_);
  if (serial_number_result.is_error()) {
    fdf::error("Failed to get serial number metadata: {}", serial_number_result);
    return serial_number_result.take_error();
  }
  // Return serial number from metadata if present.
  if (serial_number_result.value().has_value()) {
    auto& metadata = serial_number_result.value().value();
    if (!metadata.serial_number().has_value()) {
      fdf::error("Serial number metadata missing serial_number field");
      return zx::error(ZX_ERR_INTERNAL);
    }
    return zx::ok(std::move(metadata.serial_number().value()));
  }

  // Use MAC address as the next option.
  zx::result mac_address_result =
      fdf_metadata::GetMetadataIfExists<fuchsia_boot_metadata::MacAddressMetadata>(incoming_);
  if (mac_address_result.is_error()) {
    fdf::error("Failed to get MAC address metadata: {}", mac_address_result);
    return mac_address_result.take_error();
  }
  if (mac_address_result.value().has_value()) {
    const auto& metadata = mac_address_result.value().value();
    if (!metadata.mac_address().has_value()) {
      fdf::error("MAC address metadata missing mac_address field");
      return zx::error(ZX_ERR_INTERNAL);
    }
    const auto& octets = metadata.mac_address().value().octets();
    char buffer[13];
    snprintf(buffer, sizeof(buffer), "%02X%02X%02X%02X%02X%02X", octets[0], octets[1], octets[2],
             octets[3], octets[4], octets[5]);
    return zx::ok(std::string{buffer});
  }

  fdf::info("Serial number/MAC address not found. Using generic (non-unique) serial number.\n");

  return zx::ok(std::string{kDefaultSerialNumber});
}

zx_status_t UsbPeripheral::AllocStringDesc(std::optional<size_t> function_index, std::string desc,
                                           uint8_t* out_index) {
  fbl::AutoLock lock(&lock_);
  return AllocStringDescLocked(function_index, std::move(desc), out_index);
}

zx_status_t UsbPeripheral::AllocStringDescLocked(std::optional<size_t> function_index,
                                                 std::string desc, uint8_t* out_index) {
  TRACE_DURATION("usb-peripheral", __func__);
  // Try to find an empty slot first.
  for (size_t i = 0; i < strings_.size(); i++) {
    if (!strings_[i].allocated) {
      strings_[i] = {
          .text = std::move(desc),
          .function_index = function_index,
          .allocated = true,
      };
      *out_index = static_cast<uint8_t>(i + 1);
      return ZX_OK;
    }
  }

  if (strings_.size() >= kMaxStrings) {
    fdf::error("String descriptor limit reached");
    return ZX_ERR_NO_RESOURCES;
  }

  strings_.push_back({
      .text = std::move(desc),
      .function_index = function_index,
      .allocated = true,
  });
  *out_index = static_cast<uint8_t>(strings_.size());
  return ZX_OK;
}

zx::result<uint8_t> UsbPeripheral::ValidateFunction(size_t function_index, void* descriptors,
                                                    size_t length) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);
  fbl::AutoLock lock(&lock_);
  if (state_ != DeviceState::kWaitForFunctionBind) {
    fdf::error("ValidateFunction: invalid device state {}", state_);
    return zx::error(ZX_ERR_BAD_STATE);
  }
  if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
    fdf::error("ValidateFunction: function {} invalid (size={})", function_index,
               functions_.size());
    return zx::error(ZX_ERR_BAD_STATE);
  }
  if (length < sizeof(usb_descriptor_header_t)) {
    fdf::error("ValidateFunction: descriptor buffer too short (length {})", length);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  auto* first_header = static_cast<const usb_descriptor_header_t*>(descriptors);
  uint8_t num_interfaces = 0;
  if (first_header->b_descriptor_type == fdescriptor::DescriptorType::kInterface) {
    if (length < sizeof(usb_interface_descriptor_t) ||
        first_header->b_length != sizeof(usb_interface_descriptor_t)) {
      fdf::error("{}: interface descriptor is invalid", __func__);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  } else if (first_header->b_descriptor_type ==
             fdescriptor::DescriptorType::kInterfaceAssociation) {
    if (length < sizeof(usb_interface_assoc_descriptor_t) ||
        first_header->b_length != sizeof(usb_interface_assoc_descriptor_t)) {
      fdf::error("{}: interface association descriptor is invalid", __func__);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  } else {
    fdf::error("{}: first descriptor not an interface descriptor", __func__);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  const uint8_t* end = static_cast<const uint8_t*>(descriptors) + length;
  auto* header = reinterpret_cast<const usb_descriptor_header_t*>(descriptors);

  while (reinterpret_cast<const uint8_t*>(header) + sizeof(usb_descriptor_header_t) <=
         reinterpret_cast<const uint8_t*>(end)) {
    if (header->b_length < sizeof(usb_descriptor_header_t) ||
        reinterpret_cast<const uint8_t*>(header) + header->b_length >
            reinterpret_cast<const uint8_t*>(end)) {
      fdf::error("{}: invalid or truncated descriptor length {}", __func__, header->b_length);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    if (header->b_descriptor_type == fdescriptor::DescriptorType::kInterface) {
      if (header->b_length < sizeof(usb_interface_descriptor_t)) {
        fdf::error("{}: interface descriptor too short", __func__);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
        return zx::error(ZX_ERR_BAD_STATE);
      }
      auto* desc = reinterpret_cast<const usb_interface_descriptor_t*>(header);
      auto& function = GetFunction(function_index);
      ZX_ASSERT(function.configuration() < configurations_.size());
      const auto& configuration = configurations_[function.configuration()];
      const auto& interface_map = configuration.interface_map;
      if (desc->b_interface_number >= std::size(interface_map)) {
        fdf::error("Interface number {} too large", desc->b_interface_number);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      auto mapped_index = interface_map[desc->b_interface_number];
      if (!mapped_index.has_value() || *mapped_index != function_index) {
        fdf::error("Function index mismatch at interface {}: expected {}, found {}",
                   desc->b_interface_number, function_index,
                   mapped_index.has_value() ? std::to_string(*mapped_index) : "nullopt");
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      if (desc->b_alternate_setting == 0) {
        if (num_interfaces == UINT8_MAX) {
          return zx::error(ZX_ERR_INVALID_ARGS);
        }
        num_interfaces++;
      }
    } else if (header->b_descriptor_type == fdescriptor::DescriptorType::kEndpoint) {
      if (header->b_length < sizeof(usb_endpoint_descriptor_t)) {
        fdf::error("{}: endpoint descriptor too short", __func__);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      auto* desc = reinterpret_cast<const usb_endpoint_descriptor_t*>(header);
      std::optional<uint8_t> index = TryEndpointAddressToIndex(desc->b_endpoint_address);
      if (!index.has_value() || *index == 0 || *index == 16 ||
          endpoint_map_[*index] != function_index) {
        fdf::error("Bad endpoint address {:#x}", desc->b_endpoint_address);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
    }

    header = reinterpret_cast<const usb_descriptor_header_t*>(
        reinterpret_cast<const uint8_t*>(header) + header->b_length);
  }

  if (reinterpret_cast<const uint8_t*>(header) != end) {
    fdf::error("{}: trailing bytes in descriptor list", __func__);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  return zx::ok(num_interfaces);
}

bool UsbPeripheral::HasActiveFunctionsLocked() const {
  return std::any_of(functions_.begin(), functions_.end(),
                     [](const auto& func) { return func != nullptr; });
}

bool UsbPeripheral::AllFunctionsRegistered() const {
  TRACE_DURATION("usb-peripheral", __func__);
  bool all_registered = true;
  std::stringstream registered_ss;
  std::stringstream pending_ss;
  bool first_registered = true;
  bool first_pending = true;

  if (!HasActiveFunctionsLocked()) {
    return false;
  }

  for (const auto& config : configurations_) {
    for (auto function_index : config.functions) {
      if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
        if (!first_pending) {
          pending_ss << ", ";
        }
        pending_ss << "unbound-func-" << function_index;
        first_pending = false;
        all_registered = false;
        continue;
      }
      const auto& function = GetFunction(function_index);

      if (function.registered()) {
        if (!first_registered) {
          registered_ss << ", ";
        }
        registered_ss << function.name();
        first_registered = false;
      } else {
        if (!first_pending) {
          pending_ss << ", ";
        }
        pending_ss << function.name();
        first_pending = false;
        all_registered = false;
      }
    }
  }

  fdf::info("Functions registered: [{}], pending: [{}]",
            first_registered ? "none" : registered_ss.str(),
            first_pending ? "none" : pending_ss.str());
  return all_registered;
}

void UsbPeripheral::FunctionRegistered(fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);

  DeviceState state = DeviceState::kNoConfiguration;
  {
    fbl::AutoLock lock(&lock_);
    if (IsStoppingOrClearingLocked()) {
      fdf::info("FunctionRegistered: called while stopping or tearing down (state={}). Ignoring.",
                state_);
      lock.release();
      callback(ZX_OK);
      return;
    }
    state = state_;
  }

  if (state != DeviceState::kWaitForFunctionBind) {
    fdf::error("FunctionRegistered: unexpected state {}", state);
    callback(ZX_ERR_BAD_STATE);
    return;
  }

  CheckAndStartController(std::move(callback));
}

void UsbPeripheral::CheckAndStartController(fit::callback<void(zx_status_t)> callback) {
  {
    fbl::AutoLock lock(&lock_);
    if (state_ != DeviceState::kWaitForFunctionBind) {
      lock.release();
      callback(ZX_OK);
      return;
    }
    if (!HasActiveFunctionsLocked() || !AllFunctionsRegistered()) {
      lock.release();
      callback(ZX_OK);
      return;
    }

    fdf::info("All functions registered. Starting peripheral controller.");
    SetStateLocked(DeviceState::kStarting);

    size_t config_idx = 0;
    for (auto& config : configurations_) {
      std::vector<uint8_t> config_desc_bytes(sizeof(usb_configuration_descriptor_t));
      {
        auto* config_desc =
            reinterpret_cast<usb_configuration_descriptor_t*>(config_desc_bytes.data());

        config_desc->b_length = sizeof(*config_desc);
        config_desc->b_descriptor_type =
            fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration);
        config_desc->b_num_interfaces = 0;
        config_desc->b_configuration_value = static_cast<uint8_t>(1 + config_idx);
        config_desc->i_configuration = 0;
        config_desc->bm_attributes =
            fdescriptor::kConfigurationSelfPowered | fdescriptor::kConfigurationReserved7;
        config_desc->b_max_power = 0;
      }

      for (auto function_index : config.functions) {
        if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
          fdf::error("CheckAndStartController: function {} is null or unpopulated", function_index);
          SetStateLocked(DeviceState::kWaitForFunctionBind);
          lock.release();
          callback(ZX_ERR_BAD_STATE);
          return;
        }
        auto& function = GetFunction(function_index);
        size_t descriptors_length;
        auto* descriptors = function.GetDescriptors(&descriptors_length);
        const uint8_t* ptr = reinterpret_cast<const uint8_t*>(descriptors);
        const uint8_t* end = ptr + descriptors_length;
        while (ptr < end) {
          if (ptr + sizeof(usb_descriptor_header_t) > end) {
            fdf::error("Descriptor header extends past buffer in CheckAndStartController");
            SetStateLocked(DeviceState::kWaitForFunctionBind);
            lock.release();
            callback(ZX_ERR_INVALID_ARGS);
            return;
          }
          auto* header = reinterpret_cast<const usb_descriptor_header_t*>(ptr);
          if (header->b_length < sizeof(usb_descriptor_header_t) || ptr + header->b_length > end) {
            fdf::error("Invalid descriptor b_length in CheckAndStartController: {}",
                       header->b_length);
            SetStateLocked(DeviceState::kWaitForFunctionBind);
            lock.release();
            callback(ZX_ERR_INVALID_ARGS);
            return;
          }
          ptr += header->b_length;
        }
        auto old_size = config_desc_bytes.size();
        config_desc_bytes.resize(old_size + descriptors_length);
        memcpy(config_desc_bytes.data() + old_size, descriptors, descriptors_length);
        reinterpret_cast<usb_configuration_descriptor_t*>(config_desc_bytes.data())
            ->b_num_interfaces += function.GetNumInterfaces();
      }
      reinterpret_cast<usb_configuration_descriptor_t*>(config_desc_bytes.data())->w_total_length =
          htole16(config_desc_bytes.size());
      config.config_desc = std::move(config_desc_bytes);
      config_idx++;
    }
  }

  StartController([this, callback = std::move(callback)](zx_status_t status) mutable {
    if (status != ZX_OK) {
      fdf::error("Failed to start peripheral controller: {}", zx_status_get_string(status));
      fit::callback<void(zx_status_t)> canceled_completer;
      {
        fbl::AutoLock lock(&lock_);
        if (state_ == DeviceState::kStarting || state_ == DeviceState::kHostConnected ||
            state_ == DeviceState::kPeripheralReady) {
          configuration_ = 0;
          ClearAllStalledEpsLocked();
          if (pending_set_configuration_.has_value()) {
            canceled_completer = std::move(pending_set_configuration_->completer);
            pending_set_configuration_.reset();
          }
          SetStateLocked(DeviceState::kWaitForFunctionBind);
        }
      }
      if (canceled_completer) {
        canceled_completer(ZX_ERR_CANCELED);
      }
      callback(status);
      return;
    }

    bool send_event = false;
    {
      fbl::AutoLock lock(&lock_);
      // DCI may deliver SetConnected(true) while StartController() is in flight, transitioning
      // state_ to kHostConnected before this callback runs.
      if (state_ == DeviceState::kStarting) {
        SetStateLocked(DeviceState::kPeripheralReady);
      }
      send_event =
          (state_ == DeviceState::kPeripheralReady || state_ == DeviceState::kHostConnected) &&
          listener_.is_valid();
    }

    if (send_event) {
      fdf::info("UsbPeripheral: Sending FunctionRegistered event");
      listener_->FunctionRegistered().Then(
          [](fidl::WireUnownedResult<fperipheral::Events::FunctionRegistered>& result) {
            if (!result.ok()) {
              fdf::error("Failed to send FunctionRegistered event: {}", result.status());
            }
          });
    }

    callback(ZX_OK);
  });
}

std::vector<fit::callback<void()>> UsbPeripheral::TakePendingUnconfigureCallbacksLocked() {
  std::vector<fit::callback<void()>> callbacks = std::move(pending_disconnect_callbacks_);
  pending_disconnect_callbacks_.clear();
  for (fit::callback<void()>& cb : pending_unconfigure_callbacks_) {
    callbacks.push_back(std::move(cb));
  }
  pending_unconfigure_callbacks_.clear();
  return callbacks;
}

std::vector<std::shared_ptr<UsbFunction>> UsbPeripheral::BeginUnconfigureFunctionsLocked(
    fit::callback<void()> on_complete, bool prioritize_callback,
    std::vector<fit::callback<void()>>* out_immediate_callbacks) {
  if (on_complete) {
    if (prioritize_callback) {
      pending_disconnect_callbacks_.push_back(std::move(on_complete));
    } else {
      pending_unconfigure_callbacks_.push_back(std::move(on_complete));
    }
  }
  if (unconfiguring_functions_) {
    return {};
  }
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure;
  for (const std::shared_ptr<UsbFunction>& function : functions_) {
    if (function) {
      functions_to_unconfigure.push_back(function);
    }
  }
  if (functions_to_unconfigure.empty()) {
    *out_immediate_callbacks = TakePendingUnconfigureCallbacksLocked();
    return {};
  }
  unconfiguring_functions_ = true;
  return functions_to_unconfigure;
}

void UsbPeripheral::ScheduleUnconfigureBatch(
    std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure,
    std::vector<fit::callback<void()>> immediate_callbacks) {
  for (fit::callback<void()>& cb : immediate_callbacks) {
    if (cb) {
      cb();
    }
  }
  if (functions_to_unconfigure.empty()) {
    return;
  }

  const zx::time_boot unconfigure_start = zx::clock::get_boot();
  auto has_error = std::make_shared<std::atomic<bool>>(false);

  auto start_batch = [this, functions_to_unconfigure = std::move(functions_to_unconfigure),
                      unconfigure_start, has_error]() mutable {
    std::vector<fpromise::promise<void, zx_status_t>> promises;
    promises.reserve(functions_to_unconfigure.size());
    for (const std::shared_ptr<UsbFunction>& function : functions_to_unconfigure) {
      // fpromise::bridge's completer and consumer share a ref-counted heap state, so moving them
      // out before `bridge` goes out of scope at the end of the loop iteration is safe.
      fpromise::bridge<void, zx_status_t> bridge;
      function->Unconfigure([completer = std::move(bridge.completer), name = function->name(),
                             has_error](zx_status_t status) mutable {
        if (status != ZX_OK) {
          has_error->store(true, std::memory_order_relaxed);
          fdf::error("Unconfigure failed for {}: {}", name, zx_status_get_string(status));
        }
        completer.complete_ok();
      });
      promises.push_back(bridge.consumer.promise_or(fpromise::error(ZX_ERR_CANCELED)));
    }

    auto join_task =
        fpromise::join_promise_vector(std::move(promises))
            .then([this, unconfigure_start, has_error,
                   functions = std::move(functions_to_unconfigure)](
                      fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>&) mutable {
              std::vector<fit::callback<void()>> callbacks;
              {
                fbl::AutoLock lock(&lock_);
                const zx::duration duration = zx::clock::get_boot() - unconfigure_start;
                last_unconfigure_all_duration_ns_ = duration.to_nsecs();
                if (last_unconfigure_all_duration_ns_ > max_unconfigure_all_duration_ns_) {
                  max_unconfigure_all_duration_ns_ = last_unconfigure_all_duration_ns_;
                }
                unconfigure_all_count_++;
                if (has_error->load(std::memory_order_relaxed)) {
                  unconfigure_all_error_count_++;
                }
                unconfiguring_functions_ = false;
                callbacks = TakePendingUnconfigureCallbacksLocked();
              }
              for (fit::callback<void()>& cb : callbacks) {
                if (cb) {
                  cb();
                }
              }
            });

    executor_->schedule_task(std::move(join_task).wrap_with(scope_));
  };

  if (OnDispatcher()) {
    start_batch();
  } else {
    async::PostTask(dispatcher(), std::move(start_batch));
  }
}

// Handles unregistration of a single USB function (`Deconfigure` or `UsbFunctionInterface`
// channel closure). If the peripheral controller is currently active (`kStarting`,
// `kPeripheralReady`, or `kHostConnected`), transitions the peripheral to
// `kUnregisteringFunction`, unconfigures all remaining functions (`UsbFunction::Unconfigure`) so
// their endpoints cancel in-flight transfers and disable cleanly while the controller is still
// running, stops the controller (`StopController()`), and transitions back to
// `kWaitForFunctionBind`.
void UsbPeripheral::FunctionUnregistered(fit::callback<void()> on_complete) {
  TRACE_DURATION("usb-peripheral", __func__);
  bool should_stop_hardware = false;
  bool wait_for_stop_only = false;
  fit::callback<void(zx_status_t)> canceled_completer;
  fit::callback<void()> immediate_on_complete;
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure;
  std::vector<fit::callback<void()>> immediate_callbacks;
  {
    fbl::AutoLock lock(&lock_);
    if (state_ == DeviceState::kStarting || state_ == DeviceState::kPeripheralReady ||
        state_ == DeviceState::kHostConnected) {
      fdf::info(
          "UsbPeripheral: Function unregistered (Deconfigure); taking peripheral offline "
          "(state {} -> kUnregisteringFunction -> kWaitForFunctionBind)",
          state_);
      SetStateLocked(DeviceState::kUnregisteringFunction);
      configuration_ = 0;
      ClearAllStalledEpsLocked();
      if (pending_set_configuration_.has_value()) {
        canceled_completer = std::move(pending_set_configuration_->completer);
        pending_set_configuration_.reset();
      }
      should_stop_hardware = true;
      functions_to_unconfigure = BeginUnconfigureFunctionsLocked(
          [this, on_complete = std::move(on_complete)]() mutable {
            StopController(
                [this, on_complete = std::move(on_complete)](zx_status_t status) mutable {
                  if (status != ZX_OK) {
                    fdf::error("Failed to stop controller during FunctionUnregistered: {}",
                               zx_status_get_string(status));
                  }
                  {
                    fbl::AutoLock lock(&lock_);
                    ClearAllStalledEpsLocked();
                    if (state_ == DeviceState::kUnregisteringFunction) {
                      SetStateLocked(DeviceState::kWaitForFunctionBind);
                    }
                  }
                  if (on_complete) {
                    on_complete();
                  }
                });
          },
          /*prioritize_callback=*/false, &immediate_callbacks);
    } else if (state_ == DeviceState::kUnregisteringFunction && unconfiguring_functions_ &&
               on_complete) {
      should_stop_hardware = true;
      functions_to_unconfigure = BeginUnconfigureFunctionsLocked(
          [this, on_complete = std::move(on_complete)]() mutable {
            StopController([on_complete = std::move(on_complete)](zx_status_t) mutable {
              if (on_complete) {
                on_complete();
              }
            });
          },
          /*prioritize_callback=*/false, &immediate_callbacks);
    } else if (state_ == DeviceState::kUnregisteringFunction &&
               (start_in_progress_ || stop_in_progress_) && on_complete) {
      wait_for_stop_only = true;
      immediate_on_complete = std::move(on_complete);
    } else {
      immediate_on_complete = std::move(on_complete);
    }
  }

  if (canceled_completer) {
    canceled_completer(ZX_ERR_CANCELED);
  }

  if (wait_for_stop_only) {
    StopController([on_complete = std::move(immediate_on_complete)](zx_status_t) mutable {
      if (on_complete) {
        on_complete();
      }
    });
    return;
  }

  if (!should_stop_hardware) {
    if (immediate_on_complete) {
      immediate_on_complete();
    }
    return;
  }

  ScheduleUnconfigureBatch(std::move(functions_to_unconfigure), std::move(immediate_callbacks));
}

void UsbPeripheral::StartController(fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);

  {
    fbl::AutoLock lock(&lock_);
    if (start_in_progress_ || stop_in_progress_) {
      fdf::error("StartController rejected: {} is already in progress",
                 start_in_progress_ ? "start" : "stop");
      lock.release();
      callback(ZX_ERR_BAD_STATE);
      return;
    }
    if (cur_usb_mode_ == fdescriptor::UsbMode::kPeripheral) {
      fdf::info("Controller already in mode UsbMode::kPeripheral");
      lock.release();
      callback(ZX_OK);
      return;
    }

    fdf::info("Starting controller: cur_mode={} new_mode=UsbMode::kPeripheral (state={})",
              usb_mode_to_string(cur_usb_mode_), state_);
    start_in_progress_ = true;
  }

  if (!dci_.is_valid()) {
    std::vector<fit::callback<void(zx_status_t)>> queued_stops;
    {
      fbl::AutoLock lock(&lock_);
      start_in_progress_ = false;
      queued_stops = std::move(pending_stop_callbacks_);
      pending_stop_callbacks_.clear();
    }
    callback(ZX_ERR_BAD_STATE);
    for (auto& stop_cb : queued_stops) {
      if (stop_cb) {
        stop_cb(ZX_OK);
      }
    }
    return;
  }

  fidl::Arena arena;
  dci_.buffer(arena)->StartController().Then(
      [this, callback = std::move(callback)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::StartController>&
              result) mutable {
        zx_status_t status = ZX_OK;
        if (!result.ok()) {
          fdf::error("StartController failed (framework): {}", result.status_string());
          status = result.is_canceled() ? ZX_ERR_CANCELED : ZX_ERR_INTERNAL;
        } else if (result->is_error()) {
          fdf::error("StartController failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          status = result->error_value();
        }

        std::vector<fit::callback<void(zx_status_t)>> queued_stops;
        {
          fbl::AutoLock lock(&lock_);
          start_in_progress_ = false;
          if (status == ZX_OK) {
            cur_usb_mode_ = fdescriptor::UsbMode::kPeripheral;
            dci_inspect_.UpdateUsbMode(fdescriptor::UsbMode::kPeripheral);
          }
          queued_stops = std::move(pending_stop_callbacks_);
          pending_stop_callbacks_.clear();
        }

        callback(status);

        if (!queued_stops.empty()) {
          StopController([queued_stops = std::move(queued_stops)](zx_status_t stop_status) mutable {
            for (auto& stop_cb : queued_stops) {
              if (stop_cb) {
                stop_cb(stop_status);
              }
            }
          });
        }
      });
}

void UsbPeripheral::StopController(fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);

  {
    fbl::AutoLock lock(&lock_);
    if (start_in_progress_ || stop_in_progress_) {
      fdf::info("StopController: {} is in progress, queueing stop request",
                start_in_progress_ ? "start" : "stop");
      pending_stop_callbacks_.push_back(std::move(callback));
      return;
    }
    if (cur_usb_mode_ == fdescriptor::UsbMode::kNone) {
      lock.release();
      if (callback) {
        callback(ZX_OK);
      }
      return;
    }
    fdf::info("Stopping controller: cur_mode={} (state={})", usb_mode_to_string(cur_usb_mode_),
              state_);
    stop_in_progress_ = true;
  }

  if (dci_.is_valid()) {
    fidl::Arena arena;
    dci_.buffer(arena)->StopController().Then(
        [this, callback = std::move(callback)](
            fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::StopController>&
                result) mutable {
          zx_status_t status = ZX_OK;
          if (!result.ok()) {
            fdf::error("StopController failed (framework): {}", result.status_string());
            status = result.is_canceled() ? ZX_ERR_CANCELED : ZX_ERR_INTERNAL;
          } else if (result->is_error()) {
            fdf::error("StopController failed (DCI error): {}",
                       zx_status_get_string(result->error_value()));
            status = result->error_value();
          }

          std::vector<fit::callback<void(zx_status_t)>> queued_stops;
          {
            fbl::AutoLock lock(&lock_);
            stop_in_progress_ = false;
            if (status == ZX_OK) {
              cur_usb_mode_ = fdescriptor::UsbMode::kNone;
              dci_inspect_.UpdateUsbMode(fdescriptor::UsbMode::kNone);
            }
            queued_stops = std::move(pending_stop_callbacks_);
            pending_stop_callbacks_.clear();
          }

          if (callback) {
            callback(status);
          }
          for (auto& stop_cb : queued_stops) {
            if (stop_cb) {
              stop_cb(status);
            }
          }
        });
    return;
  }

  std::vector<fit::callback<void(zx_status_t)>> queued_stops;
  {
    fbl::AutoLock lock(&lock_);
    stop_in_progress_ = false;
    cur_usb_mode_ = fdescriptor::UsbMode::kNone;
    dci_inspect_.UpdateUsbMode(fdescriptor::UsbMode::kNone);
    queued_stops = std::move(pending_stop_callbacks_);
    pending_stop_callbacks_.clear();
  }
  if (callback) {
    callback(ZX_OK);
  }
  for (auto& stop_cb : queued_stops) {
    if (stop_cb) {
      stop_cb(ZX_OK);
    }
  }
}

void UsbPeripheral::SetStateLocked(DeviceState state) {
  fdf::info("UsbPeripheral: State transition {} -> {}", state_, state);
  state_ = state;
  dci_inspect_.UpdateState(std::format("{}", state));
}

zx_status_t UsbPeripheral::AllocInterfaceLocked(size_t function_index, uint8_t* out_intf_num) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);
  if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
    return ZX_ERR_BAD_STATE;
  }
  auto& function = GetFunction(function_index);
  ZX_ASSERT(function.configuration() < configurations_.size());
  auto& configuration = configurations_[function.configuration()];
  auto& interface_map = configuration.interface_map;
  for (size_t i = 0; i < std::size(interface_map); i++) {
    if (!interface_map[i].has_value()) {
      interface_map[i] = function_index;
      *out_intf_num = static_cast<uint8_t>(i);
      return ZX_OK;
    }
  }
  fdf::error("Exceeded maximum supported interfaces.");
  return ZX_ERR_NO_RESOURCES;
}

namespace {

fdescriptor::wire::EndpointType EndpointInfoToType(
    const fuchsia_hardware_usb_endpoint::wire::EndpointInfo& ep_info) {
  switch (ep_info.Which()) {
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kControl:
      return fdescriptor::wire::EndpointType::kControl;
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kIsochronous:
      return fdescriptor::wire::EndpointType::kIsochronous;
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kBulk:
      return fdescriptor::wire::EndpointType::kBulk;
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kInterrupt:
      return fdescriptor::wire::EndpointType::kInterrupt;
    default:
      return fdescriptor::wire::EndpointType::kBulk;
  }
}

const char* EndpointTypeToString(fdescriptor::wire::EndpointType type) {
  switch (type) {
    case fdescriptor::wire::EndpointType::kControl:
      return "control";
    case fdescriptor::wire::EndpointType::kIsochronous:
      return "isochronous";
    case fdescriptor::wire::EndpointType::kBulk:
      return "bulk";
    case fdescriptor::wire::EndpointType::kInterrupt:
      return "interrupt";
    default:
      return "unknown";
  }
}

const char* EndpointInfoToString(const fuchsia_hardware_usb_endpoint::wire::EndpointInfo& ep_info) {
  switch (ep_info.Which()) {
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kControl:
      return "control";
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kIsochronous:
      return "isochronous";
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kBulk:
      return "bulk";
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kInterrupt:
      return "interrupt";
    default:
      return "unknown";
  }
}

}  // namespace

void UsbPeripheral::AllocEndpointAsync(size_t function_index, uint64_t config_generation,
                                       uint64_t release_generation,
                                       fdescriptor::EndpointDirection direction,
                                       fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info,
                                       uint32_t max_packet_size,
                                       fit::callback<void(zx::result<uint8_t>)> callback) {
  std::string type_str = EndpointInfoToString(ep_info);
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index, "direction",
                 fidl::ToUnderlying(direction), "type", type_str, "max_packet_size",
                 max_packet_size);

  if (!has_dci_hardware_info_) {
    zx::result<uint8_t> res;
    {
      fbl::AutoLock lock(&lock_);
      if (IsAllocCanceledLocked(function_index, config_generation, release_generation)) {
        lock.release();
        callback(zx::error(ZX_ERR_CANCELED));
        return;
      }
      uint8_t ep_addr;
      zx_status_t status = AllocEndpointLegacyLocked(function_index, direction, &ep_addr);
      if (status != ZX_OK) {
        res = zx::error(status);
      } else {
        res = zx::ok(ep_addr);
      }
    }
    callback(res);
    return;
  }

  bool dynamic_sizing = false;
  {
    fbl::AutoLock lock(&lock_);
    dynamic_sizing = supports_dynamic_ep_sizing_;
  }
  if (dynamic_sizing) {
    AllocEndpointDynamicAsync(function_index, config_generation, release_generation, direction,
                              ep_info, max_packet_size, std::move(callback));
    return;
  }

  zx::result<uint8_t> res;
  {
    fbl::AutoLock lock(&lock_);
    if (IsAllocCanceledLocked(function_index, config_generation, release_generation)) {
      lock.release();
      callback(zx::error(ZX_ERR_CANCELED));
      return;
    }
    uint8_t ep_addr;
    zx_status_t status =
        AllocEndpointBestFitLocked(function_index, direction, ep_info, max_packet_size, &ep_addr);
    if (status != ZX_OK) {
      res = zx::error(status);
    } else {
      res = zx::ok(ep_addr);
    }
  }
  callback(res);
}

void UsbPeripheral::AllocEndpointDynamicAsync(
    size_t function_index, uint64_t config_generation, uint64_t release_generation,
    fdescriptor::EndpointDirection direction,
    fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info, uint32_t max_packet_size,
    fit::callback<void(zx::result<uint8_t>)> callback) {
  if (!dci_.is_valid()) {
    callback(zx::error(ZX_ERR_BAD_STATE));
    return;
  }
  fidl::Arena arena;
  auto alloc_req = fuchsia_hardware_usb_dci::wire::EndpointAllocationRequest::Builder(arena)
                       .direction(direction)
                       .endpoint_type(EndpointInfoToType(ep_info))
                       .max_packet_size(static_cast<uint16_t>(max_packet_size))
                       .Build();

  dci_->AllocEndpoint(alloc_req).Then(
      [this, function_index, config_generation, release_generation, callback = std::move(callback)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::AllocEndpoint>&
              result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("AllocEndpoint failed (framework): {}", result.status_string());
          }
          callback(zx::error(result.status()));
          return;
        }
        if (result->is_error()) {
          fdf::error("AllocEndpoint failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          callback(zx::error(result->error_value()));
          return;
        }
        uint8_t ep_addr = result->value()->ep_address;
        uint8_t index = EpAddressToIndex(ep_addr);

        zx::result<uint8_t> res;
        bool need_free = false;
        {
          fbl::AutoLock lock(&lock_);
          if (IsAllocCanceledLocked(function_index, config_generation, release_generation)) {
            need_free = true;
            res = zx::error(ZX_ERR_CANCELED);
          } else if (index == 0 || index == 16 || index >= std::size(endpoint_map_)) {
            fdf::error("DCI returned invalid endpoint address {:#x}", ep_addr);
            need_free = true;
            res = zx::error(ZX_ERR_BAD_STATE);
          } else if (endpoint_map_[index].has_value()) {
            fdf::error("DCI returned already allocated endpoint address {:#x}", ep_addr);
            need_free = true;
            res = zx::error(ZX_ERR_ALREADY_BOUND);
          } else {
            endpoint_map_[index] = function_index;
            res = zx::ok(ep_addr);
          }
        }
        if (need_free && dci_.is_valid()) {
          dci_->FreeEndpoint(ep_addr).Then(
              [ep_addr](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::FreeEndpoint>&
                            free_res) {
                if (!free_res.ok()) {
                  fdf::warn("FreeEndpoint {:#x} failed during validation cleanup (framework): {}",
                            ep_addr, free_res.status_string());
                } else if (free_res->is_error()) {
                  fdf::warn("FreeEndpoint {:#x} failed during validation cleanup (DCI error): {}",
                            ep_addr, zx_status_get_string(free_res->error_value()));
                }
              });
        }
        callback(res);
      });
}

zx_status_t UsbPeripheral::AllocEndpointBestFitLocked(
    size_t function_index, fdescriptor::EndpointDirection direction,
    fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info, uint32_t max_packet_size,
    uint8_t* out_address) {
  std::optional<size_t> best_index;
  uint32_t best_fit_size = UINT32_MAX;
  fdescriptor::wire::EndpointType req_type = EndpointInfoToType(ep_info);

  for (size_t i = 0; i < dci_endpoints_.size(); i++) {
    const auto& ep = dci_endpoints_[i];

    // Check direction.
    bool ep_is_in = (ep.ep_address & 0x80) != 0;
    bool req_is_in = (direction == fdescriptor::EndpointDirection::kIn);
    if (ep_is_in != req_is_in) {
      continue;
    }

    // Check if already allocated.
    uint8_t ep_index = EpAddressToIndex(ep.ep_address);
    if (endpoint_map_[ep_index].has_value()) {
      continue;
    }

    // Check type support and size limit.
    std::optional<uint32_t> ep_max_limit;
    for (const auto& st : ep.supported_types) {
      if (st.endpoint_type == req_type) {
        ep_max_limit = st.max_packet_size_limit;
        break;
      }
    }
    if (!ep_max_limit.has_value() || *ep_max_limit < max_packet_size) {
      continue;
    }

    // Check if it is a better fit.
    if (*ep_max_limit < best_fit_size) {
      best_fit_size = *ep_max_limit;
      best_index = i;
    }
  }

  if (!best_index.has_value()) {
    std::string type_str = EndpointInfoToString(ep_info);
    fdf::error("No suitable endpoint found for type {}, size {}", type_str, max_packet_size);
    return ZX_ERR_NO_RESOURCES;
  }

  const auto& ep = dci_endpoints_[*best_index];
  uint8_t ep_index = EpAddressToIndex(ep.ep_address);
  endpoint_map_[ep_index] = function_index;
  *out_address = ep.ep_address;
  return ZX_OK;
}

zx_status_t UsbPeripheral::AllocEndpointLegacyLocked(size_t function_index,
                                                     fdescriptor::EndpointDirection direction,
                                                     uint8_t* out_address) {
  uint8_t start, end;

  if (direction == fdescriptor::EndpointDirection::kOut) {
    start = kOutEpStart;
    end = kOutEpEnd;
  } else if (direction == fdescriptor::EndpointDirection::kIn) {
    start = kInEpStart;
    end = kInEpEnd;
  } else {
    fdf::error("Invalid direction.");
    return ZX_ERR_INVALID_ARGS;
  }

  for (uint8_t endpoint_index = start; endpoint_index <= end; endpoint_index++) {
    if (!endpoint_map_[endpoint_index].has_value()) {
      endpoint_map_[endpoint_index] = function_index;
      *out_address = EpIndexToAddress(endpoint_index);
      return ZX_OK;
    }
  }

  fdf::error("Exceeded maximum supported endpoints.");
  return ZX_ERR_NO_RESOURCES;
}

void UsbPeripheral::FreeEndpointInternalLocked(uint8_t index, std::string_view context) {
  if (index >= std::size(endpoint_map_)) {
    return;
  }
  // Physical endpoint 0 (index 0 for OUT, index 16 for IN) is the default
  // control endpoint and is managed by the controller, not dynamically allocated.
  if (index == 0 || index == 16) {
    return;
  }
  if (!supports_dynamic_ep_sizing_ || !dci_.is_valid()) {
    return;
  }
  uint8_t ep_addr = EpIndexToAddress(index);
  dci_->FreeEndpoint(ep_addr).Then(
      [ep_addr, context = std::string(context)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::FreeEndpoint>& result) {
        if (!result.ok()) {
          fdf::error("FreeEndpoint {:#x} failed in {} (framework): {}", ep_addr, context,
                     result.status_string());
        } else if (result->is_error()) {
          fdf::error("FreeEndpoint {:#x} failed in {} (DCI error): {}", ep_addr, context,
                     zx_status_get_string(result->error_value()));
        }
      });
}

std::vector<uint8_t> UsbPeripheral::RollbackAllocationsLocked(std::shared_ptr<AllocContext> ctx) {
  if (config_generation_ != ctx->config_generation ||
      GetReleaseGenerationLocked(ctx->function_index) != ctx->release_generation) {
    ctx->allocations.interface_nums.clear();
    ctx->allocations.endpoint_addrs.clear();
    ctx->allocations.string_indices.clear();
    ctx->allocated_strings.clear();
    return {};
  }
  if (ctx->function_index < functions_.size() && functions_[ctx->function_index] != nullptr) {
    auto& function = GetFunction(ctx->function_index);
    if (function.configuration() < configurations_.size()) {
      auto& configuration = configurations_[function.configuration()];
      for (uint8_t intf : ctx->allocations.interface_nums) {
        if (intf < std::size(configuration.interface_map) &&
            configuration.interface_map[intf] == ctx->function_index) {
          configuration.interface_map[intf].reset();
        }
      }
    }
  }
  for (uint8_t str_idx : ctx->allocated_strings) {
    if (str_idx > 0 && str_idx <= strings_.size() &&
        strings_[str_idx - 1].function_index == ctx->function_index) {
      strings_[str_idx - 1].allocated = false;
      strings_[str_idx - 1].text.clear();
      strings_[str_idx - 1].function_index.reset();
    }
  }
  std::vector<uint8_t> eps_to_free;
  for (uint8_t ep_addr : ctx->allocations.endpoint_addrs) {
    uint8_t index = EpAddressToIndex(ep_addr);
    if (index < std::size(endpoint_map_) && endpoint_map_[index] == ctx->function_index) {
      endpoint_map_[index].reset();
      if (supports_dynamic_ep_sizing_ && index != 0 && index != 16) {
        eps_to_free.push_back(ep_addr);
      }
    }
  }
  ctx->allocations.interface_nums.clear();
  ctx->allocations.endpoint_addrs.clear();
  ctx->allocations.string_indices.clear();
  ctx->allocated_strings.clear();
  return eps_to_free;
}

void UsbPeripheral::RollbackAllocations(std::shared_ptr<AllocContext> ctx,
                                        fit::callback<void()> on_complete) {
  std::vector<uint8_t> eps_to_free;
  {
    fbl::AutoLock lock(&lock_);
    eps_to_free = RollbackAllocationsLocked(ctx);
  }
  if (eps_to_free.empty() || !dci_.is_valid()) {
    if (on_complete) {
      on_complete();
    }
    return;
  }

  struct RollbackState {
    size_t remaining;
    fit::callback<void()> on_complete;
  };
  auto state = std::make_shared<RollbackState>(RollbackState{
      .remaining = eps_to_free.size(),
      .on_complete = std::move(on_complete),
  });

  for (uint8_t ep_addr : eps_to_free) {
    dci_->FreeEndpoint(ep_addr).Then(
        [ep_addr,
         state](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::FreeEndpoint>& result) {
          if (!result.ok()) {
            if (!result.is_canceled()) {
              fdf::error("FreeEndpoint {:#x} failed in rollback (framework): {}", ep_addr,
                         result.status_string());
            }
          } else if (result->is_error()) {
            fdf::error("FreeEndpoint {:#x} failed in rollback (DCI error): {}", ep_addr,
                       zx_status_get_string(result->error_value()));
          }
          if (--state->remaining == 0 && state->on_complete) {
            state->on_complete();
          }
        });
  }
}

void UsbPeripheral::AllocResources(
    size_t function_index, uint8_t interface_count,
    std::vector<fuchsia_hardware_usb_function::EndpointResource> endpoints,
    std::vector<std::string> strings,
    fit::callback<void(zx::result<ResourceAllocations>)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);

  auto ctx = std::make_shared<AllocContext>();
  ctx->function_index = function_index;
  ctx->endpoints = std::move(endpoints);
  ctx->callback = std::move(callback);

  zx_status_t error_status = ZX_OK;
  {
    fbl::AutoLock lock(&lock_);

    if (IsStoppingOrClearingLocked() || function_index >= functions_.size() ||
        functions_[function_index] == nullptr) {
      error_status = ZX_ERR_BAD_STATE;
    } else {
      ctx->config_generation = config_generation_;
      ctx->release_generation = GetReleaseGenerationLocked(function_index);

      // Allocate interfaces
      for (uint8_t i = 0; i < interface_count; i++) {
        uint8_t intf_num;
        zx_status_t status = AllocInterfaceLocked(function_index, &intf_num);
        if (status != ZX_OK) {
          RollbackAllocationsLocked(ctx);
          error_status = status;
          break;
        }
        ctx->allocations.interface_nums.push_back(intf_num);
      }

      // Allocate strings
      if (error_status == ZX_OK) {
        for (const std::string& str : strings) {
          uint8_t str_idx;
          zx_status_t status = AllocStringDescLocked(function_index, str, &str_idx);
          if (status != ZX_OK) {
            RollbackAllocationsLocked(ctx);
            error_status = status;
            break;
          }
          ctx->allocations.string_indices.push_back(str_idx);
          ctx->allocated_strings.push_back(str_idx);
        }
      }
    }
  }

  if (error_status != ZX_OK) {
    ctx->callback(zx::error(error_status));
    return;
  }

  // Next, allocate endpoints asynchronously.
  AllocNextEndpoint(std::move(ctx));
}

void UsbPeripheral::AllocNextEndpoint(std::shared_ptr<AllocContext> ctx) {
  {
    fbl::AutoLock lock(&lock_);
    if (IsAllocCanceledLocked(ctx->function_index, ctx->config_generation,
                              ctx->release_generation)) {
      lock.release();
      auto callback = std::move(ctx->callback);
      RollbackAllocations(std::move(ctx),
                          [cb = std::move(callback)]() mutable { cb(zx::error(ZX_ERR_CANCELED)); });
      return;
    }
  }

  if (ctx->endpoint_index >= ctx->endpoints.size()) {
    ConnectEndpoints(std::move(ctx));
    return;
  }

  const size_t function_index = ctx->function_index;
  const uint64_t config_generation = ctx->config_generation;
  const uint64_t release_generation = ctx->release_generation;
  const auto& ep = ctx->endpoints[ctx->endpoint_index];
  const auto direction = ep.direction();
  const uint32_t max_packet_size = ep.max_packet_size();
  fidl::Arena arena;
  auto wire_ep_info = fidl::ToWire(arena, ep.ep_info());

  AllocEndpointAsync(
      function_index, config_generation, release_generation, direction, wire_ep_info,
      max_packet_size, [this, ctx = std::move(ctx)](zx::result<uint8_t> result) mutable {
        {
          fbl::AutoLock lock(&lock_);
          if (IsAllocCanceledLocked(ctx->function_index, ctx->config_generation,
                                    ctx->release_generation)) {
            if (result.is_ok()) {
              ctx->allocations.endpoint_addrs.push_back(result.value());
            }
            lock.release();
            auto callback = std::move(ctx->callback);
            RollbackAllocations(std::move(ctx), [cb = std::move(callback)]() mutable {
              cb(zx::error(ZX_ERR_CANCELED));
            });
            return;
          }
        }
        if (result.is_error()) {
          auto callback = std::move(ctx->callback);
          RollbackAllocations(std::move(ctx),
                              [cb = std::move(callback), err = result.error_value()]() mutable {
                                cb(zx::error(err));
                              });
          return;
        }
        ctx->allocations.endpoint_addrs.push_back(result.value());
        ctx->endpoint_index++;
        AllocNextEndpoint(std::move(ctx));
      });
}

void UsbPeripheral::ConnectEndpoints(std::shared_ptr<AllocContext> ctx) {
  ctx->connect_index = 0;
  ConnectNextEndpoint(std::move(ctx));
}

void UsbPeripheral::ConnectNextEndpoint(std::shared_ptr<AllocContext> ctx) {
  {
    fbl::AutoLock lock(&lock_);
    if (IsAllocCanceledLocked(ctx->function_index, ctx->config_generation,
                              ctx->release_generation)) {
      lock.release();
      auto callback = std::move(ctx->callback);
      RollbackAllocations(std::move(ctx),
                          [cb = std::move(callback)]() mutable { cb(zx::error(ZX_ERR_CANCELED)); });
      return;
    }
  }

  while (ctx->connect_index < ctx->endpoints.size() &&
         !ctx->endpoints[ctx->connect_index].endpoint().is_valid()) {
    ctx->connect_index++;
  }

  if (ctx->connect_index >= ctx->endpoints.size()) {
    ctx->callback(zx::ok(std::move(ctx->allocations)));
    return;
  }

  size_t i = ctx->connect_index;
  uint8_t ep_addr = ctx->allocations.endpoint_addrs[i];
  auto endpoint = std::move(ctx->endpoints[i].endpoint());
  ctx->connect_index++;

  ConnectToEndpoint(
      ep_addr, std::move(endpoint), [this, ctx = std::move(ctx)](zx_status_t status) mutable {
        {
          fbl::AutoLock lock(&lock_);
          if (IsAllocCanceledLocked(ctx->function_index, ctx->config_generation,
                                    ctx->release_generation)) {
            lock.release();
            auto callback = std::move(ctx->callback);
            RollbackAllocations(std::move(ctx), [cb = std::move(callback)]() mutable {
              cb(zx::error(ZX_ERR_CANCELED));
            });
            return;
          }
        }
        if (status != ZX_OK) {
          auto callback = std::move(ctx->callback);
          RollbackAllocations(std::move(ctx), [cb = std::move(callback), status]() mutable {
            cb(zx::error(status));
          });
          return;
        }
        ConnectNextEndpoint(std::move(ctx));
      });
}

void UsbPeripheral::InitInspect() {
  peripheral_state_node_ = usb_peripheral_node_.CreateLazyNode("peripheral_state", [this]() {
    inspect::Inspector inspector;
    auto& root = inspector.GetRoot();

    bool unconfiguring_functions = false;
    bool clear_in_progress = false;
    bool enumerating = false;
    uint64_t config_generation = 0;
    uint64_t unconfigure_all_count = 0;
    uint64_t unconfigure_all_error_count = 0;
    int64_t last_unconfigure_all_duration_ns = 0;
    int64_t max_unconfigure_all_duration_ns = 0;
    std::string device_state;
    size_t active_functions_count = 0;

    {
      fbl::AutoLock lock(&lock_);
      unconfiguring_functions = unconfiguring_functions_;
      clear_in_progress = clear_in_progress_;
      enumerating = connected_ && state_ != DeviceState::kHostConnected;
      config_generation = config_generation_;
      unconfigure_all_count = unconfigure_all_count_;
      unconfigure_all_error_count = unconfigure_all_error_count_;
      last_unconfigure_all_duration_ns = last_unconfigure_all_duration_ns_;
      max_unconfigure_all_duration_ns = max_unconfigure_all_duration_ns_;
      device_state = std::format("{}", state_);
      active_functions_count = active_functions_count_;
    }

    const uint64_t host_connect_count = dci_inspect_.connect_count();
    const uint64_t host_disconnect_count = dci_inspect_.disconnect_count();

    root.CreateBool("unconfiguring_functions", unconfiguring_functions, &inspector);
    root.CreateBool("clear_in_progress", clear_in_progress, &inspector);
    root.CreateBool("enumerating", enumerating, &inspector);
    root.CreateUint("config_generation", config_generation, &inspector);
    root.CreateUint("host_connect_count", host_connect_count, &inspector);
    root.CreateUint("host_disconnect_count", host_disconnect_count, &inspector);
    root.CreateUint("unconfigure_all_count", unconfigure_all_count, &inspector);
    root.CreateUint("unconfigure_all_error_count", unconfigure_all_error_count, &inspector);
    root.CreateInt("last_unconfigure_all_duration_ns", last_unconfigure_all_duration_ns,
                   &inspector);
    root.CreateInt("max_unconfigure_all_duration_ns", max_unconfigure_all_duration_ns, &inspector);
    root.CreateString("device_state", device_state, &inspector);
    root.CreateUint("active_functions_count", active_functions_count, &inspector);

    return fpromise::make_ok_promise(std::move(inspector));
  });

  functions_node_ = usb_peripheral_node_.CreateLazyNode("functions", [this]() {
    inspect::Inspector inspector;
    auto& root = inspector.GetRoot();

    struct FunctionInfo {
      std::string name;
      uint32_t interface_mask = 0;
      uint32_t num_interfaces = 0;
      bool registered = false;
      bool configured = false;
      bool unconfigure_in_flight = false;
      int64_t last_unconfigure_duration_ns = 0;
      uint64_t unconfigure_error_count = 0;
    };

    std::vector<FunctionInfo> function_infos;
    {
      fbl::AutoLock lock(&lock_);
      for (const auto& func : functions_) {
        if (!func) {
          continue;
        }
        FunctionInfo info;
        info.name = func->name();
        info.num_interfaces = func->num_interfaces();
        info.registered = func->is_registered_for_inspect();
        info.configured = func->is_configured();
        info.unconfigure_in_flight = func->is_unconfigure_in_flight();
        info.last_unconfigure_duration_ns = func->last_unconfigure_duration_ns();
        info.unconfigure_error_count = func->unconfigure_error_count();

        for (const auto& config : configurations_) {
          for (size_t i = 0; i < std::size(config.interface_map); i++) {
            if (config.interface_map[i] == func->function_index() && i < 32) {
              info.interface_mask |= (1u << i);
            }
          }
        }
        function_infos.push_back(std::move(info));
      }
    }

    for (const auto& func : function_infos) {
      auto fn_node = root.CreateChild(func.name);
      fn_node.CreateUint("interface_mask", func.interface_mask, &inspector);
      fn_node.CreateUint("num_interfaces", func.num_interfaces, &inspector);
      fn_node.CreateBool("registered", func.registered, &inspector);
      fn_node.CreateBool("configured", func.configured, &inspector);
      fn_node.CreateBool("unconfigure_in_flight", func.unconfigure_in_flight, &inspector);
      fn_node.CreateInt("last_unconfigure_duration_ns", func.last_unconfigure_duration_ns,
                        &inspector);
      fn_node.CreateUint("unconfigure_error_count", func.unconfigure_error_count, &inspector);
      inspector.emplace(std::move(fn_node));
    }

    return fpromise::make_ok_promise(std::move(inspector));
  });
}

void UsbPeripheral::InitializeDciAsync(usb_peripheral_config::Config config) {
  dci_->GetHardwareInfo().Then(
      [this, config = std::move(config)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::GetHardwareInfo>&
              result) mutable {
        if (!result.ok()) {
          if (result.status() == ZX_ERR_NOT_SUPPORTED) {
            fdf::info("DCI driver does not support GetHardwareInfo, falling back to legacy mode");
            CompleteInit(std::move(config));
            return;
          }
          fdf::error("GetHardwareInfo failed (framework): {}", result.status_string());
          intf_srv_.Stop();
          CompleteStart(zx::error(result.status()));
          return;
        }
        if (result->is_error()) {
          if (result->error_value() == ZX_ERR_NOT_SUPPORTED) {
            fdf::info("DCI driver does not support GetHardwareInfo, falling back to legacy mode");
            CompleteInit(std::move(config));
            return;
          }
          fdf::error("GetHardwareInfo failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          intf_srv_.Stop();
          CompleteStart(zx::error(result->error_value()));
          return;
        }

        const auto& info = result->value()->info;
        const bool has_dynamic_ep_sizing = info.has_supports_dynamic_ep_sizing();
        {
          fbl::AutoLock lock(&lock_);
          has_dci_hardware_info_ = true;

          if (has_dynamic_ep_sizing) {
            supports_dynamic_ep_sizing_ = info.supports_dynamic_ep_sizing();
          }

          if (info.has_endpoints() && !info.endpoints().empty()) {
            for (const auto& ep : info.endpoints()) {
              DciEndpointInfo local_ep;
              if (!ep.has_ep_address()) {
                fdf::error("DCI endpoint info missing address, ignoring");
                continue;
              }
              uint8_t ep_addr = ep.ep_address();
              uint8_t ep_index = EpAddressToIndex(ep_addr);
              if (ep_index == 0 || ep_index == 16 || ep_index >= USB_MAX_EPS) {
                fdf::error("DCI reported invalid endpoint address {:#x}, ignoring", ep_addr);
                continue;
              }
              local_ep.ep_address = ep_addr;
              if (ep.has_supported_types()) {
                for (const auto& type_info : ep.supported_types()) {
                  if (!type_info.has_endpoint_type() || !type_info.has_max_packet_size_limit()) {
                    continue;
                  }
                  DciSupportedEndpointInfo st{
                      .endpoint_type = type_info.endpoint_type(),
                      .max_packet_size_limit = type_info.max_packet_size_limit(),
                      .min_lead_time =
                          type_info.has_min_lead_time() ? type_info.min_lead_time() : 0,
                  };
                  local_ep.supported_types.push_back(st);
                }
              }
              dci_endpoints_.push_back(local_ep);
            }
          }
        }

        hardware_info_node_ =
            usb_peripheral_node_.CreateLazyNode("hardware_info", [this, has_dynamic_ep_sizing]() {
              inspect::Inspector inspector;
              auto& root = inspector.GetRoot();
              fbl::AutoLock lock(&lock_);
              if (has_dynamic_ep_sizing) {
                root.CreateBool("supports_dynamic_ep_sizing", supports_dynamic_ep_sizing_,
                                &inspector);
              }
              for (const auto& ep : dci_endpoints_) {
                uint32_t max_packet_limit_overall = 0;
                std::string types_str;
                for (const auto& st : ep.supported_types) {
                  if (st.max_packet_size_limit > max_packet_limit_overall) {
                    max_packet_limit_overall = st.max_packet_size_limit;
                  }
                  if (!types_str.empty()) {
                    types_str += ", ";
                  }
                  types_str += EndpointTypeToString(st.endpoint_type);
                }
                auto ep_node = root.CreateChild(std::format("ep_{:#04x}", ep.ep_address));
                ep_node.CreateUint("max_packet_size_limit", max_packet_limit_overall, &inspector);
                ep_node.CreateString("supported_types", types_str, &inspector);
                inspector.emplace(std::move(ep_node));
              }
              return fpromise::make_ok_promise(std::move(inspector));
            });

        CompleteInit(std::move(config));
      });
}

bool UsbPeripheral::ValidateEndpoint(size_t function_index, uint8_t ep_address) const {
  std::optional<uint8_t> index = TryEndpointAddressToIndex(ep_address);
  if (!index.has_value() || *index == 0 || *index == 16) {
    return false;
  }
  fbl::AutoLock lock(&lock_);
  return endpoint_map_[*index] == function_index;
}

zx_status_t UsbPeripheral::GetDescriptor(uint8_t request_type, uint16_t value, uint16_t index,
                                         void* buffer, size_t length, size_t* out_actual) {
  TRACE_DURATION("usb-peripheral", __func__, "request_type", request_type, "value", value, "index",
                 index);
  if (usb_request_type(request_type) != fdescriptor::RequestType::kStandard) {
    fdf::debug("Unsupported request type: {}", request_type);
    return ZX_ERR_NOT_SUPPORTED;
  }

  fbl::AutoLock lock(&lock_);

  auto desc_type = usb_descriptor_type_from_w_value(value);
  if (desc_type == fdescriptor::DescriptorType::kDevice && index == 0 &&
      usb_descriptor_index_from_w_value(value) == 0) {
    if (device_desc_.b_length == 0) {
      fdf::error("Device descriptor not set");
      return ZX_ERR_INTERNAL;
    }
    length = std::min(length, sizeof(device_desc_));
    memcpy(buffer, &device_desc_, length);
    *out_actual = length;
    return ZX_OK;
  } else if ((desc_type == fdescriptor::DescriptorType::kConfiguration ||
              desc_type == fdescriptor::DescriptorType::kOtherSpeedConfiguration) &&
             index == 0) {
    index = usb_descriptor_index_from_w_value(value);
    if (index >= configurations_.size()) {
      fdf::error("Invalid configuration index: {}", index);
      return ZX_ERR_INVALID_ARGS;
    }
    auto& config_desc = configurations_[index].config_desc;
    if (config_desc.size() == 0) {
      fdf::error("Configuration descriptor not set");
      return ZX_ERR_INTERNAL;
    }
    auto desc_length = config_desc.size();
    length = std::min(length, desc_length);
    memcpy(buffer, config_desc.data(), length);
    if (desc_type == fdescriptor::DescriptorType::kOtherSpeedConfiguration && length >= 2) {
      static_cast<uint8_t*>(buffer)[1] =
          fidl::ToUnderlying(fdescriptor::DescriptorType::kOtherSpeedConfiguration);
    }
    *out_actual = length;
    return ZX_OK;
  } else if (desc_type == fdescriptor::DescriptorType::kString) {
    uint8_t desc[255];
    auto* header = reinterpret_cast<usb_descriptor_header_t*>(desc);
    header->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kString);

    auto string_index = usb_descriptor_index_from_w_value(value);
    if (string_index == 0) {
      // special case - return language list
      header->b_length = 4;
      desc[2] = 0x09;  // language ID
      desc[3] = 0x04;
    } else {
      // String indices are 1-based.
      string_index--;
      if (string_index >= strings_.size()) {
        fdf::error("UsbPeripheral::GetDescriptor: Invalid string index: {} strings_.size()={}",
                   string_index, strings_.size());
        return ZX_ERR_INVALID_ARGS;
      }
      const char* string = strings_[string_index].text.c_str();
      unsigned index = 2;

      // convert ASCII to UTF16
      if (string) {
        while (*string && index < sizeof(desc) - 2) {
          desc[index++] = *string++;
          desc[index++] = 0;
        }
      }
      header->b_length = static_cast<uint8_t>(index);
    }

    length = std::min<size_t>(header->b_length, length);
    memcpy(buffer, desc, length);
    *out_actual = length;
    return ZX_OK;
  } else if (desc_type == fdescriptor::DescriptorType::kDeviceQualifier) {
    if (device_desc_.b_length == 0) {
      fdf::error("Device descriptor not set");
      return ZX_ERR_INTERNAL;
    }
    usb_device_qualifier_descriptor_t qualifier = {};
    // The first 8 bytes of usb_device_descriptor_t and usb_device_qualifier_descriptor_t match.
    // Bytes 9 and 10 (b_num_configurations and b_reserved) are set explicitly below.
    memcpy(&qualifier, &device_desc_, 8);
    qualifier.b_length = sizeof(usb_device_qualifier_descriptor_t);
    qualifier.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDeviceQualifier);
    // TODO(b/459580056): Replace the following WAR with a correct solution.
    qualifier.b_num_configurations = device_desc_.b_num_configurations;
    qualifier.b_reserved = 0;

    length = std::min(length, sizeof(usb_device_qualifier_descriptor_t));
    memcpy(buffer, &qualifier, length);
    *out_actual = length;
    return ZX_OK;
  } else if (desc_type == fdescriptor::DescriptorType::kBos && (value & 0xFF) == 0 && index == 0) {
    // USB 2.0 devices (bcdUSB < USB_2_0_1) without BOS capabilities must stall GET_DESCRIPTOR(BOS).
    if (le16toh(device_desc_.bcd_usb) < USB_2_0_1) {
      fdf::debug("BOS descriptor unsupported for bcd_usb < {:#x}: {:#x}", USB_2_0_1,
                 le16toh(device_desc_.bcd_usb));
      return ZX_ERR_NOT_SUPPORTED;
    }
    usb_bos_descriptor_t bos{
        .b_length = sizeof(usb_bos_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kBos),
        .w_total_length = htole16(sizeof(usb_bos_descriptor_t)),
        .b_num_device_caps = 0,  // No device capabilities.
    };
    length = std::min(length, sizeof(usb_bos_descriptor_t));
    memcpy(buffer, &bos, length);
    *out_actual = length;
    return ZX_OK;
  }

  fdf::debug("Unsupported value: {:#x} index: {}", value, index);
  return ZX_ERR_NOT_SUPPORTED;
}

// This is called by the DCI driver (via a SETUP request) when the USB host selects a configuration
// (e.g. SET_CONFIGURATION).
void UsbPeripheral::SetConfiguration(uint8_t configuration,
                                     fit::callback<void(zx_status_t)> completer) {
  TRACE_DURATION("usb-peripheral", __func__, "configuration", configuration);
  // TODO(b/355271738): Logs added to debug b/355271738. Remove when fixed.
  fdf::info("Configuration {}", configuration);

  std::vector<std::shared_ptr<UsbFunction>> functions_to_configure;
  usb_speed_t speed = 0;
  zx_status_t immediate_error = ZX_OK;
  {
    fbl::AutoLock lock(&lock_);
    if (IsStoppingOrClearingLocked()) {
      fdf::warn("SetConfiguration({}) rejected: peripheral is stopping or clearing (state={}).",
                configuration, state_);
      immediate_error = ZX_ERR_BAD_STATE;
    } else if (configuration > configurations_.size()) {
      fdf::error("Invalid configuration value: {} (max {})", configuration, configurations_.size());
      immediate_error = ZX_ERR_INVALID_ARGS;
    } else if (unconfiguring_functions_ || configuring_functions_) {
      fdf::info("SetConfiguration({}) deferred: function {}configure in flight.", configuration,
                unconfiguring_functions_ ? "un" : "");
      fit::callback<void(zx_status_t)> canceled_completer;
      if (pending_set_configuration_.has_value()) {
        canceled_completer = std::move(pending_set_configuration_->completer);
      }
      pending_set_configuration_ = PendingSetConfiguration{
          .configuration = configuration,
          .completer = std::move(completer),
      };
      lock.release();
      if (canceled_completer) {
        canceled_completer(ZX_ERR_CANCELED);
      }
      return;
    } else {
      // Configure/unconfigure all functions in parallel and wait for completion.
      //
      // If any function fails to configure, we report the first error we see
      // back to the caller via `completer`.
      for (const auto& config : configurations_) {
        for (auto function_index : config.functions) {
          if (function_index >= functions_.size()) {
            fdf::error("Function index {} out of bounds (size {})", function_index,
                       functions_.size());
            immediate_error = ZX_ERR_INVALID_ARGS;
            break;
          }
          if (functions_[function_index] == nullptr) {
            fdf::error("Function index {} is cleared", function_index);
            immediate_error = ZX_ERR_BAD_STATE;
            break;
          }
          functions_to_configure.push_back(functions_[function_index]);
        }
        if (immediate_error != ZX_OK) {
          break;
        }
      }
      if (immediate_error == ZX_OK) {
        configuring_functions_ = true;
        speed = speed_;
      }
    }
  }

  if (immediate_error != ZX_OK) {
    completer(immediate_error);
    return;
  }

  auto start_configure = [this, configuration, speed,
                          functions_to_configure = std::move(functions_to_configure),
                          completer = std::move(completer)]() mutable {
    // Configure/unconfigure all functions in parallel and outside the lock.
    std::vector<fpromise::promise<void, zx_status_t>> promises;
    promises.reserve(functions_to_configure.size());
    for (const std::shared_ptr<UsbFunction>& function : functions_to_configure) {
      fpromise::bridge<void, zx_status_t> bridge;
      bool config_match = (configuration > 0) && (function->configuration() == (configuration - 1));
      if (config_match) {
        function->Configure(speed,
                            [completer = std::move(bridge.completer)](zx_status_t status) mutable {
                              if (status == ZX_OK) {
                                completer.complete_ok();
                              } else {
                                completer.complete_error(status);
                              }
                            });
      } else {
        function->Unconfigure([completer = std::move(bridge.completer)](zx_status_t) mutable {
          // Intentionally ignore unconfigure errors on non-matching functions so a failing
          // unconfigure in an inactive configuration does not block activating the new one.
          completer.complete_ok();
        });
      }
      promises.push_back(bridge.consumer.promise_or(fpromise::error(ZX_ERR_CANCELED)));
    }

    auto join_task =
        fpromise::join_promise_vector(std::move(promises))
            .then([this, configuration, completer = std::move(completer)](
                      fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>&
                          results) mutable {
              zx_status_t final_status = ZX_OK;
              if (results.is_ok()) {
                for (auto& res : results.value()) {
                  if (res.is_error()) {
                    final_status = res.error();
                    fdf::error("Failed to set configuration: {}",
                               zx_status_get_string(final_status));
                    break;
                  }
                }
              } else {
                final_status = ZX_ERR_CANCELED;
              }

              std::vector<uint8_t> eps_to_clear;
              std::set<uint8_t> previously_stalled_eps;
              {
                fbl::AutoLock lock(&lock_);
                if (IsStoppingOrClearingLocked() || unconfiguring_functions_) {
                  final_status = ZX_ERR_CANCELED;
                } else if (final_status == ZX_OK) {
                  configuration_ = configuration;
                  dci_inspect_.RecordSetConfiguration(configuration);

                  // USB 2.0 § 9.4.7: SetConfiguration resets the halt status and data toggle of
                  // each endpoint to not halted. Collect both active function endpoints and
                  // previously stalled endpoints to ensure hardware state is cleared.
                  for (uint8_t ep : stalled_eps_) {
                    eps_to_clear.push_back(ep);
                    previously_stalled_eps.insert(ep);
                  }
                  ClearAllStalledEpsLocked();

                  for (size_t ep_idx = 1; ep_idx < std::size(endpoint_map_); ++ep_idx) {
                    if (endpoint_map_[ep_idx].has_value()) {
                      uint8_t ep_addr = EpIndexToAddress(static_cast<uint8_t>(ep_idx));
                      if (std::ranges::find(eps_to_clear, ep_addr) == eps_to_clear.end()) {
                        eps_to_clear.push_back(ep_addr);
                      }
                    }
                  }

                  // USB 2.0 § 9.4.7: SetConfiguration also selects default alternate setting 0
                  // for each interface.
                  if (configuration_ > 0 && configuration_ <= configurations_.size()) {
                    std::fill(std::begin(configurations_[configuration_ - 1].alternate_setting),
                              std::end(configurations_[configuration_ - 1].alternate_setting), 0);
                  }
                }
              }

              // Keep configuring_functions_ = true and pending_set_configuration_ intact until
              // ClearEndpointStalls finishes so overlapping SetConfiguration calls stay serialized
              // and disconnects/teardowns can cancel pending_set_configuration_.
              auto finalize = [this, completer = std::move(completer), final_status]() mutable {
                zx_status_t status = final_status;
                std::optional<PendingSetConfiguration> next_set_config;
                fit::callback<void(zx_status_t)> canceled_next_completer;
                {
                  fbl::AutoLock lock(&lock_);
                  configuring_functions_ = false;
                  if (IsStoppingOrClearingLocked() || unconfiguring_functions_) {
                    status = ZX_ERR_CANCELED;
                    if (pending_set_configuration_.has_value()) {
                      canceled_next_completer = std::move(pending_set_configuration_->completer);
                      pending_set_configuration_.reset();
                    }
                  } else if (pending_set_configuration_.has_value()) {
                    next_set_config = std::move(pending_set_configuration_);
                    pending_set_configuration_.reset();
                  }
                }
                completer(status);
                if (canceled_next_completer) {
                  canceled_next_completer(ZX_ERR_CANCELED);
                }
                if (next_set_config.has_value()) {
                  SetConfiguration(next_set_config->configuration,
                                   std::move(next_set_config->completer));
                }
              };

              if (final_status == ZX_OK && !eps_to_clear.empty()) {
                ClearEndpointStalls(std::move(eps_to_clear), std::move(previously_stalled_eps),
                                    std::move(finalize));
                return;
              }
              finalize();
            });

    executor_->schedule_task(std::move(join_task).wrap_with(scope_));
  };

  RunOnDispatcher(std::move(start_configure));
}

void UsbPeripheral::SetInterface(uint8_t interface, uint8_t alt_setting,
                                 fit::callback<void(zx_status_t)> completer) {
  TRACE_DURATION("usb-peripheral", __func__, "interface", interface, "alt_setting", alt_setting);

  std::shared_ptr<UsbFunction> function;
  uint8_t target_config = 0;
  {
    fbl::AutoLock lock(&lock_);
    if (IsStoppingOrClearingLocked() || unconfiguring_functions_) {
      fdf::debug("SetInterface rejected during teardown (state={})", state_);
      completer(ZX_ERR_NOT_SUPPORTED);
      return;
    }
    if (configuration_ == 0) {
      fdf::error("SetInterface called before device is configured");
      completer(ZX_ERR_BAD_STATE);
      return;
    }
    if (configuration_ > configurations_.size()) {
      fdf::error("SetInterface: invalid configuration_ {}", configuration_);
      completer(ZX_ERR_BAD_STATE);
      return;
    }
    target_config = configuration_;
    const auto& configuration = configurations_[configuration_ - 1];
    if (interface >= std::size(configuration.interface_map)) {
      fdf::error("Invalid interface index: {}", interface);
      completer(ZX_ERR_OUT_OF_RANGE);
      return;
    }

    auto function_index = configuration.interface_map[interface];
    if (function_index.has_value()) {
      if (function_index.value() >= functions_.size()) {
        fdf::error("SetInterface: function_index {} out of bounds", function_index.value());
        completer(ZX_ERR_BAD_STATE);
        return;
      }
      function = functions_[function_index.value()];
    }
  }

  if (function) {
    auto start_set_interface = [this, function = std::move(function), interface, alt_setting,
                                target_config, completer = std::move(completer)]() mutable {
      auto func_idx = function->function_index();
      fpromise::bridge<zx_status_t, void> bridge;
      function->SetInterface(interface, alt_setting,
                             [completer = std::move(bridge.completer)](zx_status_t status) mutable {
                               completer.complete_ok(status);
                             });

      auto task =
          bridge.consumer.promise_or(fpromise::ok(ZX_ERR_CANCELED))
              .then([this, function, interface, alt_setting, target_config, func_idx,
                     completer = std::move(completer)](
                        fpromise::result<zx_status_t, void>& result) mutable {
                zx_status_t status = result.is_ok() ? result.value() : ZX_ERR_CANCELED;
                if (status == ZX_OK) {
                  // USB 2.0 § 9.4.5: A SetInterface request for an interface resets the halt
                  // status and data toggle sequence to 0 for each endpoint associated with that
                  // interface. Query descriptor endpoints outside lock_ to avoid holding lock_
                  // during descriptor traversal.
                  std::optional<std::vector<uint8_t>> iface_eps =
                      function->GetEndpointsForInterface(interface, alt_setting);

                  std::vector<uint8_t> eps_to_clear;
                  std::set<uint8_t> previously_stalled_eps;
                  {
                    fbl::AutoLock lock(&lock_);
                    if (configuration_ == target_config && configuration_ > 0 &&
                        configuration_ <= configurations_.size()) {
                      configurations_[configuration_ - 1].alternate_setting[interface] =
                          alt_setting;

                      if (iface_eps.has_value()) {
                        // Descriptors are present. Unconditionally clear stalls and reset data
                        // toggles for all endpoints associated with this specific interface and
                        // alternate setting.
                        eps_to_clear = std::move(*iface_eps);
                      } else {
                        // Fallback ONLY if descriptors are genuinely missing (e.g. mock test
                        // functions). Start from ep_idx = 1 since Endpoint 0 (control pipe) is
                        // never assigned to functions.
                        for (size_t ep_idx = 1; ep_idx < std::size(endpoint_map_); ++ep_idx) {
                          if (endpoint_map_[ep_idx] == func_idx) {
                            uint8_t ep_addr = EpIndexToAddress(static_cast<uint8_t>(ep_idx));
                            eps_to_clear.push_back(ep_addr);
                          }
                        }
                      }
                      // Erase each endpoint from stalled_eps_ under lock_ before calling DCI so
                      // USB 2.0 § 9.4.5 protocol halt state is cleared even if DCI fails.
                      for (uint8_t ep_addr : eps_to_clear) {
                        if (stalled_eps_.contains(ep_addr)) {
                          previously_stalled_eps.insert(ep_addr);
                        }
                        ClearStalledEpLocked(ep_addr);
                      }
                    }
                  }
                  if (!eps_to_clear.empty()) {
                    ClearEndpointStalls(std::move(eps_to_clear), std::move(previously_stalled_eps),
                                        [completer = std::move(completer), status]() mutable {
                                          completer(status);
                                        });
                    return;
                  }
                }
                completer(status);
              });

      executor_->schedule_task(std::move(task).wrap_with(scope_));
    };

    RunOnDispatcher(std::move(start_set_interface));
    return;
  }

  fdf::error("Function does not exist");
  completer(ZX_ERR_NOT_SUPPORTED);
}

zx::result<size_t> UsbPeripheral::AddFunction(UsbConfiguration& config, FunctionDescriptor desc) {
  TRACE_DURATION("usb-peripheral", __func__);
  ZX_ASSERT(state_ == DeviceState::kNoConfiguration);

  auto function_index = functions_.size();
  auto* func_ptr =
      new UsbFunction(function_index, this, desc, config.index, config_generation_, dispatcher());
  auto deleter = [dispatcher = dispatcher()](UsbFunction* ptr) {
    fdf_dispatcher_t* current = fdf_dispatcher_get_current_dispatcher();
    bool on_dispatcher = (current && fdf_dispatcher_get_async_dispatcher(current) == dispatcher) ||
                         (!current && async_get_default_dispatcher() == dispatcher);
    if (on_dispatcher) {
      delete ptr;
    } else {
      auto task_ptr = std::unique_ptr<UsbFunction>(ptr);
      if (zx_status_t status = async::PostTask(
              dispatcher, [task_ptr = std::move(task_ptr)]() mutable { task_ptr.reset(); });
          status != ZX_OK) {
        // If PostTask fails, the callback closure is dropped and destroyed, which deletes the
        // captured task_ptr on the current thread as fallback.
      }
    }
  };
  std::shared_ptr<UsbFunction> function(func_ptr, std::move(deleter));
  functions_.emplace_back(std::move(function));

  config.functions.push_back(function_index);
  return zx::ok(function_index);
}

void UsbPeripheral::ClearFunctions(std::optional<fit::callback<void()>> callback,
                                   bool stopping_driver) {
  TRACE_DURATION("usb-peripheral", __func__);
  fdf::debug("{}", __func__);

  bool no_config_stop = false;
  bool already_clearing = false;
  fit::callback<void()> immediate_callback;
  fit::callback<void(zx_status_t)> canceled_completer;
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure;
  std::vector<fit::callback<void()>> immediate_callbacks;
  {
    fbl::AutoLock lock(&lock_);
    DeviceState prev_state = state_;
    if (stopping_driver) {
      SetStateLocked(DeviceState::kStoppingDriver);
      if (prev_state == DeviceState::kNoConfiguration && !clear_in_progress_) {
        no_config_stop = true;
        if (callback) {
          immediate_callback = std::move(*callback);
        }
      }
    }
    if (!no_config_stop) {
      ClearAllStalledEpsLocked();
      if (callback) {
        on_all_functions_cleared_.emplace_back(std::move(*callback), lock_);
      }
      if (clear_in_progress_ || prev_state == DeviceState::kClearingFunctions ||
          prev_state == DeviceState::kStoppingDriver) {
        fdf::info("Already in process of clearing the functions (state={})", state_);
        already_clearing = true;
      } else {
        if (!stopping_driver) {
          fdf::info(
              "UsbPeripheral::ClearFunctions: starting teardown (state from {} to kClearingFunctions)",
              state_);
          SetStateLocked(DeviceState::kClearingFunctions);
        }
        clear_in_progress_ = true;
        if (pending_set_configuration_.has_value()) {
          canceled_completer = std::move(pending_set_configuration_->completer);
          pending_set_configuration_.reset();
        }
        std::vector<std::weak_ptr<UsbFunction>> to_teardown;
        for (const std::shared_ptr<UsbFunction>& function : functions_) {
          if (function) {
            to_teardown.push_back(function);
            fdf::info("UsbPeripheral::ClearFunctions: tearing down function {}",
                      function->function_index());
          }
        }
        configuration_ = 0;
        // Cooperative teardown: unconfigure each function before stopping the controller and
        // removing child nodes.
        functions_to_unconfigure = BeginUnconfigureFunctionsLocked(
            [this, to_teardown = std::move(to_teardown)]() mutable {
              fdf::info("All functions logical teardown complete. Stopping controller.");
              CompleteFunctionsTeardown(std::move(to_teardown));
            },
            /*prioritize_callback=*/false, &immediate_callbacks);
      }
    }
  }

  if (canceled_completer) {
    canceled_completer(ZX_ERR_CANCELED);
  }

  if (no_config_stop) {
    if (immediate_callback) {
      immediate_callback();
    }
    return;
  }

  if (already_clearing) {
    CheckAllFunctionsCleared();
    return;
  }

  ScheduleUnconfigureBatch(std::move(functions_to_unconfigure), std::move(immediate_callbacks));
}

void UsbPeripheral::CompleteFunctionsTeardown(std::vector<std::weak_ptr<UsbFunction>> to_teardown) {
  StopController([this, to_teardown = std::move(to_teardown)](zx_status_t status) mutable {
    if (status != ZX_OK) {
      fdf::error("Failed to stop controller during teardown: {}", zx_status_get_string(status));
    }

    std::vector<UsbConfiguration> old_configurations;
    std::vector<StringDescriptor> old_strings;
    std::vector<uint8_t> endpoints_to_cancel;
    fit::callback<void(zx_status_t)> canceled_completer;
    {
      fbl::AutoLock lock(&lock_);
      if (pending_set_configuration_.has_value()) {
        canceled_completer = std::move(pending_set_configuration_->completer);
        pending_set_configuration_.reset();
      }
      old_configurations = std::move(configurations_);
      configurations_.clear();
      for (size_t i = 0; i < std::size(endpoint_map_); i++) {
        if (endpoint_map_[i].has_value() && i != 0 && i != 16) {
          endpoints_to_cancel.push_back(EpIndexToAddress(static_cast<uint8_t>(i)));
        }
        endpoint_map_[i].reset();
      }
      ClearAllStalledEpsLocked();
      old_strings = std::move(strings_);
      strings_.clear();
    }

    if (canceled_completer) {
      canceled_completer(ZX_ERR_CANCELED);
    }

    auto finish_removal = [this, to_teardown = std::move(to_teardown)]() {
      // Request removal (unlocked).
      for (const std::weak_ptr<UsbFunction>& weak_function : to_teardown) {
        if (std::shared_ptr<UsbFunction> function = weak_function.lock()) {
          fdf::info("UsbPeripheral: Requesting removal for function index {}",
                    function->function_index());
          function->RequestRemoval();
        }
      }

      // If no functions remain (e.g. to_teardown was empty or all functions were already unbound),
      // trigger completion immediately.
      {
        fbl::AutoLock lock(&lock_);
        clear_in_progress_ = false;
        if (HasActiveFunctionsLocked()) {
          return;
        }
      }
      CheckAllFunctionsCleared();
    };

    if (endpoints_to_cancel.empty() || !dci_.is_valid()) {
      finish_removal();
      return;
    }

    // Cancel requests on all endpoints that were allocated to functions.
    // EP0 is managed directly by the controller driver and is reset in StopController().
    // We avoid sweeping unallocated endpoints because controller drivers like dwc3 return
    // ZX_ERR_INVALID_ARGS when CancelAll is called on endpoints that are not allocated.
    struct CancelState {
      size_t remaining;
      fit::callback<void()> on_complete;
    };
    auto cancel_state = std::make_shared<CancelState>(CancelState{
        .remaining = endpoints_to_cancel.size(),
        .on_complete = std::move(finish_removal),
    });
    for (uint8_t ep_address : endpoints_to_cancel) {
      UsbDciCancelAll(ep_address, [cancel_state](zx_status_t) {
        if (--cancel_state->remaining == 0 && cancel_state->on_complete) {
          cancel_state->on_complete();
        }
      });
    }
  });
}

void UsbPeripheral::CheckAllFunctionsCleared() {
  std::vector<UnlockedCallback> callbacks;
  bool send_event = false;
  {
    fbl::AutoLock lock(&lock_);
    if (HasActiveFunctionsLocked() || clear_in_progress_) {
      return;
    }
    functions_.clear();
    resource_release_generations_.clear();
    config_generation_++;  // Increment configuration generation fence.
    if (state_ != DeviceState::kStoppingDriver) {
      if (configurations_.empty() || !on_all_functions_cleared_.empty()) {
        SetStateLocked(DeviceState::kNoConfiguration);
      } else if (state_ != DeviceState::kUnregisteringFunction) {
        SetStateLocked(DeviceState::kWaitForFunctionBind);
      }
    }
    if (listener_.is_valid()) {
      send_event = true;
    }
    callbacks = std::move(on_all_functions_cleared_);
    on_all_functions_cleared_.clear();
  }

  if (send_event) {
    fdf::info("UsbPeripheral: Sending FunctionsCleared event");
    if (fidl::Status status = listener_->FunctionsCleared(); !status.ok()) {
      fdf::error("Failed to send FunctionsCleared request: {}", status.status_string());
    }
  }

  for (auto& callback : callbacks) {
    callback();
  }
}

void UsbPeripheral::FunctionCleared(size_t function_index, uint64_t config_generation) {
  // Note: When a function's node unbinds (`OnNodeControllerUnbound`), `CloseFunctionInterface()`
  // is called prior to `FunctionCleared()`, which invokes `FunctionUnregistered()` to transition
  // the peripheral through `kUnregisteringFunction`, drain `SetConfigured(false)` across remaining
  // functions, and stop the controller.
  std::shared_ptr<UsbFunction> deferred_destroy;

  {
    fbl::AutoLock lock(&lock_);

    fdf::info("UsbPeripheral: FunctionCleared called for index {} (generation {}).", function_index,
              config_generation);

    if (config_generation < config_generation_) {
      fdf::info(
          "UsbPeripheral: Discarding stale unbind callback from old config generation {} (current {})",
          config_generation, config_generation_);
      return;
    }

    if (function_index < functions_.size() && functions_[function_index] != nullptr) {
      fdf::info("UsbPeripheral: Removing function object for index {} from active list.",
                function_index);
      deferred_destroy = std::move(functions_[function_index]);
      functions_[function_index] = nullptr;
      ReleaseResourcesLocked(function_index);
    }
  }

  CheckAllFunctionsCleared();
}

zx_status_t UsbPeripheral::AddFunctionDevices() {
  TRACE_DURATION("usb-peripheral", __func__);
  fdf::debug("{}", __func__);
  for (const auto& configuration : configurations_) {
    for (auto function_index : configuration.functions) {
      if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
        continue;
      }
      auto& function = GetFunction(function_index);
      zx::result result = function.AddChild(child_.node_, incoming_, outgoing());
      if (result.is_ok()) {
        IncrementActiveFunctionsLocked();
      } else if (result.status_value() != ZX_ERR_ALREADY_BOUND) {
        fdf::error("Failed to add child {}: {}; Continuing on to next.", function.name(), result);
      }
    }
  }

  return ZX_OK;
}

void UsbPeripheral::DispatchControlToFunctions(
    const fdescriptor::wire::UsbSetup& setup, std::vector<uint8_t> write_data,
    std::vector<std::shared_ptr<UsbFunction>> functions, size_t index, bool is_device_recipient,
    fit::callback<void(zx::result<std::vector<uint8_t>>)> completer) {
  while (index < functions.size() && !functions[index]) {
    ++index;
  }
  if (index >= functions.size()) {
    if (is_device_recipient) {
      fdf::debug(
          "CommonControl: USB_RECIP_DEVICE request {:#02X} (req: {:#02X}) not handled by any function",
          setup.bm_request_type, setup.b_request);
    }
    completer(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }

  ZX_DEBUG_ASSERT(OnDispatcher());

  std::shared_ptr<UsbFunction> function = functions[index];
  std::vector<uint8_t> next_write_data;
  if (is_device_recipient && index + 1 < functions.size()) {
    next_write_data = write_data;
  }
  fpromise::bridge<zx::result<std::vector<uint8_t>>, void> bridge;
  function->Control(
      setup, write_data,
      [completer = std::move(bridge.completer)](zx::result<std::vector<uint8_t>> result) mutable {
        completer.complete_ok(std::move(result));
      });

  auto task =
      bridge.consumer.promise_or(fpromise::ok(zx::error(ZX_ERR_CANCELED)))
          .then([this, setup, write_data = std::move(next_write_data),
                 functions = std::move(functions), index, is_device_recipient,
                 completer = std::move(completer)](
                    fpromise::result<zx::result<std::vector<uint8_t>>, void>& res) mutable {
            zx::result<std::vector<uint8_t>> result =
                res.is_ok() ? std::move(res.value()) : zx::error(ZX_ERR_CANCELED);
            if (result.is_ok() || !is_device_recipient) {
              completer(std::move(result));
              return;
            }
            DispatchControlToFunctions(setup, std::move(write_data), std::move(functions),
                                       index + 1, is_device_recipient, std::move(completer));
          });
  executor_->schedule_task(std::move(task).wrap_with(scope_));
}

void UsbPeripheral::CommonControl(const fdescriptor::wire::UsbSetup& setup,
                                  std::span<const uint8_t> write_buffer,
                                  fit::callback<void(zx::result<std::vector<uint8_t>>)> completer) {
  uint8_t request_type = setup.bm_request_type;
  uint8_t direction = request_type & fdescriptor::kEndpointDirectionMask;
  uint8_t request = setup.b_request;
  uint16_t value = le16toh(setup.w_value);
  uint16_t index = le16toh(setup.w_index);
  uint16_t length = le16toh(setup.w_length);

  TRACE_DURATION("usb-peripheral", __func__, "request_type", request_type, "value", value, "index",
                 index);

  if (direction == fdescriptor::EndpointDirection::kOut && length > write_buffer.size()) {
    fdf::warn("CommonControl: write buffer too small (length: {}, buffer size: {})", length,
              write_buffer.size());
    completer(zx::error(ZX_ERR_BUFFER_TOO_SMALL));
    return;
  }
  if (write_buffer.size() > 0 && write_buffer.data() == nullptr) {
    fdf::error("CommonControl: write buffer data is null but size is {}", write_buffer.size());
    completer(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  fdf::debug("usb_dev_control type={:#02X}, req={}, value={}, index={}, length={}", request_type,
             request, value, index, length);

  switch (request_type & fdescriptor::kRequestRecipientMask) {
    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kDevice): {
      // handle standard device requests
      if (request_type == kStandardDeviceIn &&
          request == fdescriptor::StandardRequest::kGetDescriptor) {
        std::vector<uint8_t> read_data_vec(length);
        size_t out_read_actual = 0;
        zx_status_t status = GetDescriptor(request_type, value, index, read_data_vec.data(), length,
                                           &out_read_actual);
        if (status == ZX_OK) {
          read_data_vec.resize(out_read_actual);
          completer(zx::ok(std::move(read_data_vec)));
        } else {
          completer(zx::error(status));
        }
        return;
      }
      if (request_type == kStandardDeviceOut &&
          request == fdescriptor::StandardRequest::kSetConfiguration && length == 0) {
        SetConfiguration(static_cast<uint8_t>(value),
                         [completer = std::move(completer)](zx_status_t status) mutable {
                           if (status == ZX_OK) {
                             completer(zx::ok(std::vector<uint8_t>()));
                           } else {
                             completer(zx::error(status));
                           }
                         });
        return;
      }
      if (request_type == kStandardDeviceIn &&
          request == fdescriptor::StandardRequest::kGetConfiguration && length > 0) {
        uint8_t cur_config = 0;
        {
          fbl::AutoLock lock(&lock_);
          cur_config = configuration_;
        }
        completer(zx::ok(std::vector<uint8_t>{cur_config}));
        return;
      }
      // Per USB 2.0 Spec Section 9.4.5 / USB 3.0 Spec Section 9.4.5, GET_STATUS to
      // RequestRecipient::kDevice returns a
      // 16-bit status word containing two feature flags:
      //   Bit 0: Self Powered (1 = self-powered, 0 = bus-powered)
      //   Bit 1: Remote Wakeup (1 = remote wakeup enabled, 0 = disabled)
      // All other bits are reserved and must be zero.
      // TODO(https://fxbug.dev/533013195): Add an API to get the current config (power and remote
      // wakeup) from the system or active peripheral configuration, and update these status flags
      // dynamically rather than returning static feature bits.
      if (request_type == kStandardDeviceIn &&
          request == fdescriptor::StandardRequest::kGetStatus) {
        if (value != 0 || index != 0 || length != 2) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        std::vector<uint8_t> read_data_vec(length, 0);
        read_data_vec[0] = static_cast<uint8_t>(fdescriptor::kDeviceStatusSelfPowered);
        completer(zx::ok(std::move(read_data_vec)));
        return;
      }
      // Delegate to one of the function drivers.
      // RequestRecipient::kDevice should
      // only be used when there is a single active interface. But just to be conservative, try all
      // the available interfaces.
      std::vector<std::shared_ptr<UsbFunction>> funcs_to_call;
      zx_status_t dev_error = ZX_OK;
      {
        fbl::AutoLock lock(&lock_);
        if (configuration_ == 0) {
          dev_error = (IsStoppingOrClearingLocked() || unconfiguring_functions_)
                          ? ZX_ERR_NOT_SUPPORTED
                          : ZX_ERR_BAD_STATE;
        } else if (configuration_ > configurations_.size()) {
          fdf::error("CommonControl: invalid configuration_ {}", configuration_);
          dev_error = ZX_ERR_BAD_STATE;
        } else {
          const auto& configuration = configurations_[configuration_ - 1];
          for (size_t function_index : configuration.functions) {
            if (function_index < functions_.size() && functions_[function_index]) {
              funcs_to_call.push_back(functions_[function_index]);
            }
          }
        }
      }
      if (dev_error != ZX_OK) {
        completer(zx::error(dev_error));
        return;
      }

      DispatchControlToFunctions(
          setup, std::vector<uint8_t>(write_buffer.begin(), write_buffer.end()),
          std::move(funcs_to_call), 0, /*is_device_recipient=*/true, std::move(completer));
      return;
    }
    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kInterface): {
      uint8_t interface_num = static_cast<uint8_t>(index & 0xFF);
      if (request_type == kStandardInterfaceOut &&
          request == fdescriptor::StandardRequest::kSetInterface && length == 0) {
        SetInterface(interface_num, static_cast<uint8_t>(value),
                     [completer = std::move(completer)](zx_status_t status) mutable {
                       if (status == ZX_OK) {
                         completer(zx::ok(std::vector<uint8_t>()));
                       } else {
                         completer(zx::error(status));
                       }
                     });
        return;
      }

      std::shared_ptr<UsbFunction> function;
      uint8_t alt_setting = 0;
      zx_status_t error_status = ZX_OK;
      {
        fbl::AutoLock lock(&lock_);
        if (configuration_ == 0) {
          if (IsStoppingOrClearingLocked() || unconfiguring_functions_) {
            fdf::debug("Control request received for interface during teardown (state={})", state_);
            error_status = ZX_ERR_NOT_SUPPORTED;
          } else {
            fdf::error("Control request received for interface before configuration");
            error_status = ZX_ERR_BAD_STATE;
          }
        } else if (configuration_ > configurations_.size()) {
          fdf::error("CommonControl: invalid configuration_ {}", configuration_);
          error_status = ZX_ERR_BAD_STATE;
        } else {
          const auto& configuration = configurations_[configuration_ - 1];
          const auto& interface_map = configuration.interface_map;
          if (interface_num >= std::size(interface_map) ||
              !interface_map[interface_num].has_value()) {
            fdf::warn(
                "CommonControl: USB_RECIP_INTERFACE index {} (interface {}) out of range or unassigned (max {})",
                index, interface_num, std::size(interface_map));
            error_status = ZX_ERR_OUT_OF_RANGE;
          } else {
            alt_setting = configuration.alternate_setting[interface_num];

            auto function_index = interface_map[interface_num];
            if (function_index.has_value()) {
              if (function_index.value() < functions_.size()) {
                function = functions_[function_index.value()];
              }
            }
          }
        }
      }
      if (error_status != ZX_OK) {
        completer(zx::error(error_status));
        return;
      }
      if (request_type == kStandardInterfaceIn &&
          request == fdescriptor::StandardRequest::kGetStatus) {
        if (value != 0 || (index & 0xFF00u) != 0 || length != 2) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        std::vector<uint8_t> read_data_vec(length, 0);
        completer(zx::ok(std::move(read_data_vec)));
        return;
      }
      if (request_type == kStandardInterfaceIn &&
          request == fdescriptor::StandardRequest::kGetInterface && length == 1) {
        completer(zx::ok(std::vector<uint8_t>{alt_setting}));
        return;
      }

      if (function) {
        DispatchControlToFunctions(
            setup, std::vector<uint8_t>(write_buffer.begin(), write_buffer.end()),
            {std::move(function)}, 0, /*is_device_recipient=*/false, std::move(completer));
        return;
      }
      break;
    }
    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kEndpoint): {
      if ((index & 0xFF00u) != 0) {
        fdf::warn("CommonControl: USB_RECIP_ENDPOINT invalid wIndex {:#04x}", index);
        completer(zx::error(ZX_ERR_INVALID_ARGS));
        return;
      }
      uint8_t ep_addr = static_cast<uint8_t>(index);
      std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_addr);
      if (!ep_index.has_value()) {
        fdf::warn("CommonControl: USB_RECIP_ENDPOINT reserved bits set in ep_addr {:#02x}",
                  ep_addr);
        completer(zx::error(ZX_ERR_INVALID_ARGS));
        return;
      }
      bool is_ep0 = (*ep_index == 0 || *ep_index == 16);
      std::shared_ptr<UsbFunction> function;
      if (!is_ep0) {
        zx_status_t ep_error = ZX_OK;
        {
          fbl::AutoLock lock(&lock_);
          if (configuration_ == 0) {
            ep_error = (IsStoppingOrClearingLocked() || unconfiguring_functions_)
                           ? ZX_ERR_NOT_SUPPORTED
                           : ZX_ERR_BAD_STATE;
          } else {
            auto function_index = endpoint_map_[*ep_index];
            if (!function_index.has_value()) {
              fdf::warn(
                  "CommonControl: USB_RECIP_ENDPOINT ep index {} not allocated (raw index: {})",
                  *ep_index, index);
              ep_error = ZX_ERR_NOT_FOUND;
            } else if (function_index.value() < functions_.size()) {
              function = functions_[function_index.value()];
            }
          }
        }
        if (ep_error != ZX_OK) {
          completer(zx::error(ep_error));
          return;
        }
      }

      if (request_type == kStandardEndpointIn &&
          request == fdescriptor::StandardRequest::kGetStatus) {
        if (value != 0 || length != 2) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        uint16_t status = 0;
        if (!is_ep0) {
          fbl::AutoLock _(&lock_);
          if (stalled_eps_.contains(ep_addr)) {
            status = fdescriptor::kEndpointStatusHalted;
          }
        }
        std::vector<uint8_t> read_data_vec = {static_cast<uint8_t>(status & 0xFF),
                                              static_cast<uint8_t>(status >> 8)};
        completer(zx::ok(std::move(read_data_vec)));
        return;
      }
      if (request_type == kStandardEndpointOut &&
          request == fdescriptor::StandardRequest::kSetFeature) {
        if (value != fdescriptor::FeatureSelector::kEndpointHalt || length != 0) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        if (is_ep0) {
          completer(zx::error(ZX_ERR_NOT_SUPPORTED));
          return;
        }
        uint64_t gen = 0;
        {
          fbl::AutoLock lock(&lock_);
          gen = config_generation_;
        }
        UsbDciCancelAll(ep_addr, [this, ep_addr, gen,
                                  completer = std::move(completer)](zx_status_t) mutable {
          {
            fbl::AutoLock lock(&lock_);
            uint8_t ep_index = EpAddressToIndex(ep_addr);
            if (IsStoppingOrClearingLocked() || configuration_ == 0 || config_generation_ != gen ||
                ep_index >= std::size(endpoint_map_) || !endpoint_map_[ep_index].has_value()) {
              lock.release();
              completer(zx::error(ZX_ERR_CANCELED));
              return;
            }
          }
          UsbDciEndpointSetStall(ep_addr,
                                 [completer = std::move(completer)](zx_status_t status) mutable {
                                   if (status != ZX_OK) {
                                     completer(zx::error(status));
                                   } else {
                                     completer(zx::ok(std::vector<uint8_t>()));
                                   }
                                 });
        });
        return;
      }
      if (request_type == kStandardEndpointOut &&
          request == fdescriptor::StandardRequest::kClearFeature) {
        if (value != fdescriptor::FeatureSelector::kEndpointHalt || length != 0) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        if (!is_ep0) {
          UsbDciEndpointClearStall(
              ep_addr, [ep_addr, completer = std::move(completer)](zx_status_t status) mutable {
                if (status != ZX_OK) {
                  fdf::error("CommonControl: EndpointClearStall(0x{:02x}) failed: {}", ep_addr,
                             zx_status_get_string(status));
                  completer(zx::error(status));
                  return;
                }
                completer(zx::ok(std::vector<uint8_t>()));
              });
          return;
        }
        completer(zx::ok(std::vector<uint8_t>()));
        return;
      }
      if (usb_request_type(request_type) == fdescriptor::RequestType::kStandard) {
        break;
      }
      // delegate to the function driver for the endpoint
      if (function) {
        DispatchControlToFunctions(
            setup, std::vector<uint8_t>(write_buffer.begin(), write_buffer.end()),
            {std::move(function)}, 0, /*is_device_recipient=*/false, std::move(completer));
        return;
      }
      break;
    }
    default:
      break;
  }

  fdf::debug(
      "CommonControl: Unhandled request (type: {:#02X}, req: {:#02X}, value: {:#04X}, index: {:#04X})",
      request_type, request, value, index);
  completer(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void UsbPeripheral::OnHostConnectionChanged(bool connected, fit::callback<void()> on_complete) {
  TRACE_DURATION("usb-peripheral", __func__);

  fit::callback<void()> immediate_on_complete;
  fit::callback<void(zx_status_t)> canceled_completer;
  bool should_unconfigure = false;
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure;
  std::vector<fit::callback<void()>> immediate_callbacks;
  {
    fbl::AutoLock lock(&lock_);
    fdf::info("OnHostConnectionChanged: current_state={} connected={}", state_, connected);
    dci_inspect_.UpdateConnectionStatus(connected, speed_);

    connected_ = connected;

    if (connected) {
      // Allow transition from kStarting as well, because DCI may deliver SetConnected(true) while
      // the async StartController() call is still in flight.
      if (state_ == DeviceState::kPeripheralReady || state_ == DeviceState::kStarting) {
        SetStateLocked(DeviceState::kHostConnected);
      } else if (state_ == DeviceState::kHostConnected && unconfiguring_functions_) {
        fdf::info("Host reconnected while function unconfigure is in flight; remaining connected.");
      } else {
        fdf::info("Host connected event ignored in state {}", state_);
      }
      immediate_on_complete = std::move(on_complete);
    } else {
      // Disconnect event.
      if (pending_set_configuration_.has_value()) {
        canceled_completer = std::move(pending_set_configuration_->completer);
        pending_set_configuration_.reset();
      }
      // Only unconfigure functions when in `kHostConnected` or `kPeripheralReady`, or when an
      // unconfigure batch is already in flight (`unconfiguring_functions_ == true`).
      // In particular, if `IsStoppingOrClearingLocked()` is true (`kUnregisteringFunction`,
      // `kClearingFunctions`, or `kStoppingDriver`) and `unconfiguring_functions_` is false,
      // all functions have already finished unconfiguring (e.g. `Dwc2::StopController()` calling
      // `SetConnected(false)` during controller stop); we reply immediately without scheduling a
      // redundant unconfigure batch.
      if (unconfiguring_functions_ || state_ == DeviceState::kHostConnected ||
          state_ == DeviceState::kPeripheralReady) {
        configuration_ = 0;
        should_unconfigure = true;
        // When a host disconnects, we must NOT transition the state to kPeripheralReady
        // immediately. If we do, parent regulator or PHY drivers are permitted to cut the
        // controller power rails and gate internal bus and PHY clocks.
        // To prevent unconfigure/endpoint-disable calls from executing on powered-down hardware, we
        // keep the driver state in kHostConnected while function unconfigurations are executing.
        // This guarantees a powered, live core for a clean teardown. Once all unconfigure promises
        // resolve, we cleanly transition to kPeripheralReady under the lock.
        functions_to_unconfigure = BeginUnconfigureFunctionsLocked(
            [this, on_complete = std::move(on_complete)]() mutable {
              OnDisconnectUnconfigureComplete(std::move(on_complete));
            },
            /*prioritize_callback=*/true, &immediate_callbacks);
      } else {
        fdf::info("Host disconnected event ignored in state {}", state_);
        immediate_on_complete = std::move(on_complete);
      }
    }
  }

  if (canceled_completer) {
    canceled_completer(ZX_ERR_CANCELED);
  }

  if (!should_unconfigure) {
    if (immediate_on_complete) {
      immediate_on_complete();
    }
    return;
  }

  ScheduleUnconfigureBatch(std::move(functions_to_unconfigure), std::move(immediate_callbacks));
}

void UsbPeripheral::OnDisconnectUnconfigureComplete(fit::callback<void()> on_complete) {
  std::optional<PendingSetConfiguration> pending_set_config;
  fit::callback<void(zx_status_t)> canceled_task_completer;
  {
    fbl::AutoLock lock(&lock_);
    if (state_ == DeviceState::kHostConnected || state_ == DeviceState::kPeripheralReady) {
      ClearAllStalledEpsLocked();
      if (!connected_) {
        fdf::info("All functions unconfigured on disconnect. Transitioning to kPeripheralReady.");
        configuration_ = 0;
        SetStateLocked(DeviceState::kPeripheralReady);
      } else {
        fdf::info("Host reconnected during async teardown. Remaining in kHostConnected.");
        SetStateLocked(DeviceState::kHostConnected);
      }
    }

    if (pending_set_configuration_.has_value()) {
      if (state_ == DeviceState::kHostConnected && connected_) {
        pending_set_config = std::move(pending_set_configuration_);
      } else {
        canceled_task_completer = std::move(pending_set_configuration_->completer);
      }
      pending_set_configuration_.reset();
    }
  }

  if (on_complete) {
    on_complete();
  }

  if (canceled_task_completer) {
    canceled_task_completer(ZX_ERR_CANCELED);
  }

  if (pending_set_config.has_value()) {
    fdf::info("Executing deferred SetConfiguration({}) after disconnect teardown.",
              pending_set_config->configuration);
    SetConfiguration(pending_set_config->configuration, std::move(pending_set_config->completer));
  }
}

// This is called by management components to define the initial configuration of the
// USB peripheral device.
void UsbPeripheral::SetConfiguration(SetConfigurationRequestView request,
                                     SetConfigurationCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  {
    fbl::AutoLock _(&lock_);
    if (IsStoppingOrClearingLocked()) {
      fdf::error("Cannot set configuration while peripheral is stopping (state={})", state_);
      completer.ReplyError(ZX_ERR_BAD_STATE);
      return;
    }
    if (state_ != DeviceState::kNoConfiguration) {
      fdf::error("Cannot set configuration while functions are bound (state={})", state_);
      completer.ReplyError(ZX_ERR_ALREADY_BOUND);
      return;
    }
  }

  ZX_ASSERT(!request->config_descriptors.empty());
  zx_status_t status = SetDeviceDescriptor(request->device_desc);
  if (status != ZX_OK) {
    fdf::error("Failed to set device descriptor: {}", status);
    completer.ReplyError(status);
    return;
  }

  {
    fbl::AutoLock lock(&lock_);
    uint8_t index = 0;
    for (auto& func_descs : request->config_descriptors) {
      auto& descriptor = configurations_.emplace_back(index);
      if (func_descs.size() == 0) {
        fdf::error("Cannot set configuration with no functions");
        completer.ReplyError(ZX_ERR_INVALID_ARGS);
        return;
      }

      for (auto func_desc : func_descs) {
        auto result = AddFunction(descriptor, func_desc);
        if (result.is_error()) {
          fdf::error("Failed to add function: {}", result);
        }
      }
      index++;
    }

    if (zx_status_t status = AddFunctionDevices(); status != ZX_OK) {
      completer.ReplyError(status);
      return;
    }
    SetStateLocked(DeviceState::kWaitForFunctionBind);
  }

  completer.ReplySuccess();

  // This can trigger a synchronous fidl call to the listener (which can be the same client who
  // invoked SetConfiguration). So we do this after the reply.
  CheckAndStartController([](zx_status_t status) {
    if (status != ZX_OK) {
      fdf::error("CheckAndStartController failed: {}", zx_status_get_string(status));
    }
  });
}

zx_status_t UsbPeripheral::SetDeviceDescriptor(DeviceDescriptor desc) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (desc.b_num_configurations == 0) {
    fdf::error("bNumConfigurations must be non-zero");
    return ZX_ERR_INVALID_ARGS;
  } else {
    device_desc_.b_length = sizeof(usb_device_descriptor_t);
    device_desc_.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
    device_desc_.bcd_usb = desc.bcd_usb;
    device_desc_.b_device_class = desc.b_device_class;
    device_desc_.b_device_sub_class = desc.b_device_sub_class;
    device_desc_.b_device_protocol = desc.b_device_protocol;
    device_desc_.b_max_packet_size0 = desc.b_max_packet_size0;
    device_desc_.id_vendor = desc.id_vendor;
    device_desc_.id_product = desc.id_product;
    device_desc_.bcd_device = desc.bcd_device;
    zx_status_t status = AllocStringDesc(
        std::nullopt, std::string(desc.manufacturer.data(), desc.manufacturer.size()),
        &device_desc_.i_manufacturer);
    if (status != ZX_OK) {
      return status;
    }
    status = AllocStringDesc(std::nullopt, std::string(desc.product.data(), desc.product.size()),
                             &device_desc_.i_product);
    if (status != ZX_OK) {
      return status;
    }
    status = AllocStringDesc(std::nullopt, std::string(desc.serial.data(), desc.serial.size()),
                             &device_desc_.i_serial_number);
    if (status != ZX_OK) {
      return status;
    }
    device_desc_.b_num_configurations = desc.b_num_configurations;
    return ZX_OK;
  }
}

void UsbPeripheral::ClearFunctions(ClearFunctionsCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  fdf::debug("{}", __func__);
  auto on_complete = [completer = completer.ToAsync()]() mutable { completer.Reply(); };
  ClearFunctions(std::move(on_complete));
}

void UsbPeripheral::GetConfiguration(GetConfigurationCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  fbl::AutoLock lock(&lock_);

  if (configurations_.empty()) {
    completer.ReplyError(ZX_ERR_BAD_STATE);
    return;
  }

  fidl::Arena arena;

  fperipheral::wire::DeviceDescriptor dev_desc{
      .bcd_usb = device_desc_.bcd_usb,
      .b_device_class = device_desc_.b_device_class,
      .b_device_sub_class = device_desc_.b_device_sub_class,
      .b_device_protocol = device_desc_.b_device_protocol,
      .b_max_packet_size0 = device_desc_.b_max_packet_size0,
      .id_vendor = device_desc_.id_vendor,
      .id_product = device_desc_.id_product,
      .bcd_device = device_desc_.bcd_device,
      .manufacturer = fidl::StringView(arena, ""),
      .product = fidl::StringView(arena, ""),
      .serial = fidl::StringView(arena, ""),
      .b_num_configurations = device_desc_.b_num_configurations,
  };

  if (device_desc_.i_manufacturer != 0 && device_desc_.i_manufacturer <= strings_.size() &&
      strings_[device_desc_.i_manufacturer - 1].allocated) {
    dev_desc.manufacturer = fidl::StringView(arena, strings_[device_desc_.i_manufacturer - 1].text);
  }
  if (device_desc_.i_product != 0 && device_desc_.i_product <= strings_.size() &&
      strings_[device_desc_.i_product - 1].allocated) {
    dev_desc.product = fidl::StringView(arena, strings_[device_desc_.i_product - 1].text);
  }
  if (device_desc_.i_serial_number != 0 && device_desc_.i_serial_number <= strings_.size() &&
      strings_[device_desc_.i_serial_number - 1].allocated) {
    dev_desc.serial = fidl::StringView(arena, strings_[device_desc_.i_serial_number - 1].text);
  }

  fidl::VectorView<fidl::VectorView<fperipheral::wire::FunctionDescriptor>> configs(
      arena, configurations_.size());

  size_t config_idx = 0;
  for (const auto& config : configurations_) {
    fidl::VectorView<fperipheral::wire::FunctionDescriptor> funcs(arena, config.functions.size());
    size_t func_idx = 0;
    for (size_t function_index : config.functions) {
      if (function_index < functions_.size() && functions_[function_index] != nullptr) {
        const auto& desc = functions_[function_index]->GetFunctionDescriptor();
        funcs[func_idx].interface_class = desc.interface_class;
        funcs[func_idx].interface_subclass = desc.interface_subclass;
        funcs[func_idx].interface_protocol = desc.interface_protocol;
        func_idx++;
      }
    }
    funcs.set_size(func_idx);
    configs[config_idx++] = funcs;
  }
  configs.set_size(config_idx);

  completer.ReplySuccess(dev_desc, configs);
}

void UsbPeripheral::SetStateChangeListener(SetStateChangeListenerRequestView request,
                                           SetStateChangeListenerCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  fbl::AutoLock lock(&lock_);
  listener_ =
      fidl::WireSharedClient<fperipheral::Events>(std::move(request->listener), dispatcher());
}

void UsbPeripheral::handle_unknown_method(fidl::UnknownMethodMetadata<fperipheral::Device> metadata,
                                          fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("UsbPeripheral: unknown method ordinal={}", metadata.method_ordinal);
}

void UsbPeripheral::Stop(fdf::StopCompleter completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  fdf::info("UsbPeripheral::Stop: started");

  stop_completer_.emplace(std::move(completer));
  fit::callback<void()> on_complete = [this]() {
    intf_srv_.Stop();
    fdf::info("UsbPeripheral::Stop: Functions cleared, replying to completer");
    CompleteStop(zx::ok());
  };
  ClearFunctions(std::move(on_complete), /*stopping_driver=*/true);
}

zx_status_t UsbPeripheral::SetDefaultConfig(std::vector<FunctionDescriptor>& functions) {
  TRACE_DURATION("usb-peripheral", __func__);

  {
    fbl::AutoLock lock(&lock_);
    if (IsStoppingOrClearingLocked()) {
      return ZX_ERR_BAD_STATE;
    }
    if (state_ != DeviceState::kNoConfiguration) {
      return ZX_ERR_ALREADY_BOUND;
    }

    auto& descriptor = configurations_.emplace_back(static_cast<uint8_t>(0));
    device_desc_.b_length = sizeof(usb_device_descriptor_t),
    device_desc_.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
    device_desc_.bcd_usb = htole16(USB_2_0);
    device_desc_.b_device_class = 0;
    device_desc_.b_device_sub_class = 0;
    device_desc_.b_device_protocol = 0;
    device_desc_.b_max_packet_size0 = 64;
    device_desc_.bcd_device = htole16(0x0100);
    device_desc_.b_num_configurations = 1;

    for (auto function : functions) {
      auto result = AddFunction(descriptor, function);
      if (result.is_error()) {
        fdf::error("Failed to add function: ({}:{}:{}) status: {}", function.interface_class,
                   function.interface_subclass, function.interface_protocol, result);
        return result.status_value();
      }
    }

    if (zx_status_t status = AddFunctionDevices(); status != ZX_OK) {
      return status;
    }
    if (HasActiveFunctionsLocked()) {
      SetStateLocked(DeviceState::kWaitForFunctionBind);
    }
  }
  CheckAndStartController([](zx_status_t status) {
    if (status != ZX_OK) {
      fdf::error("CheckAndStartController failed: {}", zx_status_get_string(status));
    }
  });
  return ZX_OK;
}

UsbFunction& UsbPeripheral::GetFunction(size_t index) {
  TRACE_DURATION("usb-peripheral", __func__, "index", index);

  ZX_ASSERT_MSG(index < functions_.size(), "Function %lu does not exist (functions_.size() = %lu)",
                index, functions_.size());
  auto& function = functions_[index];
  ZX_ASSERT(function != nullptr);
  return *function;
}

const UsbFunction& UsbPeripheral::GetFunction(size_t index) const {
  TRACE_DURATION("usb-peripheral", __func__);

  ZX_ASSERT_MSG(index < functions_.size(), "Function %lu does not exist", index);
  const auto& function = functions_[index];
  ZX_ASSERT(function != nullptr);
  return *function;
}

void UsbPeripheral::ReleaseResources(size_t function_index) {
  fbl::AutoLock lock(&lock_);
  ReleaseResourcesLocked(function_index);
}

void UsbPeripheral::ReleaseResourcesLocked(size_t function_index) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);

  if (function_index >= resource_release_generations_.size()) {
    resource_release_generations_.resize(function_index + 1, 0);
  }
  resource_release_generations_[function_index]++;

  // Clear entries in interface_map for all configurations.
  for (auto& config : configurations_) {
    for (auto& intf : config.interface_map) {
      if (intf == function_index) {
        intf.reset();
      }
    }
  }

  // Clear entries in endpoint_map_.
  for (size_t i = 0; i < std::size(endpoint_map_); i++) {
    if (endpoint_map_[i] == function_index) {
      FreeEndpointInternalLocked(static_cast<uint8_t>(i), "release");
      endpoint_map_[i].reset();
      ClearStalledEpLocked(EpIndexToAddress(static_cast<uint8_t>(i)));
    }
  }

  // Clear entries in strings_.
  for (auto& str : strings_) {
    if (str.function_index == function_index) {
      str.text.clear();
      str.function_index.reset();
      str.allocated = false;
    }
  }

  // If there are trailing empty strings, we can truncate the vector.
  while (!strings_.empty() && !strings_.back().allocated) {
    strings_.pop_back();
  }
}

UsbPeripheral::ResourceAllocations UsbPeripheral::GetResourceAllocations(size_t function_index) {
  fbl::AutoLock lock(&lock_);
  ResourceAllocations allocations;

  for (const auto& config : configurations_) {
    for (size_t i = 0; i < std::size(config.interface_map); i++) {
      if (config.interface_map[i] == function_index) {
        allocations.interface_nums.push_back(static_cast<uint8_t>(i));
      }
    }
  }

  for (size_t i = 0; i < std::size(endpoint_map_); i++) {
    if (endpoint_map_[i] == function_index) {
      allocations.endpoint_addrs.push_back(EpIndexToAddress(static_cast<uint8_t>(i)));
    }
  }

  for (size_t i = 0; i < strings_.size(); i++) {
    if (strings_[i].function_index == function_index) {
      allocations.string_indices.push_back(static_cast<uint8_t>(i + 1));
    }
  }

  return allocations;
}

}  // namespace usb_peripheral
FUCHSIA_DRIVER_EXPORT2(usb_peripheral::UsbPeripheral);
