// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-bus/usb-bus.h"

#include <lib/async/cpp/task.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/sync/completion.h>
#include <string.h>

#include <string>

#include <fbl/alloc_checker.h>

#include "src/devices/usb/drivers/usb-bus/usb-device.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_bus {

UsbBus::UsbBus() : fdf::DriverBase2(kDriverName) {}

UsbBus::~UsbBus() = default;

zx::result<> UsbBus::Start(fdf::DriverContext context) {
  inspector_.emplace(context.CreateInspector(this));
  incoming_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());

  root_node_ = inspector_->root().CreateChild("usb_bus");
  total_devices_ = root_node_.CreateUint("total_devices", 0);
  enumeration_failures_ = root_node_.CreateUint("enumeration_failures", 0);
  descriptor_errors_ = root_node_.CreateUint("descriptor_errors", 0);
  reinitialization_count_ = root_node_.CreateUint("reinitialization_count", 0);
  hub_port_resets_ = root_node_.CreateUint("hub_port_resets", 0);
  devices_node_ = root_node_.CreateChild("devices");

  // Parent must support HCI protocol.
  zx::result hci = compat::ConnectBanjo<ddk::UsbHciProtocolClient>(incoming_);
  if (hci.is_error()) {
    fdf::error("Failed to connect to parent HCI protocol: {}", hci);
    return hci.take_error();
  }
  hci_ = *hci;
  if (!hci_.is_valid()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  auto max_device_count = hci_.GetMaxDeviceCount();
  fbl::AllocChecker ac;
  devices_.reset(new (&ac) fbl::RefPtr<UsbDevice>[max_device_count], max_device_count);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  zx::result bus_node = AddOwnedChild(kBusNodeName);
  if (bus_node.is_error()) {
    fdf::error("Failed to add {} node: {}", kBusNodeName, bus_node);
    return bus_node.take_error();
  }
  bus_node_ = std::move(bus_node->node_);
  bus_node_controller_ = std::move(bus_node->node_controller_);

  hci_.SetBusInterface(this, &usb_bus_interface_protocol_ops_);

  zx::result client = incoming_->Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  if (client.is_ok()) {
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHciInterface>::Create();
    bindings_.AddBinding(dispatcher(), std::move(server_end), this, fidl::kIgnoreBindingClosure);
    auto result = fidl::WireCall(*client)->SetInterface(std::move(client_end));
    if (!result.ok()) {
      fdf::warn("Failed to call HCI {}", result.status_string());
    }
  }

  return zx::ok();
}

void UsbBus::Stop(fdf::StopCompleter completer) {
  // Reject any device addition, removal or reinitialization that races with teardown.
  stopping_ = true;

  // Stop the HCI from calling back into us.
  if (hci_.is_valid()) {
    hci_.SetBusInterface(nullptr, nullptr);
  }
  bindings_.CloseAll(ZX_ERR_PEER_CLOSED);

  for (auto& [device_id, completer] : remove_completers_) {
    completer.Reply(zx::error(ZX_ERR_CANCELED));
  }
  remove_completers_.clear();
  for (auto& [device_id, reinit] : pending_reinitializes_) {
    if (reinit.completer.has_value()) {
      reinit.completer->Reply(zx::error(ZX_ERR_CANCELED));
    }
  }
  pending_reinitializes_.clear();

  RemoveAllDevices();
  completer(zx::ok());
}

void UsbBus::RemoveAllDevices() {
  for (auto& device : devices_) {
    if (device != nullptr) {
      device.reset();
      total_devices_.Subtract(1);
    }
  }
}

zx_status_t UsbBus::RunOnDispatcher(fit::function<zx_status_t()> task) {
  if (dispatcher() == fdf::Dispatcher::GetCurrent()->async_dispatcher()) {
    return task();
  }

  sync_completion_t wait;
  zx_status_t status = ZX_ERR_CANCELED;
  // |signal| runs whether the task runs or is cancelled by dispatcher shutdown.
  zx_status_t post_status = async::PostTask(dispatcher(), [&, signal = fit::defer([&wait]() {
                                                                sync_completion_signal(&wait);
                                                              })]() { status = task(); });
  if (post_status != ZX_OK) {
    return post_status;
  }
  sync_completion_wait(&wait, ZX_TIME_INFINITE);
  return status;
}

zx_status_t UsbBus::UsbBusInterfaceAddDevice(uint32_t device_id, uint32_t hub_id,
                                             usb_speed_t speed) {
  TRACE_DURATION("usb-bus", "UsbBus::AddDevice", "device_id", device_id, "hub_id", hub_id);
  return RunOnDispatcher([this, device_id, hub_id, speed]() -> zx_status_t {
    if (stopping_) {
      return ZX_ERR_BAD_STATE;
    }
    if (device_id >= devices_.size()) {
      fdf::error("UsbBusInterfaceAddDevice: device_id {} out of range (max {})", device_id,
                 devices_.size());
      enumeration_failures_.Add(1);
      return ZX_ERR_INVALID_ARGS;
    }
    if (devices_[device_id] != nullptr) {
      fdf::error("UsbBusInterfaceAddDevice: device_id {} already exists", device_id);
      enumeration_failures_.Add(1);
      return ZX_ERR_BAD_STATE;
    }

    zx::result client = incoming_->Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
    if (client.is_error()) {
      fdf::error("Device {} (hub {}): failed to connect fidl protocol: {}", device_id, hub_id,
                 client);
      enumeration_failures_.Add(1);
      return client.error_value();
    }

    inspect::Node dev_node;
    if (devices_node_) {
      dev_node = devices_node_.CreateChild(std::to_string(device_id));
    }

    zx::result device = UsbDevice::Create(hci_, std::move(*client), device_id, hub_id, speed,
                                          dispatcher(), std::move(dev_node), &descriptor_errors_);
    fdf::info("UsbBusInterfaceAddDevice device_id={} hub_id={} speed={} status={}", device_id,
              hub_id, speed, device.status_string());
    if (device.is_error()) {
      fdf::error("Device {} (hub {}, speed {}): UsbDevice::Create failed: {}", device_id, hub_id,
                 speed, device.status_string());
      enumeration_failures_.Add(1);
      return device.error_value();
    }

    // devices_[device_id] must be set before adding the child node.
    devices_[device_id] = *device;
    zx_status_t status = devices_[device_id]->AddChild(
        bus_node_.borrow(), outgoing(), [this](UsbDevice* device) { OnDeviceRemoved(device); });
    if (status != ZX_OK) {
      fdf::error("Failed to add child node for device {}: {}", device_id,
                 zx_status_get_string(status));
      devices_[device_id].reset();
      enumeration_failures_.Add(1);
      return status;
    }
    total_devices_.Add(1);
    return ZX_OK;
  });
}

void UsbBus::AddDevice(AddDeviceRequest& request, AddDeviceCompleter::Sync& completer) {
  zx_status_t status = UsbBusInterfaceAddDevice(request.device_id(), request.hub_id(),
                                                static_cast<usb_speed_t>(request.speed()));
  if (status == ZX_OK) {
    completer.Reply(zx::ok());
    return;
  }
  completer.Reply(zx::error(status));
}

zx_status_t UsbBus::UsbBusInterfaceRemoveDevice(uint32_t device_id) {
  TRACE_DURATION("usb-bus", "UsbBus::RemoveDevice", "device_id", device_id);
  return RunOnDispatcher([this, device_id]() -> zx_status_t {
    if (stopping_) {
      return ZX_ERR_BAD_STATE;
    }
    if (device_id >= devices_.size()) {
      fdf::error("UsbBusInterfaceRemoveDevice: device_id {} out of range (max {})", device_id,
                 devices_.size());
      return ZX_ERR_INVALID_ARGS;
    }

    auto& device = devices_[device_id];
    if (device == nullptr) {
      return ZX_ERR_BAD_STATE;
    }
    device->AsyncRemove();
    return ZX_OK;
  });
}

void UsbBus::RemoveDevice(RemoveDeviceRequest& request, RemoveDeviceCompleter::Sync& completer) {
  uint32_t device_id = request.device_id();
  if (device_id >= devices_.size()) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }
  if (devices_[device_id] == nullptr) {
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }
  if (remove_completers_.find(device_id) != remove_completers_.end()) {
    // Already removing this device.
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }

  remove_completers_.emplace(device_id, completer.ToAsync());

  zx_status_t status = UsbBusInterfaceRemoveDevice(device_id);
  if (status != ZX_OK) {
    auto it = remove_completers_.find(device_id);
    it->second.Reply(zx::error(status));
    remove_completers_.erase(it);
  }
}

zx_status_t UsbBus::UsbBusInterfaceResetPort(uint32_t hub_id, uint32_t port, bool enumerating) {
  TRACE_DURATION("usb-bus", "UsbBus::ResetPort", "hub_id", hub_id, "port", port, "enumerating",
                 enumerating);
  if (hub_id >= devices_.size()) {
    fdf::error("{}: hub_id {} out of range (max {})", __func__, hub_id, devices_.size());
    return ZX_ERR_INVALID_ARGS;
  }
  auto device = devices_[hub_id];
  if (device == nullptr) {
    fdf::error("{}: hub {} not found", __func__, hub_id);
    return ZX_ERR_INVALID_ARGS;
  }

  hub_port_resets_.Add(1);
  auto status = device->HubResetPort(port);

  // If we are calling reset in the middle of enumerating,
  // the XHCI would already be trying to address the device next.
  if (!enumerating) {
    status = hci_.HubDeviceReset(hub_id, port);
  }
  return status;
}

void UsbBus::ResetPort(ResetPortRequest& request, ResetPortCompleter::Sync& completer) {
  zx_status_t status =
      UsbBusInterfaceResetPort(request.hub_id(), request.port(), request.enumerating());
  if (status == ZX_OK) {
    completer.Reply(zx::ok());
    return;
  }
  completer.Reply(zx::error(status));
}

zx_status_t UsbBus::UsbBusInterfaceReinitializeDevice(uint32_t device_id) {
  TRACE_DURATION("usb-bus", "UsbBus::ReinitializeDevice", "device_id", device_id);
  return RunOnDispatcher([this, device_id]() -> zx_status_t {
    if (stopping_) {
      return ZX_ERR_BAD_STATE;
    }
    if (device_id >= devices_.size()) {
      fdf::error("UsbBusInterfaceReinitializeDevice: device_id {} out of range (max {})", device_id,
                 devices_.size());
      return ZX_ERR_INVALID_ARGS;
    }

    auto& device = devices_[device_id];
    if (device == nullptr) {
      fdf::error("UsbBusInterfaceReinitializeDevice: could not find device {}", device_id);
      return ZX_ERR_INTERNAL;
    }

    reinitialization_count_.Add(1);

    // Check if the USB device descriptor changed, in which case we need to force the device to
    // re-enumerate so we can load the uploaded device driver.
    // This can happen during a Device Firmware Upgrade.
    usb_device_descriptor_t old_desc;
    usb_device_descriptor_t updated_desc;
    size_t actual;

    device->UsbGetDeviceDescriptor(&old_desc);
    auto status = device->GetDescriptor(fdescriptor::DescriptorType::kDevice, 0, 0, &updated_desc,
                                        sizeof(updated_desc), &actual);
    if (actual != sizeof(updated_desc)) {
      status = ZX_ERR_IO;
    }
    if (status == ZX_OK) {
      if (memcmp(&old_desc, &updated_desc, sizeof(usb_device_descriptor_t)) != 0) {
        fdf::info("device updated from VID {:#x} PID {:#x} to VID {:#x} PID {:#x}",
                  old_desc.id_vendor, old_desc.id_product, updated_desc.id_vendor,
                  updated_desc.id_product);

        // Stash the reinitialize request to be handled after the old device is removed.
        pending_reinitializes_.emplace(device_id, PendingReinitialize{
                                                      .hub_id = device->GetHubId(),
                                                      .speed = device->GetSpeed(),
                                                      .completer = std::nullopt,
                                                  });

        device->AsyncRemove();
        return ZX_OK;
      }
    } else {
      fdf::error("could not get updated descriptor: {} got len {}", status, actual);
      // We should try reinitializing the device anyway.
    }
    return device->Reinitialize();
  });
}

void UsbBus::ReinitializeDevice(ReinitializeDeviceRequest& request,
                                ReinitializeDeviceCompleter::Sync& completer) {
  uint32_t device_id = request.device_id();
  TRACE_DURATION("usb-bus", "UsbBus::ReinitializeDevice", "device_id", device_id);
  if (device_id >= devices_.size()) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  auto& device = devices_[device_id];
  if (device == nullptr) {
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }

  if (pending_reinitializes_.find(device_id) != pending_reinitializes_.end()) {
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }

  // Stash the reinitialize request to be handled after the old device is removed.
  pending_reinitializes_.emplace(device_id, PendingReinitialize{
                                                .hub_id = device->GetHubId(),
                                                .speed = device->GetSpeed(),
                                                .completer = completer.ToAsync(),
                                            });

  reinitialization_count_.Add(1);
  device->AsyncRemove();
}

void UsbBus::OnDeviceRemoved(UsbDevice* device) {
  uint32_t device_id = device->device_id();
  if (device_id >= devices_.size() || devices_[device_id].get() != device) {
    fdf::error(
        "OnDeviceRemoved: Device mismatch for ID {}. Expected {}, got {}", device_id,
        static_cast<void*>(device_id < devices_.size() ? devices_[device_id].get() : nullptr),
        static_cast<void*>(device));
    return;
  }

  // This may destroy |device|.
  if (devices_[device_id] != nullptr) {
    devices_[device_id].reset();
    total_devices_.Subtract(1);
  }

  if (auto it = remove_completers_.find(device_id); it != remove_completers_.end()) {
    it->second.Reply(zx::ok());
    remove_completers_.erase(it);
  }

  if (auto it = pending_reinitializes_.find(device_id); it != pending_reinitializes_.end()) {
    auto reinit = std::move(it->second);
    pending_reinitializes_.erase(it);
    zx_status_t status = UsbBusInterfaceAddDevice(device_id, reinit.hub_id, reinit.speed);
    if (reinit.completer.has_value()) {
      if (status != ZX_OK) {
        reinit.completer->Reply(zx::error(status));
      } else {
        reinit.completer->Reply(zx::ok());
      }
    }
  }
}

}  // namespace usb_bus

FUCHSIA_DRIVER_EXPORT2(usb_bus::UsbBus);
