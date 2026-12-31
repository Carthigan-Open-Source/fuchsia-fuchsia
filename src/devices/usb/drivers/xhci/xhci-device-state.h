// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_DEVICE_STATE_H_
#define SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_DEVICE_STATE_H_

#include <lib/dma-buffer/buffer.h>
#include <lib/fpromise/bridge.h>
#include <lib/inspect/cpp/vmo/types.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/types.h>

#include <atomic>
#include <cstddef>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <fbl/ref_ptr.h>

#include "src/devices/usb/drivers/xhci/registers.h"
#include "src/devices/usb/drivers/xhci/xhci-endpoint.h"
#include "src/devices/usb/drivers/xhci/xhci-hub.h"
#include "zircon/compiler.h"

namespace usb_xhci {

// The maximum number of endpoints a USB device can support
constexpr uint8_t kMaxEndpoints = 32;

// Input Control Context (xHCI 1.2 §6.2.5.1): Drop Context Flags (Dword 0) and
// Add Context Flags (Dword 1). Accessed via dma_buffer::PagedBuffer
// ReadStruct/WriteStruct because InputContext is mapped uncached Device memory.
struct InputControlContext {
  uint32_t drop_flags = 0;
  uint32_t add_flags = 0;
};
static_assert(sizeof(InputControlContext) == 2 * sizeof(uint32_t));
static_assert(offsetof(InputControlContext, drop_flags) == 0);
static_assert(offsetof(InputControlContext, add_flags) == sizeof(uint32_t));

// Per xHCI 1.2 §6.2.5, Context Size (HCCPARAMS1.CSZ) is either 32 or 64 bytes.
// InputContext is always a driver-allocated page (>= 4096 bytes), so in-bounds
// accesses at valid context indices are infallible.
inline InputControlContext ReadInputControlContext(const dma_buffer::PagedBuffer& input_context) {
  zx::result<InputControlContext> res = input_context.ReadStruct<InputControlContext>(0);
  ZX_ASSERT_MSG(res.is_ok(), "ReadInputControlContext failed: %s", res.status_string());
  return res.value();
}

inline void WriteInputControlContext(const dma_buffer::PagedBuffer& input_context,
                                     const InputControlContext& control) {
  zx::result<> res = input_context.WriteStruct(control, 0);
  ZX_ASSERT_MSG(res.is_ok(), "WriteInputControlContext failed: %s", res.status_string());
}

inline SlotContext ReadSlotContext(const dma_buffer::PagedBuffer& input_context,
                                   size_t slot_size_bytes) {
  ZX_ASSERT(slot_size_bytes == 32 || slot_size_bytes == 64);
  zx::result<SlotContext> res = input_context.ReadStruct<SlotContext>(slot_size_bytes);
  ZX_ASSERT_MSG(res.is_ok(), "ReadSlotContext failed: %s", res.status_string());
  return res.value();
}

inline void WriteSlotContext(const dma_buffer::PagedBuffer& input_context, size_t slot_size_bytes,
                             const SlotContext& slot_context) {
  ZX_ASSERT(slot_size_bytes == 32 || slot_size_bytes == 64);
  zx::result<> res = input_context.WriteStruct(slot_context, slot_size_bytes);
  ZX_ASSERT_MSG(res.is_ok(), "WriteSlotContext failed: %s", res.status_string());
}

// endpoint_context_index: 0 for EP0, 1..30 for XhciEndpointIndex(ep_addr).
inline EndpointContext ReadEndpointContext(const dma_buffer::PagedBuffer& input_context,
                                           size_t slot_size_bytes, size_t endpoint_context_index) {
  ZX_ASSERT(slot_size_bytes == 32 || slot_size_bytes == 64);
  ZX_ASSERT(endpoint_context_index < kMaxEndpoints - 1);
  zx::result<EndpointContext> res =
      input_context.ReadStruct<EndpointContext>(slot_size_bytes * (2 + endpoint_context_index));
  ZX_ASSERT_MSG(res.is_ok(), "ReadEndpointContext failed: %s", res.status_string());
  return res.value();
}

inline void WriteEndpointContext(const dma_buffer::PagedBuffer& input_context,
                                 size_t slot_size_bytes, size_t endpoint_context_index,
                                 const EndpointContext& endpoint_context) {
  ZX_ASSERT(slot_size_bytes == 32 || slot_size_bytes == 64);
  ZX_ASSERT(endpoint_context_index < kMaxEndpoints - 1);
  zx::result<> res =
      input_context.WriteStruct(endpoint_context, slot_size_bytes * (2 + endpoint_context_index));
  ZX_ASSERT_MSG(res.is_ok(), "WriteEndpointContext failed: %s", res.status_string());
}

// DeviceState is RefCounted. The device itself holds a reference to DeviceState and all its direct
// descendents (if the device is a hub) hold references to DeviceState. DeviceState calls its
// destructor when all references to it is released (see comment in destructor).
// In further detail:
// DeviceState is created when a slot is assigned. A reference is added when a slot is assigned or
// there are any direct descendents that will reference it (In other words, this device is a hub.
// One reference is added per device connected to the hub). A reference is removed when one of its
// descendents is removed or when the hub itself is removed.
class DeviceState : public fbl::RefCounted<DeviceState> {
 public:
  DeviceState(uint32_t device_id, UsbXhci* hci);
  // Callers must not drop the last RefPtr<DeviceState> while holding driver
  // locks, and must serialize external drops against UsbXhci teardown (see
  // UsbXhci::alive_token_). Live FIDL bindings pin DeviceState via
  // Endpoint::binding_refs_ until Endpoint::OnUnbound() finishes; when
  // UsbXhci is already destroyed, ~EndpointServer() does not touch bti_, and
  // pending Banjo callbacks must not dereference UsbXhci or assume
  // fdf::Logger::HasGlobalInstance().
  ~DeviceState();

  void Disconnect() __TA_REQUIRES(transaction_lock_) { disconnecting_ = true; }

  // Precondition: !hub_.has_value() (avoids dropping a parent hub under lock).
  void SetDeviceInformation(uint8_t slot, uint8_t port, const std::optional<HubInfo>& hub)
      __TA_REQUIRES(transaction_lock_) {
    ZX_DEBUG_ASSERT(!hub_.has_value());
    slot_ = slot;
    port_ = port;
    hub_ = hub;
    disconnecting_ = false;
    bus_registration_state_ = BusRegistrationState::kNotAdded;
    slot_disable_started_ = false;
    slot_disable_status_.reset();
    slot_disabled_.Reset();
    ZX_DEBUG_ASSERT(slot_disable_waiters_.empty());
  }

  // True if the device state has been initialized, false otherwise.
  bool IsValid() const { return slot_; }

  uint8_t GetPort() const { return port_; }

  uint8_t GetSlot() const { return slot_; }

  uint16_t GetInterrupterTarget() const { return interrupter_target_; }

  std::optional<HubInfo>& GetHubLocked() __TA_REQUIRES(transaction_lock_) { return hub_; }

  std::optional<HubInfo>& GetHub() {
    fbl::AutoLock l(&transaction_lock_);
    return hub_;
  }

  bool IsDisconnecting() const __TA_REQUIRES(transaction_lock_) { return disconnecting_; }

  // Transitions bus registration state from kNotAdded -> kAdded when bus.AddDevice() succeeds.
  // Returns false if RemoveSubtreeFromBusOnDdkDispatcher() already ran reentrantly during
  // bus.AddDevice() (state is kRemoved), signaling that the caller should immediately remove the
  // newly registered device from bus_ instead of leaving it orphaned.
  bool MarkBusDeviceAddedLocked() __TA_REQUIRES(transaction_lock_) {
    if (bus_registration_state_ == BusRegistrationState::kRemoved) {
      return false;
    }
    bus_registration_state_ = BusRegistrationState::kAdded;
    return true;
  }

  // Transitions bus registration state to kRemoved and returns true iff the device was previously
  // marked kAdded.
  bool TakeBusDeviceAddedForRemovalLocked() __TA_REQUIRES(transaction_lock_) {
    return std::exchange(bus_registration_state_, BusRegistrationState::kRemoved) ==
           BusRegistrationState::kAdded;
  }

  // Marks that a Disable Slot command has been issued for this slot. Returns the previous value.
  bool ExchangeSlotDisableStarted() __TA_REQUIRES(transaction_lock_) {
    return std::exchange(slot_disable_started_, true);
  }

  std::optional<zx_status_t> SlotDisableStatusLocked() const __TA_REQUIRES(transaction_lock_) {
    return slot_disable_status_;
  }

  void AddSlotDisableWaiterLocked(fpromise::completer<void, zx_status_t> waiter)
      __TA_REQUIRES(transaction_lock_) {
    ZX_DEBUG_ASSERT(!slot_disable_status_.has_value());
    slot_disable_waiters_.push_back(std::move(waiter));
  }

  // Records the terminal Disable Slot status (preserving the first status recorded), signals
  // slot_disabled_, and drains any queued waiters so they can be completed outside
  // transaction_lock_.
  std::vector<fpromise::completer<void, zx_status_t>> CompleteSlotDisableLocked(zx_status_t status)
      __TA_REQUIRES(transaction_lock_) {
    if (!slot_disable_status_.has_value()) {
      slot_disable_status_ = status;
    }
    slot_disabled_.Signal();
    return std::exchange(slot_disable_waiters_, {});
  }

  static void CompleteSlotDisableWaiters(
      std::vector<fpromise::completer<void, zx_status_t>>& waiters, zx_status_t status) {
    for (auto& waiter : waiters) {
      if (status == ZX_OK) {
        waiter.complete_ok();
      } else {
        waiter.complete_error(status);
      }
    }
  }

  void CompleteSlotDisable(zx_status_t status) {
    std::vector<fpromise::completer<void, zx_status_t>> waiters;
    {
      fbl::AutoLock _(&transaction_lock_);
      waiters = CompleteSlotDisableLocked(status);
    }
    CompleteSlotDisableWaiters(waiters, status);
  }

  Endpoint& GetEndpoint() __TA_REQUIRES(transaction_lock_) { return tr_; }

  zx_status_t InitEndpoint(uint8_t ep_addr, EventRing* event_ring, fdf::MmioBuffer* mmio)
      __TA_REQUIRES(transaction_lock_);
  // idx should correspond to XhciEndpointIndex
  Endpoint& GetEndpoint(uint8_t idx) __TA_REQUIRES(transaction_lock_) {
    if (!rings_[idx]) {
      rings_[idx].emplace(hci_, device_id_, XhciEndpointIndexInverse(idx + 1));
    }
    return *rings_[idx];
  }

  Endpoint* TryGetEndpoint(uint8_t idx) __TA_REQUIRES(transaction_lock_) {
    return rings_[idx] ? &*rings_[idx] : nullptr;
  }

  std::unique_ptr<dma_buffer::PagedBuffer>& GetInputContext() __TA_REQUIRES(transaction_lock_) {
    return input_context_;
  }

  std::unique_ptr<dma_buffer::PagedBuffer>& GetDeviceContext() __TA_REQUIRES(transaction_lock_) {
    return device_context_;
  }

  zx_paddr_t GetDeviceContextPhysLocked() const __TA_REQUIRES(transaction_lock_) {
    return device_context_ ? device_context_->phys()[0] : 0;
  }

  TRBPromise AddressDeviceCommand(UsbXhci* hci, uint8_t slot_id, uint8_t port_id,
                                  std::optional<HubInfo> hub_info, uint16_t interrupter_target,
                                  CommandRing* command_ring, fdf::MmioBuffer* mmio, bool bsr);

  fbl::Mutex& transaction_lock() __TA_RETURN_CAPABILITY(transaction_lock_) {
    return transaction_lock_;
  }

  // Marks the device as disconnecting and tears down active endpoint transfer rings.
  // Preserves bus_registration_state_ so DeviceOffline() and UsbHciHubDeviceRemoved() on
  // ddk_interaction_dispatcher_ still know whether to call bus.RemoveDevice() after
  // DrainAndResetDeviceOnInterrupter() runs ResetHci().
  // Leaves device_context_ pinned until ~DeviceState() so concurrent
  // DisableSlotCommand(keep_alive) callers using
  // DcbaaClearPolicy::kContextPinned stay free of physical-address ABA across
  // ResetAllDevices().
  void ResetHci() {
    fbl::RefPtr<DeviceState> parent_hub;
    std::vector<fpromise::completer<void, zx_status_t>> waiters;
    {
      fbl::AutoLock l(&transaction_lock_);
      disconnecting_ = true;
      slot_disable_started_ = true;
      tr_.transfer_ring().DeinitIfActive();
      for (auto& ring : rings_) {
        if (ring.has_value()) {
          ring->transfer_ring().DeinitIfActive();
        }
      }
      if (hub_.has_value()) {
        // hub_state is the only HubInfo member with non-trivial destruction.
        parent_hub = std::move(hub_->hub_state);
        hub_.reset();
      }
      waiters = CompleteSlotDisableLocked(ZX_ERR_IO_NOT_PRESENT);
    }
    CompleteSlotDisableWaiters(waiters, ZX_ERR_IO_NOT_PRESENT);
    parent_hub.reset();
  }

  void CreateInspectNode(inspect::Node node, uint16_t vendor_id, uint16_t product_id);

  uint32_t device_id() const { return device_id_; }

  // Signaled when the Disable Slot command issued for this slot has completed.
  libsync::Completion slot_disabled_;

 private:
  zx_status_t InitializeSlotBuffer(const UsbXhci& hci, uint8_t slot_id, uint8_t port_id,
                                   const std::optional<HubInfo>& hub_info,
                                   uint16_t interrupter_target,
                                   std::unique_ptr<dma_buffer::PagedBuffer>* out);

  zx_status_t InitializeEndpointContext(const UsbXhci& hci, uint8_t slot_id, uint8_t port_id,
                                        std::optional<HubInfo>& hub_info,
                                        dma_buffer::PagedBuffer* slot_context_buffer)
      __TA_REQUIRES(transaction_lock_);
  zx_status_t InitializeOutputContextBuffer(UsbXhci& hci, uint8_t slot_id,
                                            std::unique_ptr<dma_buffer::PagedBuffer>* out)
      __TA_REQUIRES(transaction_lock_);

  enum class BusRegistrationState : uint8_t {
    kNotAdded,
    kAdded,
    kRemoved,
  };

  uint32_t device_id_;
  UsbXhci* const hci_;
  // Shared liveness flag cleared during UsbXhci teardown before DeviceState
  // entries and interrupters are dropped.
  const std::shared_ptr<const std::atomic<bool>> hci_alive_;
  uint8_t slot_ = 0;
  uint8_t port_ = 0;
  uint16_t interrupter_target_ = 0;
  fbl::Mutex transaction_lock_;
  std::optional<HubInfo> hub_ __TA_GUARDED(transaction_lock_);
  bool disconnecting_ __TA_GUARDED(transaction_lock_) = false;
  BusRegistrationState bus_registration_state_ __TA_GUARDED(transaction_lock_) =
      BusRegistrationState::kNotAdded;
  bool slot_disable_started_ __TA_GUARDED(transaction_lock_) = false;
  std::optional<zx_status_t> slot_disable_status_ __TA_GUARDED(transaction_lock_);
  std::vector<fpromise::completer<void, zx_status_t>> slot_disable_waiters_
      __TA_GUARDED(transaction_lock_);
  Endpoint tr_ __TA_GUARDED(transaction_lock_);
  std::optional<Endpoint> rings_[kMaxEndpoints] __TA_GUARDED(transaction_lock_);
  std::unique_ptr<dma_buffer::PagedBuffer> input_context_ __TA_GUARDED(transaction_lock_);
  std::unique_ptr<dma_buffer::PagedBuffer> device_context_ __TA_GUARDED(transaction_lock_);

  // Published inspect data
  inspect::Node inspect_node_;
  inspect::StringProperty vendor_id_;
  inspect::StringProperty product_id_;
};
}  // namespace usb_xhci

#endif  // SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_DEVICE_STATE_H_
