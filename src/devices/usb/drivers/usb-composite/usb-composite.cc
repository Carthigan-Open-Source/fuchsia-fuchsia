// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-composite/usb-composite.h"

#include <endian.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <stdio.h>
#include <string.h>

#include <bitset>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <fbl/alloc_checker.h>
#include <fbl/auto_lock.h>

#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

namespace usb_composite {

UsbComposite::UsbComposite() : fdf::DriverBase2(kDriverName) {}

UsbComposite::~UsbComposite() = default;

zx::result<> UsbComposite::Start(fdf::DriverContext context) {
  incoming_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());

  zx::result usb = compat::ConnectBanjo<ddk::UsbProtocolClient>(incoming_);
  if (usb.is_error()) {
    fdf::error("Failed to connect to parent USB protocol: {}", usb.status_string());
    return usb.take_error();
  }
  usb_ = *usb;

  if (zx_status_t status = Init(); status != ZX_OK) {
    return zx::error(status);
  }

  char name[16];
  snprintf(name, sizeof(name), "%03d", usb_.GetDeviceId());
  zx::result composite_node = AddOwnedChild(name);
  if (composite_node.is_error()) {
    fdf::error("Failed to add composite node {}: {}", name, composite_node.status_string());
    return composite_node.take_error();
  }
  composite_node_ = std::move(composite_node->node_);
  composite_node_controller_ = std::move(composite_node->node_controller_);

  if (zx_status_t status = AddInterfaces(); status != ZX_OK) {
    fdf::warn("AddInterfaces() = {}", zx_status_get_string(status));
    RemoveAllInterfaces();
    return zx::error(status);
  }

  return zx::ok();
}

void UsbComposite::Stop(fdf::StopCompleter completer) {
  RemoveAllInterfaces();
  completer(zx::ok());
}

void UsbComposite::RemoveAllInterfaces() {
  std::vector<std::unique_ptr<UsbInterface>> interfaces;
  std::vector<std::unique_ptr<UsbInterface>> removed_interfaces;
  {
    fbl::AutoLock lock(&lock_);
    interfaces = std::move(interfaces_);
    removed_interfaces = std::move(removed_interfaces_);
    interfaces_.clear();
    removed_interfaces_.clear();
  }

  interfaces.clear();
  removed_interfaces.clear();
}

std::unique_ptr<UsbInterface> UsbComposite::TakeInterface(UsbInterface* interface) {
  for (auto* list : {&interfaces_, &removed_interfaces_}) {
    for (auto it = list->begin(); it != list->end(); ++it) {
      if (it->get() == interface) {
        std::unique_ptr<UsbInterface> taken = std::move(*it);
        list->erase(it);
        return taken;
      }
    }
  }
  return nullptr;
}

void UsbComposite::RemoveInterface(UsbInterface* interface) {
  std::unique_ptr<UsbInterface> removed;
  {
    fbl::AutoLock lock(&lock_);
    removed = TakeInterface(interface);
  }
  removed.reset();
}

zx_status_t UsbComposite::PublishInterface(
    std::unique_ptr<UsbInterface> interface, const char* name,
    std::vector<fuchsia_driver_framework::NodeProperty2> properties) {
  UsbInterface* raw_interface = interface.get();
  {
    fbl::AutoLock lock(&lock_);
    // We need to do this first before adding the child node.
    interfaces_.push_back(std::move(interface));
  }

  zx::result controller =
      raw_interface->AddChild(composite_node_.borrow(), outgoing(), name, std::move(properties));

  zx_status_t status;
  std::unique_ptr<UsbInterface> failed;
  {
    fbl::AutoLock lock(&lock_);
    // The controller is set under the lock because a child driver may concurrently call
    // ClaimInterface(), which calls AsyncRemove() on this interface.
    status = controller.is_ok() ? raw_interface->SetController(std::move(*controller))
                                : controller.status_value();
    if (status != ZX_OK) {
      failed = TakeInterface(raw_interface);
    }
  }

  failed.reset();
  return status;
}

zx_status_t UsbComposite::AddInterface(const usb_interface_descriptor_t* interface_desc,
                                       size_t length) {
  zx::result client = incoming_->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (client.is_error()) {
    fdf::error("Failed to connect fidl protocol: {}", client.status_string());
    return client.error_value();
  }

  zx::result interface =
      UsbInterface::Create(this, usb_, std::move(*client), interface_desc, length, dispatcher());
  if (interface.is_error()) {
    return interface.error_value();
  }

  char name[20];
  snprintf(name, sizeof(name), "ifc-%03d", interface_desc->b_interface_number);

  std::vector<fuchsia_driver_framework::NodeProperty2> props = {
      fdf::MakeProperty2(bind_fuchsia::PROTOCOL, bind_fuchsia_usb::BIND_PROTOCOL_INTERFACE),
      // Set fuchsia.Service explicitly so driver_manager does not synthesize conflicting
      // fuchsia.Service properties from both fuchsia.hardware.usb.UsbService and
      // fuchsia.hardware.usb.composite.Service offers.
      fdf::MakeProperty2(bind_fuchsia::SERVICE, fuchsia_hardware_usb::UsbService::Name),
      fdf::MakeProperty2(bind_fuchsia_usb::VID, static_cast<uint32_t>(device_desc_.id_vendor)),
      fdf::MakeProperty2(bind_fuchsia_usb::PID, static_cast<uint32_t>(device_desc_.id_product)),
      fdf::MakeProperty2(bind_fuchsia_usb::CLASS, static_cast<uint32_t>((*interface)->usb_class())),
      fdf::MakeProperty2(bind_fuchsia_usb::SUBCLASS,
                         static_cast<uint32_t>((*interface)->usb_subclass())),
      fdf::MakeProperty2(bind_fuchsia_usb::PROTOCOL,
                         static_cast<uint32_t>((*interface)->usb_protocol())),
  };

  return PublishInterface(std::move(*interface), name, std::move(props));
}

zx_status_t UsbComposite::AddInterfaceAssoc(const usb_interface_assoc_descriptor_t* assoc_desc,
                                            size_t length) {
  // Reserve all interfaces belonging to this IAD before creating the child UsbInterface so
  // duplicate interface numbers are rejected before enabling hardware endpoints.
  std::bitset<UINT8_MAX + 1> claimed_interfaces;
  auto rollback = fit::defer([this, &claimed_interfaces] {
    if (claimed_interfaces.none()) {
      return;
    }
    fbl::AutoLock lock(&lock_);
    for (size_t i = 0; i < claimed_interfaces.size(); ++i) {
      if (claimed_interfaces.test(i)) {
        interface_statuses_[i] = InterfaceStatus::AVAILABLE;
      }
    }
  });
  {
    fbl::AutoLock lock(&lock_);
    usb::UnownedInterfaceList assoc_list(const_cast<usb_interface_assoc_descriptor_t*>(assoc_desc),
                                         length, true);
    for (const auto& intf : assoc_list) {
      if (intf.association() != assoc_desc) {
        break;
      }
      const uint8_t intf_num = intf.descriptor()->b_interface_number;
      if (interface_statuses_[intf_num] != InterfaceStatus::AVAILABLE) {
        fdf::error(
            "Duplicate interface number {} in IAD (first={}, count={}, vid=0x{:04x}, pid=0x{:04x})",
            intf_num, assoc_desc->b_first_interface, assoc_desc->b_interface_count,
            le16toh(device_desc_.id_vendor), le16toh(device_desc_.id_product));
        return ZX_ERR_ALREADY_BOUND;
      }
      interface_statuses_[intf_num] = InterfaceStatus::CLAIMED;
      claimed_interfaces.set(intf_num);
    }
    if (claimed_interfaces.none()) {
      fdf::error("IAD (first={}, count={}, vid=0x{:04x}, pid=0x{:04x}) contains no interfaces",
                 assoc_desc->b_first_interface, assoc_desc->b_interface_count,
                 le16toh(device_desc_.id_vendor), le16toh(device_desc_.id_product));
      return ZX_ERR_INVALID_ARGS;
    }
  }

  zx::result client = incoming_->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (client.is_error()) {
    fdf::error("Failed to connect fidl protocol: {}", client.status_string());
    return client.error_value();
  }

  zx::result interface =
      UsbInterface::Create(this, usb_, std::move(*client), assoc_desc, length, dispatcher());
  if (interface.is_error()) {
    return interface.error_value();
  }

  char name[20];
  snprintf(name, sizeof(name), "asc-%03d", assoc_desc->b_first_interface);

  std::vector<fuchsia_driver_framework::NodeProperty2> props = {
      fdf::MakeProperty2(bind_fuchsia::PROTOCOL,
                         bind_fuchsia_usb::BIND_PROTOCOL_INTERFACE_ASSOCIATION),
      // Set fuchsia.Service explicitly so driver_manager does not synthesize conflicting
      // fuchsia.Service properties from both fuchsia.hardware.usb.UsbService and
      // fuchsia.hardware.usb.composite.Service offers.
      fdf::MakeProperty2(bind_fuchsia::SERVICE, fuchsia_hardware_usb::UsbService::Name),
      fdf::MakeProperty2(bind_fuchsia_usb::VID, static_cast<uint32_t>(device_desc_.id_vendor)),
      fdf::MakeProperty2(bind_fuchsia_usb::PID, static_cast<uint32_t>(device_desc_.id_product)),
      fdf::MakeProperty2(bind_fuchsia_usb::CLASS, static_cast<uint32_t>((*interface)->usb_class())),
      fdf::MakeProperty2(bind_fuchsia_usb::SUBCLASS,
                         static_cast<uint32_t>((*interface)->usb_subclass())),
      fdf::MakeProperty2(bind_fuchsia_usb::PROTOCOL,
                         static_cast<uint32_t>((*interface)->usb_protocol())),
  };

  zx_status_t status = PublishInterface(std::move(*interface), name, std::move(props));
  if (status == ZX_OK) {
    rollback.cancel();
  }
  return status;
}

zx_status_t UsbComposite::AddInterfaces() {
  const std::span<const uint8_t> config_bytes = GetConfigurationDescriptorBytes();
  if (config_bytes.empty()) {
    fdf::error("Malformed USB descriptor detected!");
    return ZX_ERR_INTERNAL;
  }
  const usb::UnownedInterfaceList interface_list(const_cast<uint8_t*>(config_bytes.data()),
                                                 config_bytes.size(), true);
  const usb_interface_assoc_descriptor_t* pending_assoc = nullptr;
  size_t pending_assoc_length = 0;
  auto flush_pending_assoc = [&]() -> zx_status_t {
    if (pending_assoc == nullptr) {
      return ZX_OK;
    }
    const usb_interface_assoc_descriptor_t* assoc_desc = pending_assoc;
    const size_t assoc_len = pending_assoc_length;
    pending_assoc = nullptr;
    pending_assoc_length = 0;
    return AddInterfaceAssoc(assoc_desc, assoc_len);
  };

  for (const auto& interface : interface_list) {
    if (!interface.descriptor()) {
      fdf::error("Malformed USB descriptor detected!");
      return ZX_ERR_INTERNAL;
    }

    if (interface.association()) {
      if (pending_assoc != interface.association()) {
        if (zx_status_t status = flush_pending_assoc(); status != ZX_OK) {
          return status;
        }
        pending_assoc = interface.association();
      }
      const uint8_t* assoc_start = reinterpret_cast<const uint8_t*>(pending_assoc);
      const uint8_t* intf_end =
          reinterpret_cast<const uint8_t*>(interface.descriptor()) + interface.length(true);
      pending_assoc_length = static_cast<size_t>(intf_end - assoc_start);
      continue;
    }

    if (zx_status_t status = flush_pending_assoc(); status != ZX_OK) {
      return status;
    }

    auto intf_num = interface.descriptor()->b_interface_number;
    InterfaceStatus intf_status;
    {
      fbl::AutoLock lock(&lock_);

      // Only create a child device if no child interface has claimed this interface.
      intf_status = interface_statuses_[intf_num];
    }

    if (intf_status == InterfaceStatus::AVAILABLE) {
      auto status = AddInterface(interface.descriptor(), interface.length(true));
      if (status != ZX_OK) {
        return status;
      }

      fbl::AutoLock lock(&lock_);

      // If another interface claimed |intf_num| while PublishInterface() was in flight,
      // ClaimInterface() already removed the child interface and marked it CLAIMED.
      if (interface_statuses_[intf_num] == InterfaceStatus::AVAILABLE) {
        interface_statuses_[intf_num] = InterfaceStatus::CHILD_DEVICE;
      }
    }
  }

  return flush_pending_assoc();
}

zx::result<UsbInterface*> UsbComposite::VerifyActiveInterface(const UsbInterface* caller) {
  if (caller == nullptr) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  for (const auto& entry : interfaces_) {
    if (entry.get() == caller) {
      return zx::ok(entry.get());
    }
  }
  for (const auto& entry : removed_interfaces_) {
    if (entry.get() == caller) {
      return zx::error(ZX_ERR_IO_NOT_PRESENT);
    }
  }
  return zx::error(ZX_ERR_INVALID_ARGS);
}

std::vector<std::unique_ptr<UsbInterface>>::iterator UsbComposite::FindInterfaceById(
    uint8_t interface_id) {
  for (auto it = interfaces_.begin(); it != interfaces_.end(); ++it) {
    if ((*it)->ContainsInterface(interface_id)) {
      return it;
    }
  }
  return interfaces_.end();
}

zx_status_t UsbComposite::ClaimInterface(uint8_t interface_id, UsbInterface* claimant,
                                         const usb_interface_descriptor_t* desc,
                                         size_t copy_length) {
  if (claimant == nullptr || desc == nullptr || copy_length < sizeof(usb_interface_descriptor_t)) {
    return ZX_ERR_INVALID_ARGS;
  }

  fbl::AutoLock lock(&lock_);

  if (zx::result<UsbInterface*> active = VerifyActiveInterface(claimant); active.is_error()) {
    return active.error_value();
  }

  auto target_it = FindInterfaceById(interface_id);
  if (target_it == interfaces_.end()) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (target_it->get() == claimant) {
    return ZX_ERR_ALREADY_BOUND;
  }
  if (interface_statuses_[interface_id] == InterfaceStatus::CLAIMED) {
    // The interface has already been claimed by a different interface.
    return ZX_ERR_ALREADY_BOUND;
  }

  // Allocate the claimant's expanded descriptor buffer before removing the target interface so an
  // allocation failure never leaves the target orphaned.
  zx::result<fbl::Array<uint8_t>> new_descriptors =
      claimant->AllocateClaimedDescriptorsBuffer(copy_length);
  if (new_descriptors.is_error()) {
    return new_descriptors.error_value();
  }

  // Capture the target's actual active endpoint offsets before removing it so non-zero alternate
  // settings remain tracked accurately after ownership transfers.
  const UsbInterface::ActiveEndpointOffsetsArray target_active_offsets =
      (*target_it)->ActiveEndpointOffsets();

  // Remove the target interface (whether CHILD_DEVICE or still AVAILABLE during PublishInterface())
  // before committing descriptors onto the claimant.
  (*target_it)->AsyncRemove();
  removed_interfaces_.push_back(std::move(*target_it));
  interfaces_.erase(target_it);

  // Mark both the newly claimed interface and all interfaces already owned by the claimant as
  // CLAIMED so another sibling cannot claim the claimant's primary interface and orphan its other
  // claimed interfaces.
  interface_statuses_[interface_id] = InterfaceStatus::CLAIMED;
  const std::bitset<UINT8_MAX + 1> claimant_interfaces = claimant->OwnedInterfaces();
  for (size_t id = 0; id < claimant_interfaces.size(); ++id) {
    if (claimant_interfaces.test(id)) {
      interface_statuses_[id] = InterfaceStatus::CLAIMED;
    }
  }

  claimant->CommitClaimedDescriptors(std::move(*new_descriptors), desc, copy_length,
                                     target_active_offsets);

  return ZX_OK;
}

zx_status_t UsbComposite::SetInterface(uint8_t interface_id, uint8_t alt_setting,
                                       const UsbInterface* caller) {
  fbl::AutoLock lock(&lock_);

  zx::result<UsbInterface*> active = VerifyActiveInterface(caller);
  if (active.is_error()) {
    return active.error_value();
  }
  if (zx_status_t status = (*active)->CheckInterfaceAccess(interface_id); status != ZX_OK) {
    return status;
  }
  return (*active)->SetAltSetting(interface_id, alt_setting);
}

zx_status_t UsbComposite::GetAdditionalDescriptorList(uint8_t last_interface_id,
                                                      uint8_t* out_desc_list, size_t desc_count,
                                                      size_t* out_desc_actual) {
  *out_desc_actual = 0;

  const std::span<const uint8_t> config_bytes = GetConfigurationDescriptorBytes();
  if (config_bytes.empty()) {
    fdf::error("Malformed USB descriptor detected!");
    return ZX_ERR_INTERNAL;
  }
  usb::UnownedInterfaceList intf_list(const_cast<uint8_t*>(config_bytes.data()),
                                      config_bytes.size(), true);
  for (const auto& intf : intf_list) {
    if (!intf.descriptor()) {
      fdf::error("Malformed USB descriptor detected!");
      return ZX_ERR_INTERNAL;
    }
    // We are only interested in descriptors past the last stored descriptor
    // for the current interface.
    if (intf.descriptor()->b_interface_number > last_interface_id) {
      const size_t offset =
          reinterpret_cast<const uint8_t*>(intf.descriptor()) - config_bytes.data();
      const size_t length = config_bytes.size() - offset;
      if (length > desc_count) {
        return ZX_ERR_BUFFER_TOO_SMALL;
      }
      memcpy(out_desc_list, intf.descriptor(), length);
      *out_desc_actual = length;
      return ZX_OK;
    }
  }
  return ZX_OK;
}

zx_status_t UsbComposite::Init() {
  // Parent must support USB protocol.
  if (!usb_.is_valid()) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  usb_.GetDeviceDescriptor(&device_desc_);

  auto configuration = usb_.GetConfiguration();
  size_t desc_length;
  auto status = usb_.GetConfigurationDescriptorLength(configuration, &desc_length);
  if (status != ZX_OK) {
    return status;
  }

  fbl::AllocChecker ac;
  auto desc_bytes = new (&ac) uint8_t[desc_length];
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  config_desc_.reset(desc_bytes, desc_length);

  size_t actual;
  status = usb_.GetConfigurationDescriptor(configuration, desc_bytes, desc_length, &actual);
  if (status == ZX_OK && actual != desc_length) {
    status = ZX_ERR_IO;
  }
  return status;
}

}  // namespace usb_composite

FUCHSIA_DRIVER_EXPORT2(usb_composite::UsbComposite);
