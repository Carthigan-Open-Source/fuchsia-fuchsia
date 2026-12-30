// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_ENDPOINT_H_
#define SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_ENDPOINT_H_

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>

#include <cstddef>
#include <utility>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/condition_variable.h>
#include <fbl/mutex.h>
#include <fbl/ref_ptr.h>

#include "src/devices/usb/drivers/xhci/xhci-context.h"
#include "src/devices/usb/drivers/xhci/xhci-transfer-ring.h"

namespace usb_xhci {

inline uint8_t XhciEndpointIndex(uint8_t ep_address) {
  uint8_t ep_num = ep_address & fuchsia_hardware_usb_descriptor::kEndpointNumberMask;
  if (ep_num == 0) {
    return 0;
  }

  uint8_t index = static_cast<uint8_t>(2 * ep_num);
  if ((ep_address & fuchsia_hardware_usb_descriptor::kEndpointDirectionMask) ==
      fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::EndpointDirection::kOut))
    index--;
  return index;
}

// Inverse of XhciEndpointIndex. In particular takes an XhciEndpointIndex and returns ep_address.
inline uint8_t XhciEndpointIndexInverse(uint8_t idx) {
  return ((idx + 1) / 2) |
         ((idx % 2) ? fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::EndpointDirection::kOut)
                    : fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::EndpointDirection::kIn));
}

class UsbXhci;
class DeviceState;

// Endpoints are 1:1 with TransferRing.
class Endpoint : public usb::EndpointServer {
 public:
  Endpoint(UsbXhci* hci, uint32_t device_id, uint8_t address);
  // DeInits the transfer ring.
  ~Endpoint();

  // Initializes the transfer ring.
  zx_status_t Init(EventRing* event_ring, fdf::MmioBuffer* mmio);

  [[nodiscard]] zx_status_t Connect(
      async_dispatcher_t* dispatcher,
      fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end,
      fbl::RefPtr<DeviceState> state = nullptr);

  // fuchsia_hardware_usb_new.Endpoint protocol implementation. RegisterVmos/UnregisterVmos are
  // defined by usb::EndpointServer.
  void set_ep_type(fuchsia_hardware_usb_descriptor::EndpointType ep_type) { ep_type_ = ep_type; }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    if (!ep_type_.has_value()) {
      if (ep_addr() == 0) {
        completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithControl({})));
        return;
      }
      completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
      return;
    }
    switch (*ep_type_) {
      case fuchsia_hardware_usb_descriptor::EndpointType::kControl:
        completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithControl({})));
        break;
      case fuchsia_hardware_usb_descriptor::EndpointType::kBulk:
        completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk(
            fuchsia_hardware_usb_endpoint::BulkEndpointInfo().supports_scatter_gather(true))));
        break;
      case fuchsia_hardware_usb_descriptor::EndpointType::kInterrupt:
        completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithInterrupt(
            fuchsia_hardware_usb_endpoint::InterruptEndpointInfo().supports_scatter_gather(true))));
        break;
      case fuchsia_hardware_usb_descriptor::EndpointType::kIsochronous:
        completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithIsochronous(
            fuchsia_hardware_usb_endpoint::IsochronousEndpointInfo()
                .lead_time(0)
                .supports_scatter_gather(true))));
        break;
      default:
        completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
        break;
    }
  }
  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override;
  void CancelAll(CancelAllCompleter::Sync& completer) override;

  TransferRing& transfer_ring() { return transfer_ring_; }

  // Enqueues |request| onto this endpoint's transfer ring (or completes it
  // synchronously with an error if queueing fails). |state| must be the
  // DeviceState owning this Endpoint (or its test-fixture DeviceState), must
  // stay alive across the call, and must not have transaction_lock() held.
  // Returns true if queued; callers are responsible for ringing the doorbell.
  bool QueueRequestOnState(DeviceState& state, usb::RequestVariant request);

  // RAII scope marking an out-of-lock transfer completion (cache flush /
  // RequestComplete) in flight on this endpoint. Production callers hold
  // DeviceState::transaction_lock_ across TRB dequeue and
  // BeginTransferCompletion() to order dequeue against
  // WaitForTransferCompletions(), then keep the scope alive through out-of-lock
  // completion callbacks. Callers must hold a DeviceState ref until destroyed.
  class ScopedTransferCompletion {
   public:
    ScopedTransferCompletion() = default;
    ~ScopedTransferCompletion() { Reset(); }
    ScopedTransferCompletion(ScopedTransferCompletion&& other) noexcept
        : ep_(std::exchange(other.ep_, nullptr)) {}
    ScopedTransferCompletion& operator=(ScopedTransferCompletion&& other) noexcept {
      if (this != &other) {
        Reset();
        ep_ = std::exchange(other.ep_, nullptr);
      }
      return *this;
    }
    ScopedTransferCompletion(const ScopedTransferCompletion&) = delete;
    ScopedTransferCompletion& operator=(const ScopedTransferCompletion&) = delete;

   private:
    friend class Endpoint;
    explicit ScopedTransferCompletion(Endpoint* ep) : ep_(ep) {}
    void Reset() {
      if (ep_ != nullptr) {
        ep_->EndTransferCompletion();
        ep_ = nullptr;
      }
    }
    Endpoint* ep_ = nullptr;
  };

  [[nodiscard]] ScopedTransferCompletion BeginTransferCompletion() __TA_EXCLUDES(completion_lock_) {
    fbl::AutoLock _(&completion_lock_);
    ++active_transfer_completions_;
    return ScopedTransferCompletion(this);
  }

  // Blocks until active out-of-lock transfer completions (already dequeued
  // under transaction_lock_) finish cache flushing and RequestComplete().
  // Callers must run on a thread/dispatcher allowed to block, hold a
  // DeviceState ref until it returns, and hold neither completion_lock_ nor any
  // lock acquired during completion (including DeviceState::transaction_lock_,
  // device_state_lock_, command_ring_.mutex_, binding_lock_, and
  // usb::EndpointServer::lock_). In-flight completion callbacks must not block
  // on the waiter's dispatcher.
  void WaitForTransferCompletions() __TA_EXCLUDES(completion_lock_) {
    fbl::AutoLock _(&completion_lock_);
    if (active_transfer_completions_ == 0) {
      return;
    }
    ++transfer_completion_waiters_;
    completion_waiter_added_.Broadcast();
    while (active_transfer_completions_ > 0) {
      completion_drained_.Wait(&completion_lock_);
    }
    --transfer_completion_waiters_;
  }

  // Visible for testing.
  void WaitForTransferCompletionWaiterForTesting(size_t min_waiters = 1)
      __TA_EXCLUDES(completion_lock_) {
    fbl::AutoLock _(&completion_lock_);
    while (transfer_completion_waiters_ < min_waiters) {
      completion_waiter_added_.Wait(&completion_lock_);
    }
  }
  size_t transfer_completion_waiters_for_testing() __TA_EXCLUDES(completion_lock_) {
    fbl::AutoLock _(&completion_lock_);
    return transfer_completion_waiters_;
  }

 private:
  void EndTransferCompletion() __TA_EXCLUDES(completion_lock_) {
    fbl::AutoLock _(&completion_lock_);
    ZX_DEBUG_ASSERT(active_transfer_completions_ > 0);
    if (--active_transfer_completions_ == 0 && transfer_completion_waiters_ > 0) {
      completion_drained_.Broadcast();
    }
  }

  // Returns the bound DeviceState if it is still installed at device_id_, or
  // nullptr otherwise.
  fbl::RefPtr<DeviceState> GetActiveBoundDeviceState() __TA_EXCLUDES(binding_lock_);

  // In addition to usb::EndpointServer::OnUnbound, cancels and disables the endpoint if its
  // transfer ring is still active.
  void OnUnbound(fidl::UnbindInfo info,
                 fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) override;

  struct IsochParams {
    uint32_t packet_count = 0;
    uint32_t tbc = 0;
    uint32_t tlbpc = 0;
  };

  struct UsbRequestState {
    // Max burst size (value of the max burst size register + 1, since it is zero-based)
    uint32_t burst_size = 0;

    // Max packet size
    uint32_t max_packet_size = 0;

    // Validated Isochronous TDPC, TBC, and TLBPC fields (xHCI 1.2 Section 4.11.2.3)
    IsochParams isoch_params;

    // First TRB in the transfer
    // This is owned by the transfer ring.
    TRB* first_trb = nullptr;

    // Value to set the cycle bit on the first TRB to
    bool first_cycle = false;

    // TransferRing transaction state
    TransferRing::State transaction;

    ContiguousTRBInfo info;

    // Transfer context
    std::unique_ptr<TRBContext> context;

    // The number of packets in the transfer
    size_t packet_count = 0;

    // Total length of the transfer
    uint32_t total_len = 0;

    // The setup TRB
    // This is owned by the transfer ring.
    TRB* setup;

    // The interrupter to use
    uint8_t interrupter = 0;

    // Pointer to the status TRB
    // This is owned by the transfer ring.
    TRB* status_trb_ptr = nullptr;

    // Cycle bit of the setup TRB during the allocation phase
    bool setup_cycle;
    // Last TRB in the transfer
    // This is owned by the transfer ring.
    TRB* last_trb;

    // Cached physical iterators populated during the allocation phase and reused in the data phase.
    std::vector<io_buffer::PhysIter> iters;
  };

  struct LockedQueue;

  // Helper functions for ControlRequestQueueLocked
  zx_status_t ControlRequestAllocationPhase(UsbRequestState* state, const usb_setup_t& setup);
  void ControlRequestStatusPhase(UsbRequestState* state, const usb_setup_t& setup);
  void ControlRequestDataPhase(UsbRequestState* state, const usb_setup_t& setup);
  void ControlRequestSetupPhase(UsbRequestState* state, const usb_setup_t& setup);
  zx_status_t ControlRequestAssignContext(UsbRequestState* state, const usb_setup_t& setup);
  void ControlRequestCommit(UsbRequestState* state);

  // Helper functions for NormalRequestQueueLocked
  static zx::result<IsochParams> ComputeIsochParams(size_t total_len, uint32_t max_packet_size,
                                                    uint32_t burst_size, bool is_superspeed);
  zx_status_t WaitForIsochronousReady(uint64_t target_frame);
  zx_status_t StartNormalTransaction(UsbRequestState* state, size_t req_len,
                                     uint8_t interrupter_target);
  zx_status_t AssignNormalContext(UsbRequestState* state);
  void ContinueNormalTransaction(UsbRequestState* state, std::optional<uint64_t> frame_id);
  void CommitNormalTransaction(UsbRequestState* state);

  UsbXhci* const hci_;
  uint32_t device_id_;
  TransferRing transfer_ring_;
  std::optional<fuchsia_hardware_usb_descriptor::EndpointType> ep_type_;
  fbl::Mutex binding_lock_;
  std::vector<fbl::RefPtr<DeviceState>> binding_refs_ __TA_GUARDED(binding_lock_);
  // Leaf lock ordered after DeviceState::transaction_lock_; never hold across
  // callbacks or other lock acquisitions.
  fbl::Mutex completion_lock_;
  fbl::ConditionVariable completion_drained_;
  fbl::ConditionVariable completion_waiter_added_;
  size_t active_transfer_completions_ __TA_GUARDED(completion_lock_) = 0;
  size_t transfer_completion_waiters_ __TA_GUARDED(completion_lock_) = 0;
};

}  // namespace usb_xhci

#endif  // SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_ENDPOINT_H_
