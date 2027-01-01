// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_XHCI_USB_XHCI_H_
#define SRC_DEVICES_USB_DRIVERS_XHCI_USB_XHCI_H_

#include <fidl/fuchsia.hardware.usb.hci/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.phy/cpp/fidl.h>
#include <fidl/fuchsia.power.system/cpp/fidl.h>
#include <fuchsia/hardware/usb/hci/cpp/banjo.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/dma-buffer/buffer.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/mmio/cpp/mmio.h>
#include <lib/driver/pci/cpp/pci.h>
#include <lib/driver/platform-device/cpp/pdev.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fpromise/promise.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/profile.h>
#include <lib/zx/result.h>
#include <unistd.h>
#include <zircon/assert.h>
#include <zircon/types.h>

#include <atomic>
#include <limits>
#include <memory>
#include <optional>
#include <string_view>
#include <utility>
#include <variant>
#include <vector>

#include <fbl/array.h>
#include <fbl/auto_lock.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/mutex.h>
#include <fbl/ref_ptr.h>

#include "src/devices/usb/drivers/xhci/xhci-context.h"
#include "src/devices/usb/drivers/xhci/xhci-device-state.h"
#include "src/devices/usb/drivers/xhci/xhci-event-ring.h"
#include "src/devices/usb/drivers/xhci/xhci-hub.h"
#include "src/devices/usb/drivers/xhci/xhci-interrupter.h"
#include "src/devices/usb/drivers/xhci/xhci-port-state.h"
#include "src/devices/usb/drivers/xhci/xhci-transfer-ring.h"
#include "src/devices/usb/drivers/xhci/xhci_config.h"
#include "src/devices/usb/lib/usb-endpoint/include/usb-endpoint/usb-endpoint-server.h"

namespace usb_xhci {

inline void InvalidatePageCache(void* addr, uint32_t options) {
  uintptr_t page = reinterpret_cast<uintptr_t>(addr);
  page = fbl::round_down(page, static_cast<uintptr_t>(zx_system_get_page_size()));
  zx_cache_flush(reinterpret_cast<void*>(page), zx_system_get_page_size(), options);
}

// Inspect values for the xHCI driver.
struct Inspect {
  inspect::Node root;
  inspect::UintProperty hci_version;
  inspect::UintProperty max_device_slots;
  inspect::UintProperty max_interrupters;
  inspect::UintProperty max_ports;
  inspect::BoolProperty has_64_bit_addressing;
  inspect::UintProperty context_size_bytes;

  void Init(inspect::Node& parent, uint16_t hci_version, HCSPARAMS1& hcs1, HCCPARAMS1& hcc1);
};

// This is the main class for the USB XHCI host controller driver.
// Refer to 3.1 for general architectural information on xHCI.
class UsbXhci : public fdf::DriverBase2,
                public ddk::UsbHciProtocol<UsbXhci>,
                public fidl::Server<fuchsia_hardware_usb_hci::UsbHci> {
 private:
  static constexpr char kDeviceName[] = "xhci";

 public:
  UsbXhci() : fdf::DriverBase2(kDeviceName) {}

  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;
  ~UsbXhci() override;

  // Forces an immediate shutdown of the HCI for unrecoverable errors.
  // Blocking callers wait up to kHaltTimeout for USBSTS.HCHalted, drain pending rings if halted,
  // and schedule controller node removal on dispatcher(). Non-blocking dispatchers (e.g.
  // interrupters) initiate the halt without sleeping and, if HCHalted is still 0, return
  // immediately while offloading polling, draining, and node removal onto dispatcher(). Both
  // blocking and deferred Shutdown() self-terminate to quarantine pinned DMA pages if HCHalted
  // times out with active hardware state.
  void Shutdown(zx_status_t status);

  // fuchsia_hardware_usb_hci.UsbHci protocol implementation.
  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override;
  void Control(ControlRequest& request, ControlCompleter::Sync& completer) override;
  void CancelControl(CancelControlRequest& request,
                     CancelControlCompleter::Sync& completer) override;
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override;
  // Stubs for FIDL HCI
  void GetMaxDeviceCount(GetMaxDeviceCountCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(0);
  }
  void EnableEndpoint(EnableEndpointRequest& request,
                      EnableEndpointCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(0);
  }
  void ConfigureHub(ConfigureHubRequest& request, ConfigureHubCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void HubDeviceAdded(HubDeviceAddedRequest& request,
                      HubDeviceAddedCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void HubDeviceRemoved(HubDeviceRemovedRequest& request,
                        HubDeviceRemovedCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void HubDeviceReset(HubDeviceResetRequest& request,
                      HubDeviceResetCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void ResetDevice(ResetDeviceRequest& request, ResetDeviceCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                          GetMaxTransferSizeCompleter::Sync& completer) override {
    ZX_DEBUG_ASSERT_MSG(false, "%s unexpected call", __func__);
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb_hci::UsbHci> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    fdf::warn("Unknown UsbHci method ordinal: {}", metadata.method_ordinal);
  }

  // USB HCI protocol implementation.
  // Control TRBs must be run on the primary interrupter. Section 4.9.4.3: secondary interrupters
  // cannot handle them..
  void UsbHciRequestQueue(usb_request_t* usb_request,
                          const usb_request_complete_callback_t* complete_cb);
  void UsbHciSetBusInterface(const usb_bus_interface_protocol_t* bus_intf);
  // Retrieves the max number of device slots supported by this host controller
  size_t UsbHciGetMaxDeviceCount();
  // Enables or disables a non-EP0 endpoint; delegates to the 3-argument
  // UsbHciEnableEndpoint() overload or UsbHciDisableEndpoint(), except
  // !running_ returns ZX_ERR_IO_NOT_PRESENT before device_id validation and
  // invalid device_id returns ZX_ERR_OUT_OF_RANGE.
  zx_status_t UsbHciEnableEndpoint(uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
                                   const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable);
  uint64_t UsbHciGetCurrentFrame();
  zx_status_t UsbHciConfigureHub(uint32_t device_id, usb_speed_t speed,
                                 const usb_hub_descriptor_t* desc, bool multi_tt);
  zx_status_t UsbHciHubDeviceAdded(uint32_t device_id, uint32_t port, usb_speed_t speed);
  zx_status_t UsbHciHubDeviceRemoved(uint32_t device_id, uint32_t port);
  zx_status_t UsbHciHubDeviceReset(uint32_t device_id, uint32_t port);
  zx_status_t UsbHciResetEndpoint(uint32_t device_id, uint8_t ep_address);
  zx_status_t UsbHciResetDevice(uint32_t hub_address, uint32_t device_id);
  size_t UsbHciGetMaxTransferSize(uint32_t device_id, uint8_t ep_address);
  zx_status_t UsbHciCancelAll(uint32_t device_id, uint8_t ep_address);
  size_t UsbHciGetRequestSize();

  // Queues a USB request (compatibility shim for usb::CallbackRequest in unit test)
  void RequestQueue(usb_request_t* usb_request,
                    const usb_request_complete_callback_t* complete_cb) {
    UsbHciRequestQueue(usb_request, complete_cb);
  }

  // Queues a request and returns a promise
  fpromise::promise<OwnedRequest, void> UsbHciRequestQueue(OwnedRequest usb_request);

  // Enables a non-EP0 endpoint. Returns ZX_ERR_IO_NOT_PRESENT if
  // disconnecting, halted, or stopping; otherwise returns ZX_ERR_ALREADY_BOUND
  // without modifying InputContext if the endpoint is already active (including
  // while an earlier enable or disable is in flight).
  fpromise::promise<void, zx_status_t> UsbHciEnableEndpoint(
      uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
      const usb_ss_ep_comp_descriptor_t* ss_com_desc);
  fpromise::promise<void, zx_status_t> UsbHciDisableEndpoint(uint32_t device_id, uint8_t ep_addr);
  fpromise::promise<void, zx_status_t> UsbHciDisableEndpoint(
      uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
      const usb_ss_ep_comp_descriptor_t* ss_com_desc);
  fpromise::promise<void, zx_status_t> UsbHciResetEndpointAsync(
      uint32_t device_id, uint8_t ep_address,
      const fbl::RefPtr<DeviceState>& expected_state = nullptr);
  fpromise::promise<void, zx_status_t> UsbHciCancelAllAsync(uint32_t device_id, uint8_t ep_address);
  // Enumerates a device attached to |port| of hub |device_id|. Evaluates
  // lazily; callers must call it only while UsbXhci is initialized, schedule
  // it on kPrimaryInterrupter, and complete or destroy the returned promise
  // before Stop() begins (or before UsbXhci is destroyed if Stop() is not
  // called). Returns ZX_ERR_IO_NOT_PRESENT if the controller is halted or
  // stopping or the hub slot is absent, uninstalled, disconnecting, or
  // unconfigured; ZX_ERR_INVALID_ARGS on invalid device_id, port outside
  // [1, 255], speed outside UsbSpeed [kFull..kEnhancedSuper], or
  // hub_depth >= 5; or any error from EnumerateDevice().
  fpromise::promise<void, zx_status_t> UsbHciHubDeviceAddedAsync(uint32_t device_id, uint32_t port,
                                                                 usb_speed_t speed);

  bool Running() const;

  // Offlines a device slot, removing its device node from the topology. Callers
  // should schedule this promise on kPrimaryInterrupter; when the removal
  // closure runs on ddk_interaction_dispatcher_, it posts a wake to
  // kPrimaryInterrupter so continuations run without waiting for another IRQ
  // (if the closure is canceled during teardown, teardown drains executors
  // afterward).
  fpromise::promise<void, zx_status_t> DeviceOffline(uint32_t slot);

  // Onlines a device, publishing a device node in the DDK.
  zx_status_t DeviceOnline(uint32_t slot, uint16_t port, usb_speed_t speed);

  void CreateDeviceInspectNode(uint32_t slot, uint16_t vendor_id, uint16_t product_id);

  // Disables a slot. Pass an owning |keep_alive| when available (a non-null
  // |keep_alive| must point to |state|, enforced by ZX_ASSERT) so this call
  // uses kContextPinned (both on the synchronous IsHaltedOrStopping() early
  // exit and in async continuations) and keeps |state|'s Device Context pinned
  // while clearing dcbaa_[slot] and signaling waiters. Passing nullptr is
  // reserved for ~DeviceState() (refcount 0): it selects kRequireEmptySlot,
  // skips CompleteSlotDisable() on async completion or drop (leaving
  // slot_disabled_ and queued waiters unsignaled), and leaves the caller
  // responsible for pinning and clearing the entry before releasing the
  // context.
  //
  // Treats Success and SlotNotEnabledError completion codes as success. Fails
  // with ZX_ERR_IO_NOT_PRESENT if the controller is halted or stopping, the
  // command is aborted, or (with a null |keep_alive|) a Disable Slot is
  // already in flight; ZX_ERR_BAD_STATE if no command context is available;
  // the command ring's status if the TRB cannot be queued; ZX_ERR_IO if
  // Disable Slot completes with any other completion code; and ZX_OK as the
  // error value if the DeviceState is missing or invalid
  // (https://fxbug.dev/42067447). Callers that join an earlier Disable Slot
  // receive its result.
  fpromise::promise<void, zx_status_t> DisableSlotCommand(uint32_t slot_id);
  fpromise::promise<void, zx_status_t> DisableSlotCommand(
      DeviceState& state, fbl::RefPtr<DeviceState> keep_alive = nullptr);

  TRBPromise EnableSlotCommand();

  // Issues Address Device (BSR=0 or BSR=1). Keeps any pre-populated tt_info;
  // returns ZX_ERR_INVALID_ARGS on invalid slot_id or if a Low-/Full-Speed
  // device behind a High-Speed hub lacks both hub_state and tt_info,
  // ZX_ERR_IO_NOT_PRESENT if the slot is absent or disconnecting or the
  // controller is halted or stopping, ZX_ERR_NO_MEMORY on command-context
  // allocation failure or DMA addresses exceeding 32 bits on 32-bit
  // controllers, or an error from InitializeSlotBuffer(), Endpoint::Init(),
  // InitializeOutputContextBuffer(), or TrySubmitCommand().
  TRBPromise AddressDeviceCommand(uint8_t slot_id, uint8_t port_id, std::optional<HubInfo> hub_info,
                                  bool bsr);

  // Issues Address Device (BSR=0) for a slot in Default state (e.g., after
  // BSR=1). Returns ZX_ERR_INVALID_ARGS on invalid slot_id,
  // ZX_ERR_IO_NOT_PRESENT if the slot is absent, unaddressed, or disconnecting
  // or if the controller is halted or stopping, ZX_ERR_NO_MEMORY on command
  // context allocation or command-ring growth failure, or a status from
  // PeekCommandRingControlRegister() / command_ring_.AddTRB().
  TRBPromise AddressDeviceCommand(uint8_t slot_id, uint8_t port_id);

  // Issues Evaluate Context to update Endpoint 0 MAX_PACKET_SIZE (Full-Speed
  // sizes {8, 16, 32, 64} per USB 2.0 §9.6.1 Table 9-8). Returns
  // ZX_ERR_INVALID_ARGS on invalid slot_id/bMaxPacketSize0,
  // ZX_ERR_IO_NOT_PRESENT if the slot is absent, unaddressed, or disconnecting
  // or if the controller is halted or stopping, ZX_ERR_NO_MEMORY on command
  // context allocation or command-ring growth failure, or a status from
  // command_ring_.AddTRB().
  TRBPromise SetMaxPacketSizeCommand(uint8_t slot_id, uint8_t bMaxPacketSize0);

  // Returns the speed for slot, or std::nullopt if the slot is invalid,
  // absent, or disconnecting, its speed is undefined
  // (fuchsia_hardware_usb_descriptor::UsbSpeed::kUndefined), or (for root-port
  // devices) MMIO is unmapped, the port is out of range, or PORTSC reads
  // all-ones.
  std::optional<usb_speed_t> GetDeviceSpeed(uint8_t slot);

  usb_speed_t GetPortSpeed(uint8_t port_id) const;

  size_t slot_size_bytes() const { return slot_size_bytes_; }

  // Returns the value in the CAPLENGTH register
  uint8_t CapLength() const { return cap_length_; }

  static uint8_t DeviceIdToSlotId(uint8_t device_id) { return static_cast<uint8_t>(device_id + 1); }

  static uint8_t SlotIdToDeviceId(uint8_t slot_id) { return static_cast<uint8_t>(slot_id - 1); }

  // Returns true if the device_id is within valid bounds for device_state_.
  bool IsValidDeviceId(uint32_t device_id) const { return device_id < max_slots_; }

  // Returns true if the 1-based slot_id is within valid bounds for device_state_.
  bool IsValidSlotId(uint32_t slot_id) const {
    return slot_id != 0 && IsValidDeviceId(slot_id - 1);
  }

  // Returns true if b_max_packet_size0 is a valid Full-Speed Control Endpoint 0
  // maximum packet size (8, 16, 32, or 64 bytes per USB 2.0 §9.6.1 Table 9-8).
  static constexpr bool IsValidFullSpeedEndpoint0MaxPacketSize(uint8_t b_max_packet_size0) {
    switch (b_max_packet_size0) {
      case 8:
      case 16:
      case 32:
      case 64:
        return true;
      default:
        return false;
    }
  }

  // Returns true if ep_address maps to a valid endpoint index.
  // EP0 (ep_address == 0) maps to index 0 (DCI 1).
  // Non-EP0 must map to an index in [1, 30] (DCI 2..31).
  static bool IsValidEndpointAddress(uint8_t ep_address) {
    if (ep_address == 0) {
      return true;
    }
    // Ensure reserved bits are equal to zero.
    if ((ep_address & 0x70) != 0) {
      return false;
    }
    uint8_t ep_num = ep_address & 0x0F;
    if (ep_num == 0) {
      return false;
    }
    uint8_t index = XhciEndpointIndex(ep_address);
    return index >= 1 && index <= 30;
  }

  void SetDeviceInformation(uint8_t slot, uint8_t port, const std::optional<HubInfo>& hub);

  uint8_t GetPortCount() { return static_cast<uint8_t>(params_.MaxPorts()); }

  // Resets a port. Not to be confused with ResetDevice.
  void ResetPort(uint16_t port);

  // Waits for xHCI bringup to complete
  void WaitForBringup() { sync_completion_wait(&bringup_, ZX_TIME_INFINITE); }

  CommandRing* GetCommandRing() { return &command_ring_; }

  fbl::RefPtr<DeviceState> GetDeviceState(uint32_t device_id) const {
    fbl::AutoLock _(&device_state_lock_);
    if (device_id >= device_state_.size()) {
      return nullptr;
    }
    return device_state_[device_id];
  }

  void SetDeviceState(uint32_t device_id, fbl::RefPtr<DeviceState> state) {
    fbl::RefPtr<DeviceState> old_state;
    {
      fbl::AutoLock _(&device_state_lock_);
      if (device_id < device_state_.size()) {
        old_state = std::move(device_state_[device_id]);
        device_state_[device_id] = std::move(state);
      }
    }
  }

  fbl::RefPtr<DeviceState> TakeDeviceState(uint32_t device_id) {
    fbl::AutoLock _(&device_state_lock_);
    if (device_id >= device_state_.size()) {
      return nullptr;
    }
    return std::move(device_state_[device_id]);
  }

  bool IsDeviceStateInstalled(uint32_t device_id, const DeviceState* expected) const {
    if (!expected) {
      return false;
    }
    fbl::AutoLock _(&device_state_lock_);
    return device_id < device_state_.size() && device_state_[device_id].get() == expected;
  }

  void ClearDeviceStateIfMatches(uint32_t device_id, const DeviceState* expected) {
    fbl::RefPtr<DeviceState> old_state;
    {
      fbl::AutoLock _(&device_state_lock_);
      if (device_id < device_state_.size() && device_state_[device_id].get() == expected) {
        old_state = std::move(device_state_[device_id]);
      }
    }
  }

  // Publishes dcbaa_[slot] = phys under leaf lock device_state_lock_ iff
  // |slot| is valid, dcbaa_ is initialized, |phys| is non-zero, and |expected|
  // is non-null and still the installed DeviceState for |slot|. Otherwise
  // returns false without modifying dcbaa_[slot].
  [[nodiscard]] bool SetDcbaaEntryIfMatches(uint8_t slot, const DeviceState* expected,
                                            zx_paddr_t phys) __TA_EXCLUDES(device_state_lock_) {
    if (!expected || !IsValidSlotId(slot) || phys == 0) {
      return false;
    }
    fbl::AutoLock _(&device_state_lock_);
    const uint32_t device_id = SlotIdToDeviceId(slot);
    if (!dcbaa_ || device_id >= device_state_.size() ||
        device_state_[device_id].get() != expected) {
      return false;
    }
    dcbaa_[slot] = phys;
    // Order the uncached DCBAA store before the Address Device doorbell write.
    WriteDataSynchronizationBarrier();
    return true;
  }

  enum class DcbaaClearPolicy : uint8_t {
    // Caller keeps the Device Context page pinned across this call so no
    // replacement can alias |expected_phys| (including across concurrent
    // ResetAllDevices(), because DeviceState::ResetHci() leaves
    // device_context_ pinned until ~DeviceState()); clear whenever
    // dcbaa_[slot] still equals |expected_phys| even if an unaddressed
    // replacement is installed.
    kContextPinned,
    // Defense-in-depth policy for DisableSlotCommand() without an owning
    // |keep_alive| (from ~DeviceState()), where the caller cannot guarantee
    // the context page stays pinned across the continuation
    // (RunSynchronously() may return early); clear only while
    // device_state_[slot - 1] is empty.
    kRequireEmptySlot,
  };

  // Clears dcbaa_[slot] = 0 under leaf lock device_state_lock_ iff |slot| is
  // valid, dcbaa_ is initialized, |expected_phys| is non-zero, dcbaa_[slot]
  // still holds |expected_phys|, and |policy| is satisfied. Callers must first
  // confirm hardware is done with the entry (never enqueued, Disable Slot
  // completed with Success or SlotNotEnabledError, or IsControllerHalted()
  // followed by BarrierBeforeRelease()).
  void ClearDcbaaEntryIfMatches(uint8_t slot, DcbaaClearPolicy policy, zx_paddr_t expected_phys)
      __TA_EXCLUDES(device_state_lock_) {
    if (!IsValidSlotId(slot) || expected_phys == 0) {
      return;
    }
    fbl::AutoLock _(&device_state_lock_);
    const uint32_t device_id = SlotIdToDeviceId(slot);
    if (!dcbaa_ || (policy == DcbaaClearPolicy::kRequireEmptySlot &&
                    device_id < device_state_.size() && device_state_[device_id] != nullptr)) {
      return;
    }
    if (dcbaa_[slot] == expected_phys) {
      dcbaa_[slot] = 0;
      // Complete uncached DCBAA clear before unpinning the Device Context page.
      BarrierBeforeRelease();
    }
  }

  size_t DeviceStateCount() const {
    fbl::AutoLock _(&device_state_lock_);
    return device_state_.size();
  }

  bool HasDeviceState() const {
    fbl::AutoLock _(&device_state_lock_);
    return static_cast<bool>(device_state_);
  }

  std::shared_ptr<const std::atomic<bool>> alive_token() const { return alive_token_; }

  struct QuarantinedDma {
    std::vector<std::unique_ptr<dma_buffer::PagedBuffer>> context_buffers;
    fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>> ring_buffers;
    // Extracted from TRBContext, which is slab-allocated by TransferRing and
    // must be freed before ~TransferRing().
    std::vector<usb::RequestVariant> pending_requests;
    std::vector<std::shared_ptr<const void>> pinned_vmos;
    // (slot, device_context_phys) metadata for context_buffers; cleared via
    // ClearDcbaaEntryIfMatches(kContextPinned) before unpinning on release.
    std::vector<std::pair<uint8_t, zx_paddr_t>> dcbaa_entries;

    bool empty() const {
      return context_buffers.empty() && ring_buffers.is_empty() && pending_requests.empty() &&
             pinned_vmos.empty() && dcbaa_entries.empty();
    }

    // Counts owned DMA resources only; excludes dcbaa_entries metadata.
    size_t entry_count() const {
      return context_buffers.size() + ring_buffers.size_slow() + pending_requests.size() +
             pinned_vmos.size();
    }
  };

  // Quarantines slot context, transfer ring, pending request, and pinned VMO
  // DMA resources when DeviceState is destroyed while the controller is
  // unhalted without a confirmed Disable Slot completion. Re-checks halt state
  // after unlocking and may release/complete callbacks inline, so callers must
  // hold no locks across this call.
  void QuarantineDeviceStateDma(uint8_t slot, QuarantinedDma dma)
      __TA_EXCLUDES(quarantine_lock_, device_state_lock_);

  // Completes an aborted Banjo request with ZX_ERR_IO_NOT_PRESENT and drops a
  // FidlRequest (releasing its handles/shared VMO pins without re-entering
  // EndpointServer). Shared between xhci-device-state.cc and usb-xhci.cc.
  // Callers must free any owning TRBContext first and hold no locks because
  // Banjo completion callbacks may re-enter the driver.
  static void CompleteAbortedRequest(usb::RequestVariant req) {
    if (auto* banjo_req = std::get_if<Request>(&req)) {
      banjo_req->Complete(ZX_ERR_IO_NOT_PRESENT, 0);
    }
  }

  size_t QuarantinedEntryCountForTesting() const __TA_EXCLUDES(quarantine_lock_);
  void DrainUntilQuiescentForTesting() { DrainUntilQuiescent(); }

  void InitDeviceState(fbl::Array<fbl::RefPtr<DeviceState>> states) {
    fbl::Array<fbl::RefPtr<DeviceState>> old_states;
    {
      fbl::AutoLock _(&device_state_lock_);
      old_states = std::move(device_state_);
      device_state_ = std::move(states);
    }
  }

  fbl::Array<fbl::RefPtr<DeviceState>> TakeAllDeviceStates() {
    fbl::AutoLock _(&device_state_lock_);
    return std::move(device_state_);
  }

  fbl::Mutex& port_state_mutex() const __TA_RETURN_CAPABILITY(port_state_mutex_) {
    return port_state_mutex_;
  }

  // Returns the state of a 1-based port index.
  PortState& GetPortState(size_t port_id) __TA_REQUIRES(port_state_mutex_) {
    ZX_ASSERT(port_id >= 1 && port_id <= port_state_.size());
    return port_state_[port_id - 1];
  }
  const PortState& GetPortState(size_t port_id) const __TA_REQUIRES(port_state_mutex_) {
    ZX_ASSERT(port_id >= 1 && port_id <= port_state_.size());
    return port_state_[port_id - 1];
  }
  // Indicates whether or not the controller supports cache coherency
  // for transfers.
  bool HasCoherentCache() const { return has_coherent_cache_; }

  // Per the Intel xHCI 1.2 Specification, Section 5.1 (Register Conventions)
  // (https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf),
  // 64-bit address registers (CRCR in Section 5.4.5, DCBAAP in Section 5.4.6, ERSTBA in Section
  // 5.5.2.3.2, and ERDP in Section 5.5.2.3.3) are normally written with Qword accesses when
  // HCCPARAMS1.AC64 = 1 (retained for coherent PCI controllers). However, non-coherent platform
  // controllers using Synopsys DWC3 / DWC_usb31 sit
  // behind a 32-bit internal CSR bridge that downsizes an AArch64 64-bit store into LO (+0x0)
  // followed by HI (+0x4), latching the 64-bit pointer on the LO write while HI is still stale.
  // Issue two ordered 32-bit stores with HI (+0x4) before LO (+0x0) so physical addresses >= 4 GiB
  // are never truncated.
  template <typename RegType>
  void Write64Reg(fdf::MmioBuffer* mmio, RegType reg) const {
    static_assert(sizeof(typename RegType::ValueType) == sizeof(uint64_t),
                  "Write64Reg requires a 64-bit hwreg register");
    if (!HasCoherentCache()) {
      const uint64_t val = reg.reg_value();
      mmio->Write32(static_cast<uint32_t>(val >> 32u), reg.reg_addr() + sizeof(uint32_t));
      mmio->Write32(static_cast<uint32_t>(val), reg.reg_addr());
    } else {
      reg.WriteTo(mmio);
    }
  }

  void SetHasCoherentCacheForTesting(bool coherent) { has_coherent_cache_ = coherent; }
  // Indicates whether or not the controller has a cache coherent state.
  // Currently, this is the same as HasCoherentCache, but the spec
  // leaves open the possibility that a controller may have a coherent cache,
  // but not a coherent state.
  bool HasCoherentState() const { return HasCoherentCache(); }
  // Returns whether or not we are running in Qemu. Quirks need to be applied
  // where the emulated controller violates the xHCI specification.
  bool IsQemu() { return qemu_quirk_; }

  // Schedules a promise for execution on the executor
  void ScheduleTask(uint16_t target_interrupter, TRBPromise promise) {
    interrupter(target_interrupter).ring().ScheduleTask(std::move(promise));
  }

  // Schedules a promise for execution on the executor
  void ScheduleTask(uint16_t target_interrupter, fpromise::promise<void, zx_status_t> promise) {
    interrupter(target_interrupter).ring().ScheduleTask(std::move(promise));
  }

  bool IsControllerHalted() const {
    return stopped_cleanly_.load(std::memory_order_acquire) || !mmio_.has_value() ||
           USBSTS::Get(cap_length_).ReadFrom(&mmio_.value()).HCHalted();
  }

  bool IsHaltedOrStopping() const {
    if (!running_ || stopped_cleanly_.load(std::memory_order_acquire) || !mmio_.has_value()) {
      return true;
    }
    const USBCMD cmd = USBCMD::Get(cap_length_).ReadFrom(&mmio_.value());
    return cmd.reg_value() == std::numeric_limits<uint32_t>::max() || !cmd.ENABLE() ||
           USBSTS::Get(cap_length_).ReadFrom(&mmio_.value()).HCHalted();
  }

  // Schedules the promise for execution and synchronously waits for it to complete
  template <typename V>
  zx_status_t RunSynchronously(uint16_t target_interrupter,
                               fpromise::promise<V, zx_status_t> promise) {
    struct SyncState {
      sync_completion_t completion;
      zx_status_t completion_code = ZX_ERR_IO_NOT_PRESENT;
    };
    auto state = std::make_shared<SyncState>();
    auto continuation = promise.then([state](fpromise::result<V, zx_status_t>& result) {
      if (result.is_ok()) {
        state->completion_code = ZX_OK;
      } else {
        state->completion_code = result.error();
      }
      sync_completion_signal(&state->completion);
      return result;
    });
    ScheduleTask(target_interrupter, continuation.box());
    RunUntilIdle(target_interrupter);
    while (sync_completion_wait(&state->completion, zx::msec(5).get()) == ZX_ERR_TIMED_OUT) {
      if (IsHaltedOrStopping()) {
        AbortPendingCommands();
        RunUntilIdle(target_interrupter);
        if (sync_completion_wait(&state->completion, 0) != ZX_OK) {
          return ZX_ERR_IO_NOT_PRESENT;
        }
        break;
      }
      RunUntilIdle(target_interrupter);
    }
    return state->completion_code;
  }

  void AbortPendingCommands();

  // Creates a promise that resolves after a timeout
  fpromise::promise<void, zx_status_t> Timeout(uint16_t target_interrupter, zx::time deadline);

  // Posts a delayed callback directly onto |target_interrupter|'s dispatcher so it executes
  // serialized with IRQ and ring-0 bringup work rather than via executor_.run_until_idle().
  [[nodiscard]] zx_status_t PostDelayedTask(uint16_t target_interrupter, zx::time deadline,
                                            fit::closure task);

  // Provides a barrier for promises.
  // After this method is invoked, all pending promises on all interrupters will be flushed.
  void RunUntilIdle() {
    for (auto& it : interrupters_) {
      if (it.active()) {
        it.ring().RunUntilIdle();
      }
    }
  }

  // Provides a barrier for promises.
  // After this method is invoked, all pending promises on the target interrupter will be flushed.
  void RunUntilIdle(uint16_t target_interrupter) {
    if (target_interrupter < interrupters_.size()) {
      interrupter(target_interrupter).ring().RunUntilIdle();
    }
  }

  // interrupter(uint32_t i): returns the interrupter with the corresponding index
  Interrupter& interrupter(uint16_t i) { return interrupters_[i]; }

  zx::result<> Init(std::unique_ptr<dma_buffer::BufferFactory> buffer_factory);
  zx::result<> TestInit(void* test_harness);

  const zx::bti& bti() const { return bti_; }

  size_t GetPageSize() const { return page_size_; }

  bool Is32BitController() const { return is_32bit_; }

  uint16_t irq_count() const { return irq_count_; }

  void SetRunningForTesting(bool running) { running_ = running; }
  void SetRuntimeOffsetForTesting(uint32_t offset) { runtime_offset_.set_reg_value(offset); }
  void SetHaltTimeoutForTesting(zx::duration timeout) {
    halt_timeout_ns_.store(timeout.get(), std::memory_order_release);
  }
  void SetStartTimeoutForTesting(zx::duration timeout) {
    start_timeout_ns_.store(timeout.get(), std::memory_order_release);
  }
  bool IsSetInterfacePollActiveForTesting() const { return pending_set_interface_.has_value(); }
  uint32_t HaltWaitEntriesForTesting() const {
    return halt_wait_entries_.load(std::memory_order_acquire);
  }
  uint32_t HaltPollEntriesForTesting() const {
    return halt_poll_entries_.load(std::memory_order_acquire);
  }
  bool IsDeferredHaltPollActiveForTesting() const {
    return halt_poll_state_ == DeferredHaltPollState::kPolling;
  }
  void SetDeferredHaltDoneCallbackForTesting(fit::closure callback) {
    deferred_halt_done_for_testing_ = std::move(callback);
  }
  void SignalBringupForTesting() { sync_completion_signal(&bringup_); }
  bool IsBringupSignaledForTesting() const { return sync_completion_signaled(&bringup_); }
  zx_status_t FlushDdkCallbacksForTesting(zx::duration timeout = zx::duration::infinite()) {
    auto done = std::make_shared<libsync::Completion>();
    if (!PostCallback([signal = fit::defer([done] { done->Signal(); })] {})) {
      return ZX_OK;
    }
    return done->Wait(timeout);
  }
  bool IsDdkInteractionStartedForTesting() {
    fbl::AutoLock _(&ddk_interaction_lock_);
    return ddk_interaction_started_;
  }
  bool IsDdkInteractionShuttingDownForTesting() {
    fbl::AutoLock _(&ddk_interaction_lock_);
    return ddk_interaction_shutting_down_;
  }
  bool IsBusInterfaceValidForTesting() { return IsBusConnected(); }
  bool HasPhyClientForTesting() const { return phy_.is_valid(); }
  bool HasControllerNodeForTesting() const { return controller_.is_valid(); }
  void SetHubRemoveEnqueuedCompletionForTesting(std::shared_ptr<libsync::Completion> completion) {
    fbl::AutoLock _(&ddk_interaction_lock_);
    hub_remove_enqueued_for_testing_ = std::move(completion);
  }

  // Enqueues |command| on command_ring_ and rings Doorbell 0. Returns a
  // synchronous error without enqueueing a TRB or ringing Doorbell 0 if the
  // controller is halted or stopping, |trb_context| is null, or
  // command_ring_.AddTRB() fails. May be called while holding
  // DeviceState::transaction_lock() (lock order: transaction_lock_ ->
  // command_ring_.mutex_).
  zx::result<TRBPromise> TrySubmitCommand(const TRB& command,
                                          std::unique_ptr<TRBContext> trb_context);

  // Asynchronously submits a command to the command queue. Returns
  // ZX_ERR_IO_NOT_PRESENT if the controller is halted or stopping,
  // ZX_ERR_NO_MEMORY if trb_context is null, or an error from
  // command_ring_.AddTRB(). May be called while holding
  // DeviceState::transaction_lock() (lock order: transaction_lock_ ->
  // command_ring_.mutex_).
  TRBPromise SubmitCommand(const TRB& command, std::unique_ptr<TRBContext> trb_context);

  // Retrieves the current test harness
  template <class T>
  T* GetTestHarness() const {
    return static_cast<T*>(test_harness_);
  }

  dma_buffer::BufferFactory& buffer_factory() const { return *buffer_factory_; }

  // Test-only seam; caller must synchronize with concurrent DMA allocations.
  std::unique_ptr<dma_buffer::BufferFactory> SetBufferFactoryForTesting(
      std::unique_ptr<dma_buffer::BufferFactory> factory) {
    return std::exchange(buffer_factory_, std::move(factory));
  }

  inspect::Node& inspect_root_node() { return inspect_.root; }

  void RingDoorbell(uint8_t slot, uint8_t target);

  // Masks IMAN(interrupter_index).IE while preserving RsvdP bits and clearing RW1C IMAN.IP to 0,
  // skipping writes once running_ is false or stopped_cleanly_ is set, or on 0xFFFFFFFF reads.
  void DisableInterrupterInterrupt(const RuntimeRegisterOffset& offset, uint16_t interrupter_index,
                                   fdf::MmioBuffer* mmio) {
    if (!running_ || stopped_cleanly_.load(std::memory_order_acquire)) {
      return;
    }
    MaskInterrupterIman(offset, interrupter_index, mmio);
  }

  fidl::ClientEnd<fuchsia_power_system::ActivityGovernor> ConnectActivityGovernor() const {
    if (config_.enable_suspend() && incoming_) {
      zx::result client = incoming_->Connect<fuchsia_power_system::ActivityGovernor>();
      if (client.is_ok() && client->is_valid()) {
        return std::move(*client);
      }
      fdf::warn("Failed to connect to power system: {}, continuing without it", client);
    }
    return {};
  }

 private:
  static constexpr zx::duration kHaltTimeout = zx::msec(50);
  static constexpr zx::duration kHaltPollInterval = zx::usec(250);
  static constexpr zx::duration kStartTimeout = zx::sec(15);
  static constexpr zx::duration kStartPollInterval = zx::msec(1);

  static bool CanBlockCurrentThread();

  // Runs |setup| under state->transaction_lock() on stack copies of the slot's
  // InputControlContext and EP0 EndpointContext, writes the updated contexts
  // via aligned uncached DMA helpers, issues DataMemoryBarrier(), and submits
  // the command via TrySubmitCommand(), restoring InputContext on pre-enqueue
  // submission failure. Returns ZX_ERR_IO_NOT_PRESENT if the slot or
  // controller is unavailable, ZX_ERR_NO_MEMORY on context allocation failure,
  // or a status from |setup| or TrySubmitCommand().
  TRBPromise SubmitEp0ContextCommand(
      std::string_view caller, uint8_t slot_id,
      fit::function<zx_status_t(TransferRing& ep0_ring, InputControlContext* control,
                                EndpointContext* endpoint_context,
                                usb_xhci::AddressDeviceStruct* cmd, TRBContext* context)>
          setup);
  void InitiateControllerHalt();
  void WaitForControllerHalt(std::string_view caller);
  bool AssertControllerHaltedOrTerminate(std::string_view caller) const;
  void StartDeferredShutdownOnDispatcher(bool was_running, zx_status_t status);
  void PollControllerHaltOnDispatcher();
  void ScheduleDeferredHaltPoll(std::string_view action);
  void FinishDeferredShutdownOnDispatcher();
  void CancelDeferredHaltPollOnDispatcher();
  void NotifyDeferredHaltDoneForTesting();
  void PollSetInterfaceStartOnDispatcher();
  void FinishPendingSetInterfaceOnDispatcher(zx_status_t status);
  void CancelSetInterfaceStartPollOnDispatcher(zx_status_t status);
  static void MaskInterrupterIman(const RuntimeRegisterOffset& offset, uint16_t interrupter_index,
                                  fdf::MmioBuffer* mmio) {
    // Per Intel xHCI 1.2 Section 5.5.2.1, IMAN.IP (bit 0) is RW1C; clear IP to 0 before writing
    // so RsvdP bits are preserved without unintentionally clearing a pending interrupt bit.
    IMAN iman = IMAN::Get(offset, interrupter_index).ReadFrom(mmio);
    if (iman.reg_value() != UINT32_MAX) {
      iman.set_IP(0).set_IE(0).WriteTo(mmio);
    }
  }
  void TeardownHardwareAndDispatchers(std::string_view caller, bool wait_for_halt,
                                      bool remask_after_stop);
  bool HasQuarantinedDma() const __TA_EXCLUDES(quarantine_lock_) {
    fbl::AutoLock _(&quarantine_lock_);
    return !quarantined_dma_.empty();
  }
  bool HasPendingDma() const __TA_EXCLUDES(quarantine_lock_) {
    return HasDeviceState() || HasQuarantinedDma();
  }
  // Clears matching dcbaa_[slot] entries and completes/frees quarantined DMA
  // buffers, VMOs, and requests. Caller must confirm IsControllerHalted() and
  // issue BarrierBeforeRelease() first. Returns true if any quarantined pending
  // requests were drained.
  bool ReleaseQuarantinedDeviceStateDma() __TA_EXCLUDES(quarantine_lock_, device_state_lock_);
  void FinalizeTeardown() __TA_EXCLUDES(quarantine_lock_) {
    // Callers with mmio_ and HasPendingDma() halt (or self-terminate) and drain
    // first, or Stop() already did (stopped_cleanly_); !mmio_ never quarantines
    // because IsControllerHalted() returns true.
    ZX_ASSERT(!HasQuarantinedDma());
    // Mark UsbXhci dead before dropping DeviceStates so ~DeviceState() neither
    // re-enters hci_ nor touches destroyed interrupters_.
    alive_token_->store(false, std::memory_order_release);
    (void)TakeAllDeviceStates();
    interrupters_.reset();
  }
  void CleanupFailedInit();
  void ScheduleRemoveControllerOnError(zx_status_t status);
  void RemoveControllerOnError(zx_status_t status);
  bool DrainAllDeviceTransferRings() const;
  bool DrainPendingOnce();
  void DrainUntilQuiescent();
  void DisconnectAllDevices() const;
  void ResetAllDevices() const;
  void ShutdownDdkInteractionDispatcher();
  std::vector<fbl::RefPtr<DeviceState>> CollectDisconnectSubtree(fbl::RefPtr<DeviceState> root);
  static bool DrainDeviceTransferRings(const fbl::RefPtr<DeviceState>& state);
  void DrainAndResetDeviceOnInterrupter(const fbl::RefPtr<DeviceState>& state, bool clear_dcbaa);
  bool DrainDisabledSubtree(
      const std::vector<fbl::RefPtr<DeviceState>>& targets,
      const fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>& results,
      std::string_view context, std::vector<fbl::RefPtr<DeviceState>>* removable_downstream,
      zx_status_t* root_error);
  zx_status_t RemoveSubtreeFromBusOnDdkDispatcher(
      const fbl::RefPtr<DeviceState>& root,
      const std::vector<fbl::RefPtr<DeviceState>>& removable_downstream, zx_status_t root_error)
      __TA_EXCLUDES(ddk_interaction_lock_);
  bool IsOnDdkInteractionDispatcherLocked() const __TA_REQUIRES(ddk_interaction_lock_) {
    const fdf::UnownedDispatcher current_dispatcher = fdf::Dispatcher::GetCurrent();
    return ddk_interaction_dispatcher_.get() != nullptr && current_dispatcher->get() != nullptr &&
           current_dispatcher->async_dispatcher() == ddk_interaction_dispatcher_.async_dispatcher();
  }
  // Shared ownership keeps the SyncClient channel alive across an in-flight IPC on
  // ddk_interaction_dispatcher_ even if bus_ is cleared or replaced concurrently.
  using BusClient = std::shared_ptr<fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHciInterface>>;

  // Non-blocking probe for whether the bus interface channel is still open.
  static bool IsBusClientOpen(const BusClient& bus) {
    if (!bus || !bus->is_valid()) {
      return false;
    }

    return bus->client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(),
                                                nullptr) != ZX_OK;
  }

  // Snapshots the FIDL bus interface client under ddk_interaction_lock_ so callers can invoke
  // bus methods without holding ddk_interaction_lock_ across IPC calls.
  BusClient SnapshotBusClient() __TA_EXCLUDES(ddk_interaction_lock_) {
    fbl::AutoLock _(&ddk_interaction_lock_);
    return bus_;
  }

  bool IsBusConnected() __TA_EXCLUDES(ddk_interaction_lock_) {
    return IsBusClientOpen(SnapshotBusClient());
  }

  // Clears bus_ only if it still refers to |expected| so a stale PEER_CLOSED cannot clobber a
  // newly rebound client, and releases the handle outside ddk_interaction_lock_.
  void ClearBusClientIfMatching(const BusClient& expected) __TA_EXCLUDES(ddk_interaction_lock_) {
    BusClient dropped;
    {
      fbl::AutoLock _(&ddk_interaction_lock_);
      if (bus_ == expected) {
        dropped = std::move(bus_);
      }
    }
  }

  DISALLOW_COPY_ASSIGN_AND_MOVE(UsbXhci);

  // We don't currently take good advantage of multiple interrupters.  Limit the
  // number we create to save resources for now.
  static constexpr uint16_t kMaxInterrupters = 2;

  bool PostCallback(fit::closure callback) __TA_EXCLUDES(ddk_interaction_lock_) {
    fbl::AutoLock _(&ddk_interaction_lock_);
    if (ddk_interaction_shutting_down_ || !ddk_interaction_dispatcher_.get()) {
      return false;
    }
    return async::PostTask(ddk_interaction_dispatcher_.async_dispatcher(), std::move(callback)) ==
           ZX_OK;
  }

  fpromise::promise<void, zx_status_t> ConfigureHubAsync(uint32_t device_id, usb_speed_t speed,
                                                         const usb_hub_descriptor_t* desc,
                                                         bool multi_tt);

  // UsbHci Helper Functions
  // Queues a control request
  void UsbHciControlRequestQueue(Request request);

  // InterrupterMapping: finds an interrupter. Currently finds the interrupter with the least
  // pressure.
  uint16_t InterrupterMapping();

  xhci_config::Config config_ = {};
  std::shared_ptr<fdf::Namespace> incoming_;

  // Global scheduler lock. This should be held when adding or removing
  // interrupters, and; eventually dynamically assigning transfer rings
  // to interrupters.
  fbl::Mutex scheduler_lock_;

  zx_status_t CreateNode();

  // PCI protocol client (if x86)
  fdf::Pci pci_;

  // PDev (if ARM)
  fdf::PDev pdev_;

  // Declared before mmio_ and DMA members so non-clean teardown (~UsbXhci)
  // closes phy_ only after hardware/DMA resources are released. Accessed only
  // on the default driver dispatcher (InitMmio(), ResetController(),
  // CleanupFailedInit(), Stop()); halt-timeout CleanupFailedInit() and Stop()
  // self-terminate before closing phy_.
  fidl::SyncClient<fuchsia_hardware_usb_phy::UsbPhy> phy_;
  // Set on clean CleanupFailedInit() or Stop() after child drivers have stopped
  // (per DFv2 stop order) and all internal dispatchers (interrupters_,
  // halt_poll_task_, and ddk_interaction_dispatcher_) have stopped, right
  // before closing phy_. Guards subsequent post-Stop() / post-Init-failure
  // calls (such as DisableInterrupterInterrupt(), ~UsbXhci(), or Shutdown())
  // so no further MMIO accesses occur once host teardown has been signaled.
  std::atomic<bool> stopped_cleanly_{false};

  // MMIO buffer for communicating with the physical hardware
  // Must be optional to allow for asynchronous initialization,
  // since an MmioBuffer has no default constructor.
  std::optional<fdf::MmioBuffer> mmio_;

  // The number of IRQs supported by the HCI
  uint16_t irq_count_;

  // Array of interrupters, which service interrupts from the HCI
  fbl::Array<Interrupter> interrupters_;

  // Pointer to the start of the device context base address array
  // See xHCI section 6.1 for more information.
  uint64_t* dcbaa_ __TA_GUARDED(device_state_lock_) = nullptr;

  // IO buffer for the device context base address array
  std::unique_ptr<dma_buffer::PagedBuffer> dcbaa_buffer_;

  // BTI for retrieving physical memory addresses from IO buffers.
  zx::bti bti_;

  // Leaf lock and single-bag storage for DeviceState DMA quarantined while the
  // controller is unhalted. Released only once IsControllerHalted() holds (by
  // DrainPendingOnce() and QuarantineDeviceStateDma(), assuming a halted
  // controller is not restarted without HCRST, matching
  // DrainAllDeviceTransferRings()). Intentionally, a Banjo request quarantined
  // while the controller keeps running stays pending (and FIDL requests,
  // buffers, and VMOs stay pinned) until halt (such as Stop(), Shutdown(), or
  // ~UsbXhci()), and an in-flight Disable Slot that later succeeds does not
  // release its slot's DMA. Teardown gates check HasPendingDma() so callers
  // halt or self-terminate and drain via DrainUntilQuiescent() before
  // FinalizeTeardown(). Never hold quarantine_lock_ across transaction_lock_,
  // callbacks, request completion, or VMO unpinning.
  mutable fbl::Mutex quarantine_lock_;
  QuarantinedDma quarantined_dma_ __TA_GUARDED(quarantine_lock_);

  // xHCI scratchpad buffers (see xHCI section 4.20)
  fbl::Array<std::unique_ptr<dma_buffer::ContiguousBuffer>> scratchpad_buffers_;

  // IO buffer for the scratchpad buffer array
  std::unique_ptr<dma_buffer::PagedBuffer> scratchpad_buffer_array_;

  std::unique_ptr<dma_buffer::BufferFactory> buffer_factory_;

  // Page size of the HCI
  size_t page_size_;

  // xHCI command ring (see xHCI section 4.6.1)
  CommandRing command_ring_;

  // Whether or not the host controller is 32 bit
  bool is_32bit_ = false;

  // Whether or not the HCI's cache is coherent with the CPU
  bool has_coherent_cache_ = false;

  // Offset to the doorbells. See xHCI section 5.3.7
  DoorbellOffset doorbell_offset_;

  // The value in the CAPLENGTH register (see xHCI section 5.3.1)
  uint8_t cap_length_ = 0;

  // The last recorded MFINDEX value
  std::atomic<uint32_t> last_mfindex_ = 0;

  // Runtime register offset (see xHCI section 5.3.8)
  RuntimeRegisterOffset runtime_offset_;

  // Leaf lock guarding device_state_, dcbaa_, and its slot entries. Never hold
  // across transaction_lock_, callbacks, or DeviceState destruction.
  mutable fbl::Mutex device_state_lock_;

  // Status information on connected devices
  fbl::Array<fbl::RefPtr<DeviceState>> device_state_ __TA_GUARDED(device_state_lock_);

  // Leaf lock guarding port_state_. Never hold across transaction_lock_, callbacks, completer
  // invocations, MMIO writes, or executor_/dispatcher waits.
  mutable fbl::Mutex port_state_mutex_;

  // Status information for each port in the system
  fbl::Array<PortState> port_state_ __TA_GUARDED(port_state_mutex_);

  // HCSPARAMS1 register (see xHCI section 5.3.3)
  HCSPARAMS1 params_;

  // HCCPARAMS1 register (see xHCI section 5.3.6)
  HCCPARAMS1 hcc_;

  // Number of slots supported by the HCI
  size_t max_slots_ = 0;

  // The size of a slot entry in bytes
  size_t slot_size_bytes_;

  // Whether or not we are running on Qemu
  bool qemu_quirk_ = false;

  // Number of times the MFINDEX has wrapped
  std::atomic_uint64_t wrap_count_ = 0;

  // Isochronous scheduling threshold in units of frames.
  uint32_t ist_frames_;

  // Pending DDK callbacks that need to be run on the dedicated DDK interaction thread, plus the
  // USB bus protocol client they invoke.
  // Leaf lock: never wait on ddk_interaction_dispatcher_ or invoke bus_ callbacks while holding
  // ddk_interaction_lock_.
  // ddk_interaction_shutdown_ must outlive ddk_interaction_dispatcher_ because the dispatcher's
  // shutdown callback signals ddk_interaction_shutdown_.
  libsync::Completion ddk_interaction_shutdown_;
  fbl::Mutex ddk_interaction_lock_;
  BusClient bus_ __TA_GUARDED(ddk_interaction_lock_);
  bool ddk_interaction_started_ __TA_GUARDED(ddk_interaction_lock_) = false;
  bool ddk_interaction_shutting_down_ __TA_GUARDED(ddk_interaction_lock_) = false;
  fdf::SynchronizedDispatcher ddk_interaction_dispatcher_ __TA_GUARDED(ddk_interaction_lock_);
  std::shared_ptr<libsync::Completion> hub_remove_enqueued_for_testing_
      __TA_GUARDED(ddk_interaction_lock_);

  std::atomic<zx_duration_t> halt_timeout_ns_{kHaltTimeout.get()};
  std::atomic<zx_duration_t> start_timeout_ns_{kStartTimeout.get()};
  std::atomic<uint32_t> halt_wait_entries_{0};
  std::atomic<uint32_t> halt_poll_entries_{0};

  // Whether or not the HCI instance is currently active
  std::atomic_bool running_ = true;

  // Shared liveness token cleared in FinalizeTeardown() (from
  // CleanupFailedInit() and ~UsbXhci()) once internal dispatchers are no
  // longer running, before DeviceState entries and interrupters_ are dropped.
  // External RefPtr<DeviceState> holders must serialize drops against
  // CleanupFailedInit() and ~UsbXhci().
  const std::shared_ptr<std::atomic<bool>> alive_token_ = std::make_shared<std::atomic<bool>>(true);

  // Pointer to the test harness when being called from a unit test
  // This is an opaque pointer that is managed by the test.
  void* test_harness_ = nullptr;

  // Init Helper Functions and Variables
  // Resets the xHCI controller. This should only be called during initialization.
  void ResetController();
  void NotifyPhyConnectStatus();
  // Initializes PCI
  zx_status_t InitPci();
  // Initializes MMIO
  zx_status_t InitMmio();
  // Performs the handoff from the BIOS to the xHCI driver
  void BiosHandoff();
  // Parse Supported Protocol Capability to log the revision and port info.
  void ParseSupportedProtocol();
  // Performs platform-specific initialization functions
  zx_status_t InitQuirks();
  // Complete initialization of host controller.
  // Called after controller is first reset on startup.
  zx_status_t HciFinalize();
  // Completion which is signalled when xHCI enters an operational state
  sync_completion_t bringup_;

  Inspect inspect_;

  compat::SyncInitializedDeviceServer compat_server_;
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_USB_HCI, this, &usb_hci_protocol_ops_};
  fidl::WireSyncClient<fuchsia_driver_framework::NodeController> controller_;
  fidl::ServerBindingGroup<fuchsia_hardware_usb_hci::UsbHci> bindings_;

  std::string node_name_;
  std::optional<inspect::ComponentInspector> inspector_;

  // Deferred HCHalted poll state used when Shutdown() is invoked from a non-blocking dispatcher.
  // Accessed only on the default driver dispatcher() (serialized with Stop()).
  enum class DeferredHaltPollState : uint8_t {
    kIdle,
    kPolling,
    kStopped,
  };
  DeferredHaltPollState halt_poll_state_ = DeferredHaltPollState::kIdle;
  zx::time halt_poll_deadline_ = zx::time::infinite_past();
  std::optional<zx_status_t> deferred_shutdown_remove_status_;
  fit::closure deferred_halt_done_for_testing_;
  // Use async::TaskClosure (handler bound in usb-xhci.cc) rather than TaskClosureMethod so test
  // targets compiling tests/test-xhci.cc without usb-xhci.cc do not reference
  // PollControllerHaltOnDispatcher().
  async::TaskClosure halt_poll_task_;

  // Async HCHalted-clear poll state used by SetInterface() so slow, wedged, or surprise-removed
  // hardware never blocks xhci's default driver dispatcher or Stop(). Accessed only on
  // dispatcher().
  struct PendingSetInterface {
    SetInterfaceCompleter::Async completer;
    BusClient bus;
    zx::time start_time;
    zx::time deadline;
    bool abnormal_logged = false;
  };
  std::optional<PendingSetInterface> pending_set_interface_;
  async::TaskClosure set_interface_poll_task_;
};

}  // namespace usb_xhci

#endif  // SRC_DEVICES_USB_DRIVERS_XHCI_USB_XHCI_H_
