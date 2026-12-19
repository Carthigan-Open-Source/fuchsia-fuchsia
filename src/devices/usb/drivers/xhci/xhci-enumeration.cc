// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/xhci-enumeration.h"

#include <endian.h>
#include <fuchsia/hardware/usb/descriptor/c/banjo.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <optional>
#include <utility>

#include <fbl/ref_ptr.h>
#include <usb/descriptors.h>

#include "src/devices/usb/drivers/xhci/registers.h"
#include "src/devices/usb/drivers/xhci/usb-xhci.h"
#include "src/devices/usb/drivers/xhci/xhci-context.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_xhci {

fpromise::promise<usb_device_descriptor_t, zx_status_t> GetDeviceDescriptor(UsbXhci* hci,
                                                                            uint8_t slot_id,
                                                                            uint16_t length) {
  ZX_DEBUG_ASSERT(slot_id != 0 && length <= sizeof(usb_device_descriptor_t));
  std::optional<OwnedRequest> request_wrapper;
  zx_status_t alloc_status =
      OwnedRequest::Alloc(&request_wrapper, length, 0, hci->UsbHciGetRequestSize());
  if (alloc_status != ZX_OK) {
    fdf::error("GetDeviceDescriptor request allocation failed: {}",
               zx_status_get_string(alloc_status));
    return fpromise::make_result_promise<usb_device_descriptor_t, zx_status_t>(
        fpromise::error(alloc_status));
  }
  ZX_DEBUG_ASSERT(request_wrapper.has_value());
  usb_request_t* request = request_wrapper->request();
  request->header.device_id = slot_id - 1;
  request->header.ep_address = 0;
  request->setup.bm_request_type = kStandardDeviceIn;
  request->setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice);
  request->setup.w_index = 0;
  request->setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  request->setup.w_length = length;
  request->direct = true;
  return hci->UsbHciRequestQueue(std::move(*request_wrapper))
      .then([=](fpromise::result<OwnedRequest, void>& result)
                -> fpromise::result<usb_device_descriptor_t, zx_status_t> {
        auto& request = result.value();
        zx_status_t status = request.request()->response.status;
        if (status != ZX_OK) {
          if (status == ZX_ERR_IO_NOT_PRESENT) {
            fdf::warn("GetDeviceDescriptor request failed {}", zx_status_get_string(status));
          } else {
            fdf::error("GetDeviceDescriptor request failed {}", zx_status_get_string(status));
          }
          return fpromise::error(status);
        }
        if (request.request()->response.actual != length) {
          fdf::error("GetDeviceDescriptor request expected {} bytes, got {}", length,
                     request.request()->response.actual);
          return fpromise::error(ZX_ERR_IO);
        }
        usb_device_descriptor_t descriptor{};
        ssize_t actual = request.CopyFrom(&descriptor, length, 0);
        if (std::cmp_not_equal(actual, length)) {
          fdf::error("GetDeviceDescriptor CopyFrom expected {} bytes, got {}", length, actual);
          return fpromise::error(ZX_ERR_IO);
        }
        if (descriptor.b_descriptor_type != fdescriptor::DescriptorType::kDevice) {
          fdf::error("GetDeviceDescriptor got bad descriptor type: {}",
                     descriptor.b_descriptor_type);
          return fpromise::error(ZX_ERR_IO);
        }
        return fpromise::ok(descriptor);
      })
      .box();
}

fpromise::promise<uint8_t, zx_status_t> GetMaxPacketSize(UsbXhci* hci, uint8_t slot_id) {
  // Read the first 8 bytes of the descriptor only, to get the max packet size.
  return GetDeviceDescriptor(hci, slot_id, 8)
      .and_then(
          [](const usb_device_descriptor_t& descriptor) -> fpromise::result<uint8_t, zx_status_t> {
            return fpromise::ok(descriptor.b_max_packet_size0);
          })
      .box();
}

namespace {

fpromise::promise<void, zx_status_t> UpdateMaxPacketSize(UsbXhci* hci, uint8_t slot_id) {
  // Read the first 8 bytes of the device descriptor to obtain bMaxPacketSize0
  // (certain non-Full-Speed devices also require this read before the full
  // descriptor read) and, for Full-Speed devices, update EP0 MAX_PACKET_SIZE.
  return GetMaxPacketSize(hci, slot_id)
      .and_then([=](const uint8_t& packet_size) -> fpromise::promise<void, zx_status_t> {
        std::optional<usb_speed_t> speed = hci->GetDeviceSpeed(slot_id);
        if (!speed.has_value()) {
          return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
        }
        // Per USB 2.0 §5.5.3 and §9.6.1 Table 9-8, Low-Speed Default Control
        // Pipe bMaxPacketSize0 is fixed at 8 bytes.
        if (speed.value() == fdescriptor::UsbSpeed::kLow && packet_size != 8) {
          fdf::error("Slot {} reported invalid Low-Speed bMaxPacketSize0: {}", slot_id,
                     packet_size);
          return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO);
        }
        if (speed.value() != fdescriptor::UsbSpeed::kFull) {
          return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
        }
        if (!UsbXhci::IsValidFullSpeedEndpoint0MaxPacketSize(packet_size)) {
          fdf::error("Slot {} reported invalid Full-Speed bMaxPacketSize0: {}", slot_id,
                     packet_size);
          return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO);
        }
        return hci->SetMaxPacketSizeCommand(slot_id, packet_size)
            .and_then([slot_id](TRB*& result) -> fpromise::result<void, zx_status_t> {
              auto completion_event = static_cast<CommandCompletionEvent*>(result);
              if (completion_event->CompletionCode() != CommandCompletionEvent::Success) {
                fdf::error("Slot {} SetMaxPacketSize failed: {}", slot_id,
                           completion_event->CompletionCode());
                return fpromise::error(ZX_ERR_IO);
              }
              return fpromise::ok();
            });
      })
      .box();
}

}  // namespace

struct AsyncState : public fbl::RefCounted<AsyncState> {
  // The current slot that is being enumerated
  std::optional<uint8_t> slot;
};

// Retries enumeration if we get a USB transaction error.
// See section 4.3 of revision 1.2 of the xHCI specification for details
fpromise::promise<void, zx_status_t> RetryEnumeration(UsbXhci* hci, uint8_t port,
                                                      std::optional<HubInfo> hub_info,
                                                      const fbl::RefPtr<AsyncState>& state) {
  // Take the current slot out of state, so the error handler won't try to disable the slot a second
  // time.
  uint8_t old_slot = *state->slot;
  state->slot = std::nullopt;

  // Disabling the slot is required due to https://fxbug.dev/42118061
  return hci->DisableSlotCommand(old_slot)
      .and_then([=]() -> TRBPromise {
        // DisableSlotCommand will never return an error in the TRB.
        // Failure to disable a slot is considered a fatal error, and will result in
        // ZX_ERR_BAD_STATE being returned.
        return hci->EnableSlotCommand();
      })
      .and_then([=](TRB*& result) -> TRBPromise {
        auto completion_event = static_cast<CommandCompletionEvent*>(result);
        if (completion_event->CompletionCode() != CommandCompletionEvent::Success) {
          fdf::error("Enable slot command failed: {}", completion_event->CompletionCode());
          return fpromise::make_error_promise(ZX_ERR_IO);
        }
        // After successfully obtaining a device slot, issue an Address Device command and enable
        // its default control endpoint.
        state->slot = static_cast<uint8_t>(completion_event->SlotID());
        hci->SetDeviceInformation(*state->slot, port, hub_info);

        // For the second attempt, BSR should be set to true. Section 4.3.4.
        return hci->AddressDeviceCommand(*state->slot, port, hub_info, /*bsr=*/true);
      })
      .and_then([=](TRB*& result) -> fpromise::promise<void, zx_status_t> {
        // If we fail during the retry, give up.
        auto completion_event = static_cast<CommandCompletionEvent*>(result);
        if (completion_event->CompletionCode() != CommandCompletionEvent::Success) {
          fdf::error("Address device command failed: {}", completion_event->CompletionCode());
          return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO);
        }
        return UpdateMaxPacketSize(hci, *state->slot);
      })
      .and_then([=] {
        // Issue a SET_ADDRESS request to the device
        return hci->AddressDeviceCommand(*state->slot, port);
      })
      .and_then([=](TRB*& result) -> fpromise::result<void, zx_status_t> {
        auto completion_event = static_cast<CommandCompletionEvent*>(result);
        if (completion_event->CompletionCode() != CommandCompletionEvent::Success) {
          fdf::error("Address device command failed: {}", completion_event->CompletionCode());
          return fpromise::error(ZX_ERR_IO);
        }
        return fpromise::ok();
      })
      .box();
}

fpromise::promise<void, zx_status_t> EnumerateDevice(UsbXhci* hci, uint8_t port,
                                                     std::optional<HubInfo> hub_info) {
  auto state = fbl::MakeRefCounted<AsyncState>();

  // Obtain a Device Slot for the newly attached device
  return hci->EnableSlotCommand()
      .and_then([=](TRB*& result) -> TRBPromise {
        auto completion_event = static_cast<CommandCompletionEvent*>(result);
        if (completion_event->CompletionCode() != CommandCompletionEvent::Success) {
          fdf::error("Enable slot command failed: {}", completion_event->CompletionCode());
          return fpromise::make_error_promise(ZX_ERR_IO);
        }
        // After successfully obtaining a device slot,
        // issue an Address Device command and enable its default control endpoint.
        state->slot = static_cast<uint8_t>(completion_event->SlotID());
        hci->SetDeviceInformation(*state->slot, port, hub_info);

        // For the first attempt, BSR should be set to false. Section 4.3.4.
        return hci->AddressDeviceCommand(*state->slot, port, hub_info, /*bsr=*/false);
      })
      .and_then([=](TRB*& result) -> fpromise::promise<void, zx_status_t> {
        // Check for errors and retry if the device refuses the SET_ADDRESS command
        auto completion_event = static_cast<CommandCompletionEvent*>(result);
        if (completion_event->CompletionCode() == CommandCompletionEvent::UsbTransactionError) {
          if (!hci->GetDeviceSpeed(*state->slot).has_value()) {
            fdf::warn("Slot {} disconnected after AddressDevice transaction error.", *state->slot);
            return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
          }
          fdf::error("Address device command failed with transaction error.");
          fdf::info("Retrying enumeration.");
          return RetryEnumeration(hci, port, hub_info, state);
        }
        if (completion_event->CompletionCode() != CommandCompletionEvent::Success) {
          fdf::error("Address device failed error: {}", completion_event->CompletionCode());
          return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO);
        }
        return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
      })
      .and_then([=]() -> fpromise::promise<void, zx_status_t> {
        std::optional<usb_speed_t> speed = hci->GetDeviceSpeed(*state->slot);
        if (!speed.has_value()) {
          return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
        }
        if (speed.value() != fdescriptor::UsbSpeed::kSuper) {
          // See USB 2.0 specification (revision 2.0) section 9.2.6
          return hci->Timeout(kPrimaryInterrupter, zx::deadline_after(zx::msec(10)))
              .discard_value();
        }
        return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
      })
      .and_then([=] {
        // Re-runs on retries (Evaluate Context is FS-only) to avoid extra state.
        return UpdateMaxPacketSize(hci, *state->slot);
      })
      .and_then([=]() -> fpromise::promise<usb_device_descriptor_t, zx_status_t> {
        // Now read the whole descriptor.
        return GetDeviceDescriptor(hci, *state->slot, sizeof(usb_device_descriptor_t));
      })
      .and_then([=](usb_device_descriptor_t& descriptor) -> fpromise::result<void, zx_status_t> {
        std::optional<usb_speed_t> speed = hci->GetDeviceSpeed(*state->slot);
        if (!speed.has_value()) {
          return fpromise::error(ZX_ERR_IO_NOT_PRESENT);
        }
        hci->CreateDeviceInspectNode(*state->slot, le16toh(descriptor.id_vendor),
                                     le16toh(descriptor.id_product));

        // Online the device, making it visible to the DDK (enumeration has completed)
        zx_status_t status = hci->DeviceOnline(*state->slot, port, speed.value());
        if (status != ZX_OK) {
          if (status == ZX_ERR_IO_NOT_PRESENT) {
            fdf::warn("DeviceOnline aborted: {}", zx_status_get_string(status));
          } else {
            fdf::error("DeviceOnline failed: {}", zx_status_get_string(status));
          }
          return fpromise::error(status);
        }
        fdf::debug("Enumeration successful");
        return fpromise::ok();
      })
      .or_else([=](const zx_status_t& status) -> fpromise::result<void, zx_status_t> {
        // Clean up the slot if we didn't successfully enumerate.
        if (status == ZX_ERR_IO_NOT_PRESENT) {
          fdf::warn("Enumeration aborted: {}", zx_status_get_string(status));
        } else {
          fdf::error("Enumeration failed: {}", zx_status_get_string(status));
        }
        if (state->slot.has_value()) {
          hci->ScheduleTask(kPrimaryInterrupter, hci->DisableSlotCommand(*state->slot));
        }
        return fpromise::error(status);
      })
      .box();
}

}  // namespace usb_xhci
