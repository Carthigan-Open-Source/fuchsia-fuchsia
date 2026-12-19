// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_HUB_USB_HUB_H_
#define SRC_DEVICES_USB_DRIVERS_USB_HUB_USB_HUB_H_
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/usb/bus/cpp/banjo.h>
#include <fuchsia/hardware/usb/hub/cpp/banjo.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/zx/result.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <functional>
#include <memory>
#include <optional>
#include <span>
#include <utility>
#include <vector>

#include <fbl/array.h>
#include <fbl/auto_lock.h>
#include <fbl/hard_int.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/mutex.h>
#include <fbl/null_lock.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/descriptors.h>
#include <usb/request-fidl.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_hub {

// Maximum length of a control request.
constexpr auto kMaxRequestLength = 32;

// Hub Status Bit
constexpr auto hubStatusBit = 1;

DEFINE_HARD_INT(PortNumber, uint8_t)
DEFINE_HARD_INT(PortArrayIndex, uint8_t)

struct PortStatus : public fbl::DoublyLinkedListable<PortStatus*> {
  usb_port_status_t status{};
  bool connected = false;
  bool reset_pending = false;
  bool link_active = false;
  usb_speed_t GetSpeed(usb_speed_t hub_speed) const;
  void Reset();
};

class UsbHubDevice : public fdf::DriverBase2, public ddk::UsbHubInterfaceProtocol<UsbHubDevice> {
 public:
  static constexpr std::string_view kDriverName = "usb-hub";

  UsbHubDevice() : fdf::DriverBase2(kDriverName) {}

  explicit UsbHubDevice(fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb)
      : fdf::DriverBase2(kDriverName), usb_(std::move(usb)) {}

  ~UsbHubDevice() override;

  // fdf::DriverBase2 implementation.
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // Synchronously resets a port
  zx_status_t UsbHubInterfaceResetPort(uint32_t port);

  // Retrieves the status of a port.
  zx::result<usb_port_status_t> GetPortStatus(PortNumber port);

  zx_status_t SetFeature(uint8_t request_type, uint16_t feature, uint16_t index);

  zx_status_t ClearFeature(uint8_t request_type, uint16_t feature, uint16_t index);

  // Public for testing. Stops further interrupt queuing, cancels the
  // interrupt endpoint, and schedules port teardown; may return while a
  // request is still with the parent or port teardown is still running.
  // Subsequent sequential calls return ZX_OK immediately; callers must not
  // race Shutdown() against Stop() or destruction.
  zx_status_t Shutdown();

  // Public for testing. async_execution_context_ is a NullLock, so callers
  // must synchronize with the driver dispatcher after its final mutation of
  // pending_enumeration_list_.
  bool HasPendingEnumerationsForTesting() {
    fbl::AutoLock l(&async_execution_context_);
    return !pending_enumeration_list_.is_empty();
  }
  zx::result<usb_hub_descriptor_t> GetUsbHubDescriptor(uint16_t type) {
    std::array<uint8_t, sizeof(usb_hub_descriptor_t)> buffer{};
    zx::result<size_t> result =
        ControlIn(kClassDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
                  usb_descriptor_w_value(type), 0, buffer);
    if (result.is_error()) {
      return result.take_error();
    }
    size_t request_size = result.value();
    constexpr size_t kHubHeaderSize = 7;
    if (request_size < kHubHeaderSize) {
      fdf::error("Size of hub descriptor less than minimum header size");
      return zx::error(ZX_ERR_IO_REFUSED);
    }
    usb_hub_descriptor_t hub_descriptor{};
    size_t copy_size = std::min(request_size, sizeof(hub_descriptor));
    const auto* usb_descriptor = reinterpret_cast<const usb_descriptor_header_t*>(buffer.data());
    if (request_size > sizeof(hub_descriptor) || usb_descriptor->b_length != copy_size) {
      fdf::error("Buffer too small or mismatched descriptor length");
      return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
    }
    const auto* desc_header = reinterpret_cast<const usb_hub_descriptor_t*>(buffer.data());
    size_t bitmap_bytes = 2 * ((desc_header->b_nbr_ports / 8) + 1);
    if (request_size < kHubHeaderSize + bitmap_bytes) {
      fdf::error("Size of hub descriptor less than minimum struct size");
      return zx::error(ZX_ERR_IO_REFUSED);
    }
    memcpy(&hub_descriptor, buffer.data(), copy_size);
    return zx::ok(hub_descriptor);
  }

 private:
  zx::result<> InitInterruptEndpoint();
  // Powers on all ports on the hub
  zx_status_t PowerOnPorts();

  void InterruptComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  void OnInterruptEndpointUnbind(fidl::UnbindInfo info);

  zx::result<uint64_t> PrepareInterruptRequest(usb::FidlRequest& request);

  void QueueInterruptRequest(usb::FidlRequest request);

  // Updates the status of all ports on the hub
  zx_status_t GetPortStatus();

  void HandlePortStatusChanged(PortNumber port) __TA_REQUIRES(async_execution_context_);

  // Starts the interrupt loop
  zx_status_t StartInterruptLoop();

  // Disconnects any connected ports during error handling or shutdown
  void DisconnectAllPorts();

  // Resets a port
  zx_status_t ResetPort(PortNumber port);

  // Obtains the 1-based port number from a PortStatus reference
  PortNumber GetPortNumber(const PortStatus& status);

  // Begins enumeration of the next device on the hub
  void EnumerateNext() __TA_REQUIRES(async_execution_context_);

  // Starts the enumeration process for a specified port number
  void BeginEnumeration(PortNumber port);

  // Invoked when a device is attached to the hub. Returns true if a new
  // connection was queued, or false if an in-flight reset was kept in place.
  bool HandleDeviceConnected(PortNumber port) __TA_REQUIRES(async_execution_context_);

  enum class DisconnectMode : uint8_t {
    kAdvanceEnumeration,
    kTeardown,
  };

  // Invoked when a device is disconnected from the hub
  void HandleDeviceDisconnected(PortNumber port,
                                DisconnectMode mode = DisconnectMode::kAdvanceEnumeration)
      __TA_REQUIRES(async_execution_context_);

  // Invoked when a device finishes resetting. Not called when invoked from usb-fwloader.
  void HandleResetComplete(PortNumber port) __TA_REQUIRES(async_execution_context_);

  PortArrayIndex PortNumberToIndex(PortNumber port) {
    fbl::AutoLock lock(&async_execution_context_);
    // NOTE -- This read is safe even if not done from async context
    // since size() is expected to be constant after initialization.
    ZX_ASSERT((port.value() > 0) && (port.value() <= port_status_.size()));
    return PortArrayIndex(port.value() - 1);
  }

  PortNumber IndexToPortNumber(PortArrayIndex index) {
    fbl::AutoLock lock(&async_execution_context_);
    // NOTE -- This read is safe even if not done from async context
    // since size() is expected to be constant after initialization.
    ZX_ASSERT((index.value() >= 0) && (index.value() < port_status_.size()));
    return PortNumber(index.value() + 1);
  }

  zx::result<size_t> ControlTransfer(uint8_t request_type, uint8_t request, uint16_t value,
                                     uint16_t index, std::span<uint8_t> read_buffer);

  zx::result<size_t> ControlIn(uint8_t request_type, uint8_t request, uint16_t value,
                               uint16_t index, std::span<uint8_t> read_buffer);

  zx_status_t ControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index);

  std::atomic<bool> shutting_down_ = false;
  std::atomic<bool> endpoint_unbound_ = false;
  // Serializes writing QueueRequests to the interrupt endpoint channel against
  // Shutdown()'s CancelAll() so CancelAll() never overtakes an in-flight submit.
  fbl::Mutex interrupt_queue_lock_;
  bool interrupt_endpoint_initialized_ __TA_GUARDED(interrupt_queue_lock_) = false;
  size_t interrupt_max_packet_ = 0;
  std::optional<uint64_t> interrupt_vmo_id_;
  bool interrupt_in_flight_ __TA_GUARDED(async_execution_context_) = false;
  bool interrupt_stopped_ __TA_GUARDED(async_execution_context_) = false;
  fbl::Array<PortStatus> port_status_ __TA_GUARDED(async_execution_context_);
  fbl::DoublyLinkedList<PortStatus*> pending_enumeration_list_
      __TA_GUARDED(async_execution_context_);
  usb_hub_descriptor_t hub_descriptor_{};
  usb_speed_t speed_ = 0;
  fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_;
  ddk::UsbBusProtocolClient bus_;

  fbl::NullLock async_execution_context_;

  // Declared last so callbacks are stopped before any member they access is destroyed.
  usb::EndpointClient<UsbHubDevice> interrupt_ep_{usb::EndpointType::INTERRUPT, this,
                                                  std::mem_fn(&UsbHubDevice::InterruptComplete)};
};

}  // namespace usb_hub

#endif  // SRC_DEVICES_USB_DRIVERS_USB_HUB_USB_HUB_H_
