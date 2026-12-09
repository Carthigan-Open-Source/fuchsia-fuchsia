// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-hub/usb-hub.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <lib/ddk/binding_driver.h>
#include <lib/zx/time.h>
#include <stdlib.h>
#include <threads.h>
#include <unistd.h>
#include <zircon/assert.h>
#include <zircon/listnode.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <algorithm>
#include <atomic>
#include <optional>
#include <utility>

#include "lib/sync/completion.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_hub {

// A timeout guarding DDK routines from blocking their thread indefinitely.
static constexpr auto kSafetyTimeout = ZX_TIME_INFINITE;

usb_speed_t PortStatus::GetSpeed(usb_speed_t hub_speed) const {
  usb_speed_t speed;
  if (hub_speed == fidl::ToUnderlying(fdescriptor::UsbSpeed::kSuper)) {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kSuper);
  } else if (status.w_port_status & USB_PORT_LOW_SPEED) {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kLow);
  } else if (status.w_port_status & USB_PORT_HIGH_SPEED) {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kHigh);
  } else {
    speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kFull);
  }
  return speed;
}

void PortStatus::Reset() {
  connected = false;
  reset_pending = false;
  link_active = false;
}

zx_status_t UsbHubDevice::Init() {
  usb_ = ddk::UsbProtocolClient(parent());
  bus_ = ddk::UsbBusProtocolClient(parent());
  zx_status_t status =
      DdkAdd(ddk::DeviceAddArgs("usb-hub").set_inspect_vmo(inspector_.DuplicateVmo()));
  return status;
}

zx_status_t UsbHubDevice::UsbHubInterfaceResetPort(uint32_t port) {
  return SetFeature(kClassPortOut, USB_FEATURE_PORT_RESET, static_cast<uint8_t>(port));
}

zx_status_t UsbHubDevice::GetPortStatus() {
  std::vector<zx::result<usb_port_status_t>> pending_actions;
  pending_actions.reserve(hub_descriptor_.b_nbr_ports);
  for (uint8_t i = 1; i <= hub_descriptor_.b_nbr_ports; i++) {
    pending_actions.push_back(GetPortStatus(PortNumber(i)));
  }
  size_t index = 0;
  for (auto& result : pending_actions) {
    if (result.is_error()) {
      return result.error_value();
    }
    fbl::AutoLock l(&async_execution_context_);
    ZX_ASSERT(index < port_status_.size());
    port_status_[index].status = result.value();
    index++;
  }
  return ZX_OK;
}

void UsbHubDevice::DdkInit(ddk::InitTxn txn) {
  txn_ = std::move(txn);
  // First -- configure all endpoints and initialize the hub interface
  zx_status_t status = loop_.StartThread();
  if (status != ZX_OK) {
    txn_->Reply(status);
    return;
  }
  executor_ = std::make_unique<async::Executor>(loop_.dispatcher());

  std::optional<usb::InterfaceList> interfaces;
  status = usb::InterfaceList::Create(usb_, false, &interfaces);
  if (status != ZX_OK) {
    txn_->Reply(status);
    return;
  }
  bool found_ep = false;
  // According to USB 2.0 Specification section 11.12.1 a hub should have exactly one
  // interrupt endpoint and no other endpoints.
  for (auto& interface : *interfaces) {
    if (interface.descriptor()->b_num_endpoints == 1) {
      auto eplist = interface.GetEndpointList();
      auto ep = eplist.begin();
      if (ep == eplist.end() || !usb_ep_is_int(ep->descriptor()) ||
          !usb_ep_is_in(ep->descriptor())) {
        continue;
      }
      interrupt_endpoint_ = *ep->descriptor();
      status =
          usb_.EnableEndpoint(&interrupt_endpoint_, ep->ss_companion().value_or(nullptr), true);
      found_ep = true;
      break;
    }
  }
  if (!found_ep) {
    zxlogf(ERROR, "Initialization failed: no interrupt endpoint found");
    txn_->Reply(ZX_ERR_IO);
    return;
  }
  if (status != ZX_OK) {
    zxlogf(ERROR, "Initialization failed due to %s", zx_status_get_string(status));
    txn_->Reply(status);
    return;
  }
  interrupt_endpoint_enabled_ = true;
  speed_ = usb_.GetSpeed();
  uint16_t desc_type = (speed_ == fdescriptor::UsbSpeed::kSuper
                            ? fidl::ToUnderlying(fdescriptor::DescriptorType::kHubSuperSpeed)
                            : fidl::ToUnderlying(fdescriptor::DescriptorType::kHub));

  auto result = GetUsbHubDescriptor(desc_type);
  if (result.is_error()) {
    zxlogf(ERROR, "Could not create usb hub descriptor");
    txn_->Reply(result.error_value());
    return;
  }
  usb_hub_descriptor_t descriptor = result.value();
  fbl::AutoLock l(&async_execution_context_);
  hub_descriptor_ = descriptor;
  {
    port_status_ = fbl::Array<PortStatus>(new PortStatus[hub_descriptor_.b_nbr_ports],
                                          hub_descriptor_.b_nbr_ports);
  }
  auto raw_desc = descriptor;

  // Config bus
  status = bus_.SetHubInterface(this, &usb_hub_interface_protocol_ops_);
  if (status != ZX_OK) {
    zxlogf(ERROR, "Could not set hub interface");
    txn_->Reply(status);
    return;
  }
  // TODO(https://fxbug.dev/42133694): Support multi-TT hubs properly. Currently, we
  // operate in single-TT mode even if the hub supports multiple TTs.
  status = bus_.ConfigureHub(speed_, &raw_desc, false);
  if (status != ZX_OK) {
    zxlogf(ERROR, "Could not configure hub");
    txn_->Reply(status);
    return;
  }

  // Once the hub is initialized, power on the ports and wait as per spec

  status = PowerOnPorts();
  if (status != ZX_OK) {
    zxlogf(ERROR, "Could not power on all ports");
    txn_->Reply(status);
    return;
  }

  status = zx::nanosleep(zx::deadline_after(zx::msec(2 * hub_descriptor_.b_power_on2_pwr_good)));
  if (status != ZX_OK) {
    zxlogf(ERROR, "Failed to sleep");
    txn_->Reply(status);
    return;
  }

  // Next -- we retrieve the port status
  status = GetPortStatus();
  if (status != ZX_OK) {
    zxlogf(ERROR, "Could not get port status\n");
    txn_->Reply(status);
    return;
  }

  // Finally -- we can start the interrupt loop
  // and bringup our initial set of devices
  status = StartInterruptLoop();
  if (status != ZX_OK) {
    txn_->Reply(status);
    return;
  }
  status = sync_completion_wait(
      &thread_start_, kSafetyTimeout);  // Make sure thread is running before replying to txn_
  if (status != ZX_OK) {
    zxlogf(ERROR, "Thread start timed out!");
    txn_->Reply(status);
    return;
  }
  txn_->Reply(ZX_OK);
}

void UsbHubDevice::HandlePortStatusChanged(PortNumber port) {
  const auto& status = port_status_[PortNumberToIndex(port).value()];
  if (status.status.w_port_change & USB_C_PORT_CONNECTION) {
    if (status.status.w_port_status & USB_C_PORT_CONNECTION) {
      HandleDeviceConnected(port);
    }

    if (status.connected && !(status.status.w_port_status & USB_C_PORT_CONNECTION)) {
      HandleDeviceDisconnected(port);
    }
  }
  if (status.reset_pending && (status.status.w_port_status & USB_C_PORT_ENABLE) &&
      !(status.status.w_port_status & USB_C_PORT_RESET)) {
    HandleResetComplete(port);
  }
}

void UsbHubDevice::InterruptCallback() {
  sync_completion_signal(&thread_start_);  // Signal completion. Thread is running.
  {
    // Process any pre-attached ports
    fbl::AutoLock l(&async_execution_context_);
    for (size_t i = 0; i < port_status_.size(); i++) {
      HandlePortStatusChanged(IndexToPortNumber(PortArrayIndex(static_cast<uint8_t>(i))));
    }
  }

  // Data to be extracted from the request
  size_t hub_bit_count =
      hub_descriptor_.b_nbr_ports + 1;  // Number of ports including the hub itself
  size_t byte_padding =
      ((hub_bit_count - 1) / sizeof(uint8_t)) + 1;  // byte padding for handling response
  auto data = std::make_unique<uint8_t[]>(hub_bit_count + byte_padding);
  const size_t parent_req_size = usb_.GetRequestSize();
  std::optional<Request> request;
  zx_status_t alloc_status =
      Request::Alloc(&request, usb_ep_max_packet(&interrupt_endpoint_),
                     interrupt_endpoint_.b_endpoint_address, parent_req_size);
  ZX_ASSERT(alloc_status == ZX_OK && request.has_value());
  // Run until device unbinds. Each pass queues one request and waits for it
  // before handling ports, so no completion can overwrite data while read.
  while (true) {
    auto attempt = fbl::MakeRefCounted<InterruptAttempt>(parent_req_size);
    usb_request_complete_callback_t completion = {};
    completion.callback = [](void* ctx, usb_request_t* req) {
      fbl::RefPtr<InterruptAttempt> completed =
          fbl::ImportFromRawPtr(static_cast<InterruptAttempt*>(ctx));
      {
        fbl::AutoLock l(&completed->lock);
        completed->request.emplace(req, completed->parent_req_size);
      }
      sync_completion_signal(&completed->done);
    };
    {
      fbl::AutoLock l(&interrupt_queue_lock_);
      if (shutting_down_) {
        break;
      }
      interrupt_attempt_ = attempt;
      // Adopted by callback; leaked with the request if the parent drops
      // completions after a failed CancelAll().
      fbl::RefPtr<InterruptAttempt> callback_ref = attempt;
      completion.ctx = fbl::ExportToRawPtr(&callback_ref);
      // Hold interrupt_queue_lock_ across RequestQueue() to serialize against
      // Shutdown()'s CancelAll(); the completion callback never acquires it.
      usb_request_t* raw_req = request->take();
      request.reset();
      usb_.RequestQueue(raw_req, &completion);
    }
    sync_completion_wait(&attempt->done, ZX_TIME_INFINITE);
    {
      fbl::AutoLock l(&attempt->lock);
      request = std::exchange(attempt->request, std::nullopt);
    }
    // Shutdown() wakes this thread even if CancelAll() did not complete the
    // request.
    if (shutting_down_) {
      break;
    }
    ZX_ASSERT(request.has_value());
    if (request->request()->response.status != ZX_OK) {
      break;
    }
    size_t data_length = request->request()->response.actual;
    if (data_length > hub_bit_count) {
      zxlogf(ERROR, "Data received from request is more than number of ports");
      break;
    }
    std::fill_n(data.get(), hub_bit_count + byte_padding, 0);
    size_t val = request->CopyFrom(data.get(), data_length, 0);
    if (val != data_length) {
      zxlogf(ERROR, "Could not copy data correctly");
      break;
    }

    // bit zero is hub status
    if (data[0] & hubStatusBit) {
      // TODO(https://fxbug.dev/42136073) what to do here?
      zxlogf(ERROR, "usb_hub_interrupt_complete hub status changed");
    }
    // Iterate through the bitmap (bitmap length and port count is the same)
    bool port_status_error = false;
    for (uint8_t port = 1; port <= hub_descriptor_.b_nbr_ports; port++) {
      uint8_t bit = port % 8;
      uint8_t byte = port / 8;
      if (data[byte] & (1 << bit)) {
        auto port_result = GetPortStatus(PortNumber(static_cast<uint8_t>(port)));
        if (port_result.is_error()) {
          zxlogf(ERROR, "Could not get port status");
          port_status_error = true;
          break;
        }
        auto port_number = PortNumber(static_cast<uint8_t>(port));
        fbl::AutoLock l(&async_execution_context_);
        port_status_[PortNumberToIndex(port_number).value()].status = port_result.value();
        HandlePortStatusChanged(port_number);
      }
    }
    if (port_status_error) {
      break;
    }
  }

  // At this point, we are no longer handling interrupts (either because there was an error during a
  // transaction or because the device is being unbound).
  // Tell the rest of the system that any devices connected to this hub are no longer present.
  for (uint8_t port = 1; port <= hub_descriptor_.b_nbr_ports; port++) {
    auto index = PortNumberToIndex(PortNumber(port)).value();
    fbl::AutoLock l(&async_execution_context_);
    if (port_status_[index].connected) {
      port_status_[index].connected = false;
      port_status_[index].status.w_port_status &= ~USB_C_PORT_CONNECTION;
      HandleDeviceDisconnected(PortNumber(port));
    }
  }
}

zx_status_t UsbHubDevice::StartInterruptLoop() {
  auto callback_func = [](void* ctx) {
    static_cast<UsbHubDevice*>(ctx)->InterruptCallback();
    return 0;
  };
  thrd_t callback_thread;
  int thread_status =
      thrd_create_with_name(&callback_thread, callback_func, this, "usb-hub-interrupt");
  if (thread_status != thrd_success) {
    zxlogf(ERROR, "Could not create thread to handle port changes");
    return ZX_ERR_BAD_STATE;
  }
  callback_thread_ = callback_thread;
  return ZX_OK;
}

zx_status_t UsbHubDevice::ResetPort(PortNumber port) {
  zx_status_t status = SetFeature(kClassPortOut, USB_FEATURE_PORT_RESET, port.value());
  if (status != ZX_OK) {
    return status;
  }
  fbl::AutoLock l(&async_execution_context_);
  port_status_[PortNumberToIndex(port).value()].reset_pending = true;
  return ZX_OK;
}

PortNumber UsbHubDevice::GetPortNumber(const PortStatus& status) {
  // This is safe even from non-async context as we are not actually accessing
  // the data in port_status, just fetching the pointer.
  fbl::AutoLock l(&async_execution_context_);
  return PortNumber(static_cast<uint8_t>(&status - port_status_.data()) + 1);
}

void UsbHubDevice::EnumerateNext() {
  if (!pending_enumeration_list_.is_empty()) {
    BeginEnumeration(GetPortNumber(pending_enumeration_list_.front()));
  }
}

void UsbHubDevice::BeginEnumeration(PortNumber port) {
  zx_status_t status = ResetPort(port);
  if (status == ZX_OK) {
    return;
  }
  if (!shutting_down_) {
    if (status == ZX_ERR_IO_NOT_PRESENT) {
      zxlogf(DEBUG, "Hub disconnected while resetting port %u: %s", port.value(),
             zx_status_get_string(status));
    } else {
      zxlogf(ERROR, "Failed to reset port %u: %s", port.value(), zx_status_get_string(status));
    }
  }
  // Port reset failed -- remove the port and advance unless shutting down or
  // hub disconnected.
  fbl::AutoLock l(&async_execution_context_);
  pending_enumeration_list_.erase(port_status_[PortNumberToIndex(port).value()]);
  if (!shutting_down_ && status != ZX_ERR_IO_NOT_PRESENT) {
    EnumerateNext();
  }
}

void UsbHubDevice::HandleDeviceConnected(PortNumber port) {
  auto& status = port_status_[PortNumberToIndex(port).value()];
  if (status.connected) {
    // Disconnect existing device.
    HandleDeviceDisconnected(port);
  }

  // Connect new device.
  status.connected = true;
  bool was_empty = pending_enumeration_list_.is_empty();
  pending_enumeration_list_.push_back(&status);
  if (was_empty) {
    EnumerateNext();
  }
}

void UsbHubDevice::HandleDeviceDisconnected(PortNumber port) {
  auto& status = port_status_[PortNumberToIndex(port).value()];
  if (status.InContainer()) {
    pending_enumeration_list_.erase(status);
  }
  bool link_status = status.link_active;
  status.Reset();
  if (link_status) {
    bus_.DeviceRemoved(port.value());
  }
}

void UsbHubDevice::HandleResetComplete(PortNumber port) {
  port_status_[PortNumberToIndex(port).value()].reset_pending = false;
  auto speed = port_status_[PortNumberToIndex(port).value()].GetSpeed(speed_);
  zx_status_t status = bus_.DeviceAdded(port.value(), speed);
  if (status != ZX_OK && !shutting_down_) {
    zxlogf(ERROR, "Failed to add device on port %u: %s", port.value(),
           zx_status_get_string(status));
    // On USB 2.0 hubs, disable the downstream port so the unenumerated device does not remain
    // active at Default Address 0 (USB 2.0 section 11.24.2.2; per USB 3.2 section 10.16.2.4,
    // ClearPortFeature(PORT_ENABLE) is not supported on Enhanced SuperSpeed hubs), and clear the
    // hub's TT buffer for Low/Full-Speed devices behind a High-Speed hub (USB 2.0 section
    // 11.24.2.3).
    if (speed_ != fdescriptor::UsbSpeed::kSuper &&
        speed_ != fdescriptor::UsbSpeed::kEnhancedSuper) {
      zx_status_t disable_status =
          ClearFeature(kClassPortOut, USB_FEATURE_PORT_ENABLE, port.value());
      if (disable_status != ZX_OK && disable_status != ZX_ERR_IO_NOT_PRESENT) {
        zxlogf(ERROR, "Failed to disable port %u after DeviceAdded error: %s", port.value(),
               zx_status_get_string(disable_status));
      }
    }
    if (speed_ == fdescriptor::UsbSpeed::kHigh &&
        (speed == fdescriptor::UsbSpeed::kLow || speed == fdescriptor::UsbSpeed::kFull)) {
      constexpr uint8_t kClearTtBuffer = 8;
      // USB 2.0 section 11.24.2.3 Table 11-18: Clear TT Buffer for Control EP0 at Default
      // Address 0 in both OUT (bit 15 = 0) and IN (bit 15 = 1) directions on Single-TT
      // (wIndex = 1).
      constexpr uint16_t kClearTtEp0Addr0Out = 0x0000;
      constexpr uint16_t kClearTtEp0Addr0In = 0x8000;
      for (uint16_t tt_value : {kClearTtEp0Addr0Out, kClearTtEp0Addr0In}) {
        zx_status_t tt_status = ControlOut(kClassPortOut, kClearTtBuffer, tt_value, 1, nullptr, 0);
        if (tt_status != ZX_OK && tt_status != ZX_ERR_IO_NOT_PRESENT) {
          zxlogf(ERROR, "Failed to clear TT buffer (0x%04x) for port %u: %s", tt_value,
                 port.value(), zx_status_get_string(tt_status));
        }
      }
    }
  }

  port_status_[PortNumberToIndex(port).value()].link_active = (status == ZX_OK);
  pending_enumeration_list_.erase(port_status_[PortNumberToIndex(port).value()]);
  EnumerateNext();
}

zx_status_t UsbHubDevice::PowerOnPorts() {
  std::vector<zx_status_t> port_statuses;
  port_statuses.reserve(hub_descriptor_.b_nbr_ports);
  for (uint8_t i = 0; i < hub_descriptor_.b_nbr_ports; i++) {
    port_statuses.push_back(SetFeature(kClassPortOut, USB_FEATURE_PORT_POWER, i + 1));
  }

  for (auto& status : port_statuses) {
    if (status != ZX_OK) {
      return status;
    }
  }
  return ZX_OK;
}

zx::result<usb_port_status_t> UsbHubDevice::GetPortStatus(PortNumber port) {
  zx::result<std::vector<uint8_t>> result =
      ControlIn(kClassPortIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0,
                port.value(), sizeof(usb_port_status_t));
  if (result.is_error()) {
    return zx::error(result.error_value());
  }
  auto data = result.value();
  if (data.size() != sizeof(usb_port_status_t)) {
    zxlogf(ERROR, "ERROR: Request response size does not match port_status size");
    return zx::error(ZX_ERR_BAD_STATE);
  }
  usb_port_status_t status;
  memcpy(&status, data.data(), sizeof(status));
  uint16_t port_change = status.w_port_change;
  std::vector<zx_status_t> pending_operations;
  if (port_change & USB_C_PORT_CONNECTION) {
    zxlogf(DEBUG, "USB_C_PORT_CONNECTION ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_CONNECTION, port.value()));
  }
  if (port_change & USB_C_PORT_ENABLE) {
    zxlogf(DEBUG, "USB_C_PORT_ENABLE ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_ENABLE, port.value()));
  }
  if (port_change & USB_C_PORT_SUSPEND) {
    zxlogf(DEBUG, "USB_C_PORT_SUSPEND ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_SUSPEND, port.value()));
  }
  if (port_change & USB_C_PORT_OVER_CURRENT) {
    zxlogf(DEBUG, "USB_C_PORT_OVER_CURRENT ");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_OVER_CURRENT, port.value()));
  }
  if (port_change & USB_C_PORT_RESET) {
    zxlogf(DEBUG, "USB_C_PORT_RESET");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_RESET, port.value()));
  }
  if (port_change & USB_C_BH_PORT_RESET) {
    zxlogf(DEBUG, "USB_C_BH_PORT_RESET");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_BH_PORT_RESET, port.value()));
  }
  if (port_change & USB_C_PORT_LINK_STATE) {
    zxlogf(DEBUG, "USB_C_PORT_LINK_STATE");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_LINK_STATE, port.value()));
  }
  if (port_change & USB_C_PORT_CONFIG_ERROR) {
    zxlogf(DEBUG, "USB_C_PORT_CONFIG_ERROR");
    pending_operations.push_back(
        ClearFeature(kClassPortOut, USB_FEATURE_C_PORT_CONFIG_ERROR, port.value()));
  }
  for (auto& feature_status : pending_operations) {
    if (feature_status != ZX_OK) {
      return zx::error(ZX_ERR_BAD_STATE);
    }
  }
  return zx::ok(status);
}

void UsbHubDevice::DdkUnbind(ddk::UnbindTxn txn) {
  zx_status_t status = Shutdown();
  if (status != ZX_OK) {
    zxlogf(ERROR, "Shutdown() failed during unbind: %s", zx_status_get_string(status));
  }
  if (callback_thread_) {
    int thread_status = 0;
    if (thrd_join(*callback_thread_, &thread_status) != thrd_success || thread_status != ZX_OK) {
      zxlogf(ERROR, "Could not join interrupt thread");
    }
  }
  txn.Reply();
}

zx_status_t UsbHubDevice::Shutdown() {
  if (shutting_down_.exchange(true)) {
    return ZX_OK;
  }
  fbl::RefPtr<InterruptAttempt> attempt;
  {
    // shutting_down_ is set, so no request is queued once this lock releases.
    fbl::AutoLock l(&interrupt_queue_lock_);
    attempt = std::move(interrupt_attempt_);
  }
  zx_status_t cancel_status = ZX_OK;
  if (interrupt_endpoint_enabled_) {
    zx_status_t status = usb_.CancelAll(interrupt_endpoint_.b_endpoint_address);
    if (status == ZX_ERR_IO_NOT_PRESENT) {
      zxlogf(DEBUG, "CancelAll() for endpoint of disconnected device");
    } else if (status != ZX_OK) {
      zxlogf(ERROR, "CancelAll() error: %s", zx_status_get_string(status));
      cancel_status = status;
    }
  }
  // TODO(https://fxbug.dev/42163107): Cancel Control endpoint when supported
  if (attempt) {
    // Wake InterruptCallback() even if CancelAll() left the request pending.
    sync_completion_signal(&attempt->done);
  }
  return cancel_status;
}

zx_status_t UsbHubDevice::Bind(std::unique_ptr<fpromise::executor> executor, zx_device_t* parent) {
  auto dev = std::make_unique<UsbHubDevice>(parent, std::move(executor));
  zx_status_t status = dev->Init();
  if (status == ZX_OK) {
    // DDK now owns this pointer.
    [[maybe_unused]] auto ref = dev.release();
  }
  return status;
}

zx_status_t UsbHubDevice::SetFeature(uint8_t request_type, uint16_t feature, uint16_t index) {
  return ControlOut(request_type, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
                    feature, index, nullptr, 0);
}

zx_status_t UsbHubDevice::ClearFeature(uint8_t request_type, uint16_t feature, uint16_t index) {
  return ControlOut(request_type, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                    feature, index, nullptr, 0);
}

zx::result<std::vector<uint8_t>> UsbHubDevice::ControlIn(uint8_t request_type, uint8_t request,
                                                         uint16_t value, uint16_t index,
                                                         size_t read_size) {
  if (!usb_request_is_in(request_type)) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  ZX_ASSERT(read_size <= kMaxRequestLength);
  std::optional<Request> usb_request = AllocRequest();
  usb_request->request()->header.length = read_size;
  usb_request->request()->setup.bm_request_type = request_type;
  usb_request->request()->setup.b_request = request;
  usb_request->request()->setup.w_index = index;
  usb_request->request()->setup.w_value = value;
  usb_request->request()->setup.w_length = static_cast<uint16_t>(read_size);

  std::vector<uint8_t> data;
  std::atomic<zx_status_t> status = ZX_OK;
  sync_completion_t completion;
  executor_->schedule_task(
      RequestQueue(*std::move(usb_request)).then([&](fpromise::result<Request, void>& value) {
        auto request = std::move(value.take_ok_result().value);
        auto request_status = request.request()->response.status;
        if (request_status != ZX_OK) {
          request_pool_.Add(std::move(request));
          status = request_status;
        } else {
          if (read_size != 0) {
            data.resize(request.request()->response.actual);
            size_t copied = request.CopyFrom(data.data(), data.size(), 0);
            ZX_ASSERT(copied == data.size());
          }
          request_pool_.Add(std::move(request));
        }
        sync_completion_signal(&completion);
      }));
  sync_completion_wait(&completion, ZX_TIME_INFINITE);
  if (status != ZX_OK) {
    return zx::error(status.load());
  }
  return zx::ok(data);
}

zx_status_t UsbHubDevice::ControlOut(uint8_t request_type, uint8_t request, uint16_t value,
                                     uint16_t index, const void* write_buffer, size_t write_size) {
  if (!usb_request_is_out(request_type)) {
    return ZX_ERR_INVALID_ARGS;
  }
  ZX_ASSERT(write_size <= kMaxRequestLength);
  std::optional<Request> usb_request = AllocRequest();
  usb_request->request()->header.length = write_size;
  usb_request->request()->setup.bm_request_type = request_type;
  usb_request->request()->setup.b_request = request;
  usb_request->request()->setup.w_index = index;
  usb_request->request()->setup.w_value = value;
  usb_request->request()->setup.w_length = static_cast<uint16_t>(write_size);
  size_t result = usb_request->CopyTo(write_buffer, write_size, 0);
  ZX_ASSERT(result == write_size);
  std::atomic<zx_status_t> status = ZX_OK;
  sync_completion_t completion;
  executor_->schedule_task(
      RequestQueue(*std::move(usb_request)).then([&](fpromise::result<Request, void>& value) {
        auto request = std::move(value.take_ok_result().value);
        auto request_status = request.request()->response.status;
        if (request_status != ZX_OK) {
          request_pool_.Add(std::move(request));
          status = request_status;
          sync_completion_signal(&completion);
          return;
        }
        request_pool_.Add(std::move(request));
        sync_completion_signal(&completion);
      }));
  sync_completion_wait(&completion, ZX_TIME_INFINITE);
  return status;
}

std::optional<Request> UsbHubDevice::AllocRequest() {
  std::optional<Request> request;
  if ((request = request_pool_.Get(kMaxRequestLength))) {
    return request;
  }
  Request::Alloc(&request, kMaxRequestLength, 0, usb_.GetRequestSize());
  ZX_ASSERT(request.has_value());
  return request;
}

fpromise::promise<Request, void> UsbHubDevice::RequestQueue(Request request) {
  fpromise::bridge<Request, void> bridge;
  usb_request_complete_callback_t completion;
  completion.callback = [](void* ctx, usb_request_t* req) {
    std::unique_ptr<fpromise::completer<Request, void>> completer(
        static_cast<fpromise::completer<Request, void>*>(ctx));
    if (req->response.status != ZX_ERR_CANCELED) {
      completer->complete_ok(Request(req, sizeof(usb_request_t)));
    }
  };
  completion.ctx = new fpromise::completer<Request, void>(std::move(bridge.completer));
  usb_.RequestQueue(request.take(), &completion);
  return bridge.consumer.promise().box();
}

zx_status_t UsbHubDevice::Bind(void* ctx, zx_device_t* parent) {
  auto dev = std::make_unique<UsbHubDevice>(parent);
  zx_status_t status = dev->Init();
  if (status == ZX_OK) {
    // DDK now owns this pointer.
    [[maybe_unused]] auto ref = dev.release();
  }
  return status;
}

}  // namespace usb_hub
static zx_driver_ops_t usb_hub_driver_ops = {
    .version = DRIVER_OPS_VERSION,
    .bind = usb_hub::UsbHubDevice::Bind,
};

ZIRCON_DRIVER(usb_hub, usb_hub_driver_ops, "fuchsia", "0.1");
