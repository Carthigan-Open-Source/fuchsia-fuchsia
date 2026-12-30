// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_BUS_TESTS_COMMON_H_
#define SRC_DEVICES_USB_DRIVERS_USB_BUS_TESTS_COMMON_H_

#include <fidl/fuchsia.hardware.usb.hci/cpp/wire.h>
#include <fuchsia/hardware/usb/hci/cpp/banjo.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/sync/completion.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/time.h>

#include <atomic>
#include <memory>
#include <optional>
#include <utility>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <fbl/ref_counted.h>
#include <usb/request-cpp.h>

#include "src/devices/usb/drivers/usb-bus/usb-device.h"

namespace usb_bus {

template <typename T, size_t N>
constexpr T MakeConstant(const char value[N]) {
  T retval = 0;
  for (T i = 0; i < N; i++) {
    retval = static_cast<T>(retval | (static_cast<T>(value[i]) << (i * 8)));
  }
  static_assert(N <= sizeof(T));
  return retval;
}

constexpr uint8_t kVendorId = 81;
constexpr uint8_t kProductId = 35;
constexpr uint8_t kDeviceClass = 2;
constexpr uint8_t kDeviceSubclass = 6;
constexpr uint8_t kDeviceProtocol = 250;
constexpr uint32_t kDeviceId = 42;
constexpr uint32_t kHubId = 32;
constexpr uint32_t kMaxTransferSize = 9001;
// The endpoint number for which UsbHciGetMaxTransferSize returns kMaxTransferSize.
// All other endpoints will return 0.
constexpr uint8_t kTransferSizeEndpoint = 5;
constexpr uint64_t kCurrentFrame = MakeConstant<uint64_t, 7>("fuchsia");
constexpr size_t kRequestSize = 272;
extern const char16_t* kStringDescriptors[][2];

constexpr usb_speed_t kDeviceSpeed = USB_SPEED_FULL;

// A replaceable `fit::function` hook that tests may set while other threads invoke it.
//
// `Load()` returns a snapshot that keeps the loaded function alive while the caller invokes it,
// even if another thread concurrently replaces the hook. `Set()` does not wait for invocations of
// the previous hook to finish, so clearing a hook is not a quiescence point: tests must join or
// otherwise quiesce threads that may still be running a hook before destroying state that it
// captures by reference.
template <typename Signature>
class ThreadSafeHook {
 public:
  using Fn = fit::function<Signature>;

  void Set(Fn hook) {
    std::shared_ptr<const Fn> next = hook ? std::make_shared<const Fn>(std::move(hook)) : nullptr;
    {
      fbl::AutoLock lock(&lock_);
      hook_.swap(next);
    }
    // `next` now holds the previous hook, which is released outside `lock_`.
  }

  std::shared_ptr<const Fn> Load() const {
    fbl::AutoLock lock(&lock_);
    return hook_;
  }

 private:
  mutable fbl::Mutex lock_;
  std::shared_ptr<const Fn> hook_ __TA_GUARDED(lock_);
};

class FakeHci : public ddk::UsbHciProtocol<FakeHci>,
                public fidl::Server<fuchsia_hardware_usb_hci::UsbHci> {
 public:
  FakeHci(async_dispatcher_t* dispatcher);
  virtual ~FakeHci();

  virtual uint64_t UsbHciGetCurrentFrame() { return kCurrentFrame; }

  virtual zx_status_t UsbHciConfigureHub(uint32_t device_id, usb_speed_t speed,
                                         const usb_hub_descriptor_t* desc, bool multi_tt) {
    configured_hub_id_ = device_id;
    return ZX_OK;
  }

  virtual zx_status_t UsbHciHubDeviceAdded(uint32_t device_id, uint32_t port, usb_speed_t speed) {
    hub_device_added_ = {device_id, port};
    return ZX_OK;
  }

  virtual zx_status_t UsbHciHubDeviceRemoved(uint32_t device_id, uint32_t port) {
    hub_device_removed_ = {device_id, port};
    return ZX_OK;
  }

  virtual zx_status_t UsbHciHubDeviceReset(uint32_t device_id, uint32_t port) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  virtual zx_status_t UsbHciResetEndpoint(uint32_t device_id, uint8_t ep_address);
  virtual zx_status_t UsbHciResetDevice(uint32_t hub_address, uint32_t device_id);

  virtual size_t UsbHciGetMaxTransferSize(uint32_t device_id, uint8_t ep_address) {
    return ((device_id == kDeviceId) && (ep_address == kTransferSizeEndpoint)) ? kMaxTransferSize
                                                                               : 0;
  }

  virtual zx_status_t UsbHciCancelAll(uint32_t device_id, uint8_t ep_address);

  virtual void UsbHciSetBusInterface(const usb_bus_interface_protocol_t* bus_intf) {}

  virtual size_t UsbHciGetMaxDeviceCount() { return 10; }

  virtual size_t UsbHciGetRequestSize() {
    return usb::BorrowedRequest<void>::RequestSize(sizeof(usb_request_t));
  }

  virtual void UsbHciRequestQueue(usb_request_t* usb_request_,
                                  const usb_request_complete_callback_t* complete_cb_);

  virtual zx_status_t UsbHciEnableEndpoint(uint32_t device_id,
                                           const usb_endpoint_descriptor_t* ep_desc,
                                           const usb_ss_ep_comp_descriptor_t* ss_com_desc,
                                           bool enable);

  // FIDL UsbHci methods
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override;
  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override;
  void GetMaxDeviceCount(GetMaxDeviceCountCompleter::Sync& completer) override;
  void EnableEndpoint(EnableEndpointRequest& request,
                      EnableEndpointCompleter::Sync& completer) override;
  void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override;
  void ConfigureHub(ConfigureHubRequest& request, ConfigureHubCompleter::Sync& completer) override;
  void HubDeviceAdded(HubDeviceAddedRequest& request,
                      HubDeviceAddedCompleter::Sync& completer) override;
  void HubDeviceRemoved(HubDeviceRemovedRequest& request,
                        HubDeviceRemovedCompleter::Sync& completer) override;
  void HubDeviceReset(HubDeviceResetRequest& request,
                      HubDeviceResetCompleter::Sync& completer) override;
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override;
  void ResetDevice(ResetDeviceRequest& request, ResetDeviceCompleter::Sync& completer) override;
  void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                          GetMaxTransferSizeCompleter::Sync& completer) override;
  void Control(ControlRequest& request, ControlCompleter::Sync& completer) override;
  void CancelControl(CancelControlRequest& request,
                     CancelControlCompleter::Sync& completer) override;
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb_hci::UsbHci> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override;

  void SetEmptyState(bool should_return_empty) { should_return_empty_.store(should_return_empty); }
  void SetErrorState(zx_status_t error) { error_state_.store(error); }
  void set_cancel_all_status(zx_status_t status) { cancel_all_status_.store(status); }
  void set_set_interface_status(zx_status_t status) { set_interface_status_.store(status); }

  const usb_hci_protocol_t* proto() { return &proto_; }
  uint8_t configuration() const { return selected_configuration_.load(); }
  usb::BorrowedRequestQueue<void> pending_requests() { return std::move(pending_requests_); }
  std::optional<usb::BorrowedRequest<void>> pop_pending_request() {
    return pending_requests_.pop();
  }
  // Waits for a pending request from a single concurrent waiter (multi-waiter
  // calls may race on `sync_completion_reset`).
  std::optional<usb::BorrowedRequest<void>> WaitForPendingRequest(
      zx::duration timeout = zx::duration::infinite()) {
    const zx::time deadline = zx::deadline_after(timeout);
    while (true) {
      sync_completion_reset(&request_queued_completion_);
      if (std::optional<usb::BorrowedRequest<void>> req = pending_requests_.pop()) {
        return req;
      }
      if (sync_completion_wait_deadline(&request_queued_completion_, deadline.get()) ==
          ZX_ERR_TIMED_OUT) {
        return std::nullopt;
      }
    }
  }
  bool WaitUntilPendingRequestQueued(zx::duration timeout = zx::duration::infinite()) {
    const zx::time deadline = zx::deadline_after(timeout);
    while (true) {
      sync_completion_reset(&request_queued_completion_);
      if (!pending_requests_.is_empty()) {
        return true;
      }
      if (sync_completion_wait_deadline(&request_queued_completion_, deadline.get()) ==
          ZX_ERR_TIMED_OUT) {
        return false;
      }
    }
  }
  bool WaitUntilPendingEnqueuedCount(size_t target_count,
                                     zx::duration timeout = zx::duration::infinite()) {
    const zx::time deadline = zx::deadline_after(timeout);
    while (true) {
      sync_completion_reset(&request_queued_completion_);
      if (pending_enqueued_count_.load(std::memory_order_acquire) >= target_count) {
        return true;
      }
      if (sync_completion_wait_deadline(&request_queued_completion_, deadline.get()) ==
          ZX_ERR_TIMED_OUT) {
        return false;
      }
    }
  }
  size_t pending_enqueued_count() const {
    return pending_enqueued_count_.load(std::memory_order_acquire);
  }
  void set_custom_control_handling(bool enabled) { custom_control_.store(enabled); }
  void set_include_endpoints_in_config(bool enabled) {
    include_endpoints_in_config_.store(enabled);
  }

  void set_enable_endpoint_hook(
      fit::function<zx_status_t(uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable)>
          hook) {
    enable_endpoint_hook_.Set(std::move(hook));
  }

  void set_reset_endpoint_hook(
      fit::function<zx_status_t(uint32_t device_id, uint8_t ep_address)> hook) {
    reset_endpoint_hook_.Set(std::move(hook));
  }

  // Overrides default per-(device_id, ep_address) cancellation with `ZX_ERR_CANCELED`; an
  // observer hook returning `ZX_OK` must complete matching pending requests itself.
  void set_cancel_all_hook(
      fit::function<zx_status_t(uint32_t device_id, uint8_t ep_address)> hook) {
    cancel_all_hook_.Set(std::move(hook));
  }

  void set_connect_to_endpoint_hook(
      fit::function<zx_status_t(uint32_t device_id, uint8_t ep_address)> hook) {
    connect_to_endpoint_hook_.Set(std::move(hook));
  }

  void ClearHooks() {
    enable_endpoint_hook_.Set(nullptr);
    reset_endpoint_hook_.Set(nullptr);
    cancel_all_hook_.Set(nullptr);
    connect_to_endpoint_hook_.Set(nullptr);
  }

  // Last banjo `ResetEndpoint` ep address for `kDeviceId` (count covers all).
  uint8_t reset_endpoint() const { return reset_endpoint_.load(); }
  size_t reset_endpoint_count() const { return reset_endpoint_count_.load(); }
  bool device_reset() const { return device_reset_.load(); }
  size_t cancel_all_count() const { return cancel_all_count_.load(); }
  std::optional<std::pair<uint32_t, uint8_t>> last_cancel_all() const {
    fbl::AutoLock lock(&cancel_all_lock_);
    return last_cancel_all_;
  }
  // Counts all `UsbHciRequestQueue` calls (including errors and control).
  size_t request_queue_count() const { return request_queue_count_.load(); }
  size_t connect_to_endpoint_count() const { return connect_to_endpoint_count_.load(); }
  fidl::WireSharedClient<fuchsia_hardware_usb_hci::UsbHciInterface>& hci_interface_client() {
    return hci_interface_client_;
  }
  std::shared_ptr<libsync::Completion> hci_interface_closed() const {
    return hci_interface_closed_;
  }
  std::shared_ptr<std::atomic<zx_status_t>> hci_interface_close_status() const {
    return hci_interface_close_status_;
  }

  // Arguments of the most recent banjo hub calls, as (device_id, port).
  std::optional<uint32_t> configured_hub_id() const { return configured_hub_id_; }
  std::optional<std::pair<uint32_t, uint32_t>> hub_device_added() const {
    return hub_device_added_;
  }
  std::optional<std::pair<uint32_t, uint32_t>> hub_device_removed() const {
    return hub_device_removed_;
  }

 private:
  async_dispatcher_t* dispatcher_;
  std::atomic<bool> should_return_empty_ = false;
  std::atomic<zx_status_t> error_state_ = ZX_OK;
  std::atomic<zx_status_t> cancel_all_status_ = ZX_OK;
  std::atomic<zx_status_t> set_interface_status_ = ZX_OK;
  std::atomic<bool> device_reset_ = false;
  std::atomic<bool> custom_control_ = false;
  std::atomic<bool> include_endpoints_in_config_ = false;
  std::atomic<uint8_t> selected_configuration_ = 0;
  usb_hci_protocol_t proto_;
  std::atomic<uint8_t> reset_endpoint_ = 0;
  std::atomic<size_t> reset_endpoint_count_ = 0;
  std::atomic<size_t> cancel_all_count_ = 0;
  mutable fbl::Mutex cancel_all_lock_;
  std::optional<std::pair<uint32_t, uint8_t>> last_cancel_all_ __TA_GUARDED(cancel_all_lock_);
  std::atomic<size_t> request_queue_count_ = 0;
  std::atomic<size_t> pending_enqueued_count_ = 0;
  std::atomic<size_t> connect_to_endpoint_count_ = 0;
  ThreadSafeHook<zx_status_t(uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
                             const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable)>
      enable_endpoint_hook_;
  ThreadSafeHook<zx_status_t(uint32_t device_id, uint8_t ep_address)> reset_endpoint_hook_;
  ThreadSafeHook<zx_status_t(uint32_t device_id, uint8_t ep_address)> cancel_all_hook_;
  ThreadSafeHook<zx_status_t(uint32_t device_id, uint8_t ep_address)> connect_to_endpoint_hook_;
  // Internally synchronized.
  usb::BorrowedRequestQueue<void> pending_requests_;
  sync_completion_t request_queued_completion_;
  // Not synchronized: tests read these only after the synchronous calls that write them return.
  std::optional<uint32_t> configured_hub_id_;
  std::optional<std::pair<uint32_t, uint32_t>> hub_device_added_;
  std::optional<std::pair<uint32_t, uint32_t>> hub_device_removed_;
  std::shared_ptr<libsync::Completion> hci_interface_closed_;
  std::shared_ptr<std::atomic<zx_status_t>> hci_interface_close_status_;
  fidl::WireSharedClient<fuchsia_hardware_usb_hci::UsbHciInterface> hci_interface_client_;
};

class FakeTimer : public UsbWaiterInterface {
 public:
  // When non-null, `*destroyed` is set to true in `~FakeTimer()` after clearing
  // `timeout_handler_`.
  explicit FakeTimer(std::shared_ptr<std::atomic<bool>> destroyed = nullptr)
      : destroyed_(std::move(destroyed)) {}
  ~FakeTimer() override {
    timeout_handler_.Set(nullptr);
    if (destroyed_ != nullptr) {
      destroyed_->store(true);
    }
  }

  zx_status_t Wait(sync_completion_t* completion, zx_duration_t duration) override {
    auto handler = timeout_handler_.Load();
    if (!handler) {
      // Without a handler, behave like the production waiter.
      return sync_completion_wait(completion, duration);
    }
    return (*handler)(completion, duration);
  }

  // Passing `nullptr` restores the default, real wait on the completion.
  void set_timeout_handler(fit::function<zx_status_t(sync_completion_t*, zx_duration_t)> handler) {
    timeout_handler_.Set(std::move(handler));
  }

 private:
  const std::shared_ptr<std::atomic<bool>> destroyed_;
  ThreadSafeHook<zx_status_t(sync_completion_t*, zx_duration_t)> timeout_handler_;
};

}  // namespace usb_bus

#endif  // SRC_DEVICES_USB_DRIVERS_USB_BUS_TESTS_COMMON_H_
