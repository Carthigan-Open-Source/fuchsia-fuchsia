// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_COMPOSITE_H_
#define SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_COMPOSITE_H_

#include <fidl/fuchsia.hardware.usb.composite/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/fit/function.h>
#include <lib/zx/result.h>

#include <usb/descriptors.h>

namespace usb {

// Reads the caller's owned descriptors via |usb| (GetDescriptors) and the active configuration
// descriptor (GetConfiguration + GetConfigurationDescriptor), then walks subsequent alternate-0
// interfaces in wire order following the caller's last owned interface and claims each consecutive
// interface via |composite| for which |want_interface| returns true, stopping at the first
// alternate-0 interface for which |want_interface| returns false.
//
// Performs synchronous FIDL calls, so DFv2 drivers invoking this on a driver dispatcher must enable
// allow_sync_calls in their component manifest.
//
// Returns zx::ok() if all matching consecutive interfaces are claimed (or if none follow), or the
// first transport or protocol error encountered.
zx::result<> ClaimAdditionalInterfaces(
    fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb,
    fidl::UnownedClientEnd<fuchsia_hardware_usb_composite::Composite> composite,
    fit::function<bool(const usb_interface_info_descriptor_t&)> want_interface);

}  // namespace usb

#endif  // SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_COMPOSITE_H_
