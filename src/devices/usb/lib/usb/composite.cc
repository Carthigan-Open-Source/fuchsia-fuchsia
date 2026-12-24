// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/errors.h>

#include <bitset>
#include <cstdint>
#include <limits>
#include <optional>
#include <span>

#include <usb/composite.h>
#include <usb/interface-list.h>

namespace usb {

zx::result<> ClaimAdditionalInterfaces(
    fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb,
    fidl::UnownedClientEnd<fuchsia_hardware_usb_composite::Composite> composite,
    fit::function<bool(const usb_interface_info_descriptor_t&)> want_interface) {
  if (!usb.is_valid() || !composite.is_valid() || !want_interface) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  fidl::WireResult owned_result = fidl::WireCall(usb)->GetDescriptors();
  if (!owned_result.ok()) {
    return zx::error(owned_result.status());
  }
  if (owned_result->is_error()) {
    return zx::error(owned_result->error_value());
  }

  std::bitset<std::numeric_limits<uint8_t>::max() + 1> owned_interfaces;
  const fidl::VectorView<uint8_t>& owned_descs = owned_result->value()->descriptors;
  usb_descriptors::DescriptorIter owned_iter(
      std::span<const uint8_t>{owned_descs.data(), owned_descs.size()});
  while (const usb_interface_info_descriptor_t* intf =
             owned_iter.NextInterface(/*skip_alt=*/true)) {
    owned_interfaces.set(intf->b_interface_number);
  }
  if (owned_interfaces.none()) {
    return zx::error(ZX_ERR_INTERNAL);
  }

  fidl::WireResult config_num_result = fidl::WireCall(usb)->GetConfiguration();
  if (!config_num_result.ok()) {
    return zx::error(config_num_result.status());
  }

  fidl::WireResult config_result =
      fidl::WireCall(usb)->GetConfigurationDescriptor(config_num_result->configuration);
  if (!config_result.ok()) {
    return zx::error(config_result.status());
  }
  if (config_result->is_error()) {
    return zx::error(config_result->error_value());
  }

  const fidl::VectorView<uint8_t>& config_descs = config_result->value()->descriptor;
  usb_descriptors::DescriptorIter config_iter(
      std::span<const uint8_t>{config_descs.data(), config_descs.size()});
  std::optional<usb_descriptors::DescriptorIter> after_owned;
  while (const usb_interface_info_descriptor_t* intf =
             config_iter.NextInterface(/*skip_alt=*/true)) {
    if (owned_interfaces.test(intf->b_interface_number)) {
      after_owned = config_iter;
    }
  }
  if (!after_owned.has_value()) {
    return zx::error(ZX_ERR_INTERNAL);
  }

  while (const usb_interface_info_descriptor_t* intf =
             after_owned->NextInterface(/*skip_alt=*/true)) {
    if (!want_interface(*intf)) {
      break;
    }
    fidl::WireResult claim_result =
        fidl::WireCall(composite)->ClaimInterface(intf->b_interface_number);
    if (!claim_result.ok()) {
      return zx::error(claim_result.status());
    }
    if (claim_result->is_error()) {
      return zx::error(claim_result->error_value());
    }
  }

  return zx::ok();
}

}  // namespace usb
