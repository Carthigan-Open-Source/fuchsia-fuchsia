// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_TRANSFER_RING_H_
#define SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_TRANSFER_RING_H_

#include <lib/dma-buffer/buffer.h>
#include <lib/stdcompat/span.h>
#include <lib/zx/result.h>

#include <atomic>
#include <map>
#include <memory>

#include <fbl/intrusive_double_list.h>

#include "src/devices/usb/drivers/xhci/xhci-context.h"
#include "src/devices/usb/drivers/xhci/xhci-event-ring.h"

namespace usb_xhci {

class UsbXhci;

struct ContiguousTRBInfo {
  cpp20::span<TRB> nop;   // Optional page of NOPs
  cpp20::span<TRB> trbs;  // Contiguous TRBs
  cpp20::span<TRB> first() {
    if (!nop.empty()) {
      return nop;
    }
    return trbs;
  }
};

// Used for queueing transfers to the XHCI controller
class TransferRing {
 public:
  struct State {
    TRB* trbs;
    // Producer Cycle state
    bool pcs;
  };
  TransferRing() : trb_context_allocator_(-1, true) {}
  bool IsIsochronous() { return isochronous_; }
  void SetIsochronous() { isochronous_ = true; }
  // Monotonic counter incremented on dequeue_trb_ updates via
  // SetDequeueTrbLocked(); CompleteCancelToSnapshot() leaves it unchanged and
  // orders overlapping cancels with last_cancel_dequeue_seq_ (do not mix with
  // AdvanceDequeueIfUnchanged() on the same ring). Prefer
  // PeekEnqueueSnapshot() when reading enqueue CRCR and dequeue_generation
  // together under a single mutex_ acquisition; endpoint-ring callers must
  // also hold DeviceState::transaction_lock().
  uint64_t dequeue_generation() {
    fbl::AutoLock l(&mutex_);
    return dequeue_generation_;
  }
  bool HasPendingTRBsForTesting() {
    fbl::AutoLock l(&mutex_);
    return !pending_trbs_.is_empty();
  }
  bool IsDequeueAtEnqueueForTesting() {
    fbl::AutoLock l(&mutex_);
    return trbs_ != nullptr && dequeue_trb_ == trbs_;
  }
  TRB* dequeue_trb_for_testing() {
    fbl::AutoLock l(&mutex_);
    return dequeue_trb_;
  }
  bool resynchronize() const { return resynchronize_.load(std::memory_order_acquire); }
  // Callers of set_resynchronize() and TakeResynchronize() must hold
  // DeviceState::transaction_lock() for atomicity with CompleteTRB() and
  // TakePendingTRBsUntil(). Writes serialize under mutex_ with Init(),
  // DeinitLocked(), TakePendingTRBs(), and CompleteCancelToSnapshot(); the
  // fast-path acquire load avoids locking mutex_ when resynchronize_ is false.
  void set_resynchronize(bool resynchronize) {
    fbl::AutoLock l(&mutex_);
    resynchronize_.store(resynchronize, std::memory_order_release);
  }
  [[nodiscard]] bool TakeResynchronize() {
    if (!resynchronize_.load(std::memory_order_acquire)) {
      return false;
    }
    fbl::AutoLock l(&mutex_);
    return resynchronize_.exchange(false, std::memory_order_acq_rel);
  }
  zx_status_t AddTRB(const TRB& trb, std::unique_ptr<TRBContext> context);

  // Assign a TRBContext to trb, and record that first_trb is the first TRB in the TD. trb should be
  // the last TRB in the TD. setup_trb is only used for control transfers. Transfers ownership of
  // |context| only on ZX_OK; leaves |context| intact on error.
  [[nodiscard]] zx_status_t AssignContext(TRB* trb, std::unique_ptr<TRBContext>& context,
                                          TRB* first_trb, TRB* setup_trb = nullptr);

  // Handles a short packet. This will walk the TRBs corresponding to the next pending TD. If it
  // finds short_trb it will set short_transfer_len to the total transfer length which is equal to
  // the length up each TRB up to and include short_trb minus short_length. Note that short_length
  // is the residual number of bytes not transferred, as provided by a transfer event length field.
  // last_trb is set to the TRB which corresponds to the TRBContext which was modified (i.e. the
  // last TRB in the TD). Returns ZX_ERR_IO if the TRB is misaligned, or if short_trb isn't found.
  zx_status_t HandleShortPacket(TRB* short_trb, size_t short_length, TRB** last_trb);

  // Allocates a TRB but does not configure it.
  // It is the caller's responsibility to fully configure the returned TRB.
  // The caller may optionally rollback a transaction by calling Restore
  // The Cycle bit will be passed via the status field of the TRB.
  // The caller should store the Cycle bit locally and zero the status field
  // prior to doing anything else with the TRB.
  zx_status_t AllocateTRB(TRB** trb, State* state);

  // Allocates physically contiguous TRBs.
  // count is the number of TRBs to allocate (not the number of bytes)
  // NOP TRBs will be allocated with interrupt on complete set to 0 in order to pad the allocation
  // if not enough contiguous TRBs are available on the current page. If a contiguous allocation is
  // possible without the Transfer Ring spanning a page boundary, nullptr will be returned in the
  // nop field of the returned ContiguousTRBInfo. The pointer to the NOP TRBs will be returned in
  // the nop field of the returned ContiguousTRBInfo. The caller is responsible for setting the
  // Cycle bit to the correct value during the transaction commit stage. The pointer to the
  // contiguous TRB range will be returned in the trb field of the returned ContiguousTRBInfo.
  zx::result<ContiguousTRBInfo> AllocateContiguous(size_t count);
  State SaveState();
  void set_stall(bool stalled) {
    fbl::AutoLock l(&mutex_);
    stalled_ = stalled;
  }
  bool stalled() {
    fbl::AutoLock l(&mutex_);
    return stalled_;
  }
  State SaveStateLocked() __TA_REQUIRES(mutex_);
  void CommitLocked() __TA_REQUIRES(mutex_);
  // Commits the current page.
  void Commit();
  // Commits a multi-TRB transaction
  void CommitTransaction(const State& start);
  void Restore(const State& state);
  void RestoreLocked(const State& state) __TA_REQUIRES(mutex_);
  zx_status_t Init(size_t page_size, const zx::bti& bti, EventRing* ring, bool is_32bit,
                   fdf::MmioBuffer* mmio, UsbXhci* hci);
  // Detaches the non-owning EventRing pointer so any later deinit never calls
  // RemovePressure() after ~UsbXhci() destroys interrupters_. Call only during
  // teardown once no further transfers run.
  void DetachEventRing();
  zx_status_t DeinitIfActive();
  // If active, appends all underlying ring segment buffers to |out| (when
  // non-null) before deinitializing so callers can quarantine DMA memory
  // instead of unpinning it immediately.
  void TakeBuffersAndDeinitIfActive(
      fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>>* out);
  zx_status_t Deinit();
  bool active() {
    fbl::AutoLock l(&mutex_);
    return trbs_;
  }
  uint64_t token() {
    fbl::AutoLock l(&mutex_);
    return token_;
  }
  // Only called during initialization when no other threads are running.
  // Would be pointless to hold the mutex here.
  CRCR phys(uint8_t cap_length);
  // Retrieves command ring control register value of the next TRB that would be returned
  // by AllocateTRB (expanding the ring if fewer than two slots remain after
  // the enqueue pointer).
  zx::result<CRCR> PeekCommandRingControlRegister(uint8_t cap_length);
  // Retrieves the current enqueue pointer and PCS without mutating or expanding
  // the ring. Returns ZX_ERR_BAD_STATE when the ring is inactive, unmapped,
  // misaligned, or parked on a Link TRB.
  zx::result<CRCR> PeekEnqueueCommandRingControlRegister(uint8_t cap_length) {
    fbl::AutoLock l(&mutex_);
    return PeekEnqueueCommandRingControlRegisterLocked(cap_length);
  }
  // Advances dequeue_trb_ to dequeue_phys when the ring is active,
  // dequeue_generation_ still equals expected_generation, and dequeue_phys
  // is non-zero and maps to a 16-byte-aligned non-Link TRB different from
  // dequeue_trb_. Caller must pass a snapshot captured and applied under
  // DeviceState::transaction_lock() after draining pending TRBs. Do not mix
  // with CompleteCancelToSnapshot() on the same ring.
  void AdvanceDequeueIfUnchanged(uint64_t expected_generation, zx_paddr_t dequeue_phys);
  // Non-mutating enqueue snapshot captured before SetTRDequeuePointer so
  // completion drains only the canceled prefix and advances dequeue_trb_
  // without rewinding past completions or corrupting a re-initialized ring.
  struct EnqueueSnapshot {
    CRCR crcr{};
    uint64_t ring_token = 0;
    uint64_t dequeue_generation = 0;
    uint64_t last_pending_seq = 0;
  };
  // Retrieves current enqueue pointer, PCS, ring token, dequeue generation,
  // and latest pending sequence (0 when pending_trbs_ is empty or holds only
  // prior-token entries) under a single mutex_ acquisition without mutating or
  // expanding the ring. Endpoint-ring callers must hold
  // DeviceState::transaction_lock() so snapshots cannot split a TD between
  // AllocateTRB() and AssignContext(). Returns ZX_ERR_BAD_STATE when the ring
  // is inactive, unmapped, misaligned, or parked on a Link TRB.
  zx::result<EnqueueSnapshot> PeekEnqueueSnapshot(uint8_t cap_length) {
    fbl::AutoLock l(&mutex_);
    zx::result<CRCR> cr = PeekEnqueueCommandRingControlRegisterLocked(cap_length);
    if (cr.is_error()) {
      return cr.take_error();
    }
    return zx::ok(EnqueueSnapshot{
        .crcr = cr.value(),
        .ring_token = token_,
        .dequeue_generation = dequeue_generation_,
        .last_pending_seq = (!pending_trbs_.is_empty() && pending_trbs_.back().token == token_)
                                ? pending_trbs_.back().pending_seq
                                : 0,
    });
  }
  // Retires pending TRBs up to |snapshot| (must originate from this ring;
  // callers must destroy returned TRBContexts before ~TransferRing() and hold
  // DeviceState::transaction_lock() on endpoint rings):
  // - |snapshot.ring_token| > token_: returns empty without touching state.
  // - |snapshot.ring_token| < token_: drains orphaned leading entries with
  //   token <= |snapshot.ring_token| and pending_seq <= last_pending_seq
  //   without touching resynchronize_ or dequeue_trb_.
  // - |snapshot.ring_token| == token_:
  //   - Drains leading entries with pending_seq <= last_pending_seq.
  //   - Advances dequeue_trb_ only when |advance_dequeue| is true (no default),
  //     the ring is active, dequeue_generation matches, last_pending_seq
  //     exceeds last_cancel_dequeue_seq_ (last_pending_seq == 0 never advances
  //     because last_cancel_dequeue_seq_ starts at 0; snapshot before draining
  //     pending_trbs_), and PTR() is non-zero and maps to a non-Link in-ring
  //     TRB different from dequeue_trb_.
  //   - Caller precondition for |advance_dequeue| == true: endpoint is stopped
  //     or halted at |snapshot.crcr|, or hardware dequeue will be updated to
  //     |snapshot.crcr| before new TRBs execute.
  //   - Skips SetDequeueTrbLocked() so dequeue_generation_ stays unchanged and
  //     overlapping FIFO cancels advance monotonically via
  //     last_cancel_dequeue_seq_ (do not mix with AdvanceDequeueIfUnchanged()
  //     on the same ring).
  //   - Clears resynchronize_ only when dequeue_trb_ advances (relying on the
  //     stopped/halted precondition above, so a running ring strictly past
  //     |snapshot.crcr| after a MissedServiceError does not lose it) or when
  //     retiring entries empties pending_trbs_ (matching TakePendingTRBs()).
  [[nodiscard]] fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> CompleteCancelToSnapshot(
      const EnqueueSnapshot& snapshot, bool advance_dequeue) {
    fbl::AutoLock l(&mutex_);
    fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> trbs;
    if (snapshot.ring_token > token_) {
      return trbs;
    }
    // Drain leading entries up to the snapshot (only superseded tokens when
    // snapshot.ring_token < token_).
    while (!pending_trbs_.is_empty() && pending_trbs_.front().token <= snapshot.ring_token &&
           pending_trbs_.front().pending_seq <= snapshot.last_pending_seq) {
      trbs.push_back(pending_trbs_.pop_front());
    }
    if (token_ != snapshot.ring_token) {
      return trbs;
    }
    bool dequeue_advanced = false;
    const zx_paddr_t target_phys = snapshot.crcr.PTR();
    if (advance_dequeue && trbs_ != nullptr && dequeue_generation_ == snapshot.dequeue_generation &&
        snapshot.last_pending_seq > last_cancel_dequeue_seq_ && target_phys != 0) {
      // Subsequent ring expansion can turn target_phys into a Link TRB;
      // leave dequeue_trb_ unchanged rather than pointing at a Link TRB.
      if (TRB* virt = PhysToVirtLocked(target_phys);
          virt != nullptr && virt != dequeue_trb_ &&
          Control::FromTRB(virt).Type() != Control::Link) {
        // Skip SetDequeueTrbLocked() so overlapping FIFO snapshots from one
        // generation advance monotonically via last_cancel_dequeue_seq_.
        dequeue_trb_ = virt;
        last_cancel_dequeue_seq_ = snapshot.last_pending_seq;
        dequeue_advanced = true;
      }
    }
    if (dequeue_advanced || (!trbs.is_empty() && pending_trbs_.is_empty())) {
      resynchronize_.store(false, std::memory_order_release);
    }
    return trbs;
  }
  zx_paddr_t VirtToPhys(TRB* trb);
  zx_paddr_t VirtToPhysLocked(TRB* trb) __TA_REQUIRES(mutex_);
  TRB* PhysToVirt(zx_paddr_t paddr);
  TRB* PhysToVirtLocked(zx_paddr_t paddr) __TA_REQUIRES(mutex_);
  zx_status_t CompleteTRB(TRB* trb, std::unique_ptr<TRBContext>* context);
  // Pops only when |trb| is non-null and matches |pending_trbs_.front().trb|;
  // leaves the ring unchanged (including |dequeue_trb_|) on mismatch, error,
  // or a drained ring.
  // Precondition: caller enqueues single-TRB commands via AddTRB() (no
  // |setup_trb| or multi-TRB |first_trb| range checks are performed):
  // - ZX_ERR_INVALID_ARGS if |context| is null.
  // - ZX_ERR_CANCELED if |pending_trbs_| is empty.
  // - ZX_OK if |trb| is non-null and matches |pending_trbs_.front().trb|.
  // - ZX_ERR_BAD_STATE if |trb| matches a non-head entry in |pending_trbs_|
  //   (out-of-order completion).
  // - ZX_ERR_IO otherwise (null, unmapped, or stale/not-pending |trb|).
  [[nodiscard]] zx_status_t CompleteCommandTRB(TRB* trb, std::unique_ptr<TRBContext>* context);
  // Drains pending TRB contexts and clears resynchronize_. When
  // |advance_dequeue| is true (only safe when hardware dequeue is stopped or
  // halted and will be updated before new TRBs execute, or the ring is torn
  // down), advances dequeue_trb_ to the current enqueue pointer so later
  // allocations do not treat drained slots as occupied. Defaults to false,
  // preserving dequeue_trb_ for running rings and pre-SetTRDequeuePointer
  // drains.
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TakePendingTRBs(bool advance_dequeue = false);
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TakePendingTRBsUntil(TRB* end);

  // Allocates a TRBContext stamped with token_, or returns nullptr on slab
  // allocation failure.
  std::unique_ptr<TRBContext> AllocateContext() {
    fbl::AutoLock _(&mutex_);
    if (fail_allocate_context_for_testing_) {
      return nullptr;
    }
    auto ctx = trb_context_allocator_.New();
    if (ctx) {
      ctx->token = token_;
    }
    return ctx;
  }

  void SetFailAllocateContextForTesting(bool fail) {
    fbl::AutoLock _(&mutex_);
    fail_allocate_context_for_testing_ = fail;
  }

  TRBPromise AddressDeviceCommand(uint8_t slot_id, uint8_t port_id, std::optional<HubInfo> hub_info,
                                  bool bsr);

 private:
  void DeinitLocked(fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>>* out =
                        nullptr) __TA_REQUIRES(mutex_);
  bool AvailableSlots(size_t count) __TA_REQUIRES(mutex_);
  zx_status_t AllocInternal(Control control) __TA_REQUIRES(mutex_);
  // Allocates and initializes a buffer (transfer ring segment)
  // and increases the size of the ERST if necessary.
  // Each buffer can fit 1 page of TRBs
  // The dma_buffer::Buffer is owned by this TransferRing.
  zx_status_t AllocBuffer(dma_buffer::ContiguousBuffer** out) __TA_REQUIRES(mutex_);
  // Advances the enqueue pointer after a new element has been added to the transfer ring
  void AdvancePointer() __TA_REQUIRES(mutex_) { trbs_ = AdvancePointerHelper(nullptr); }
  // Advances the pointer `trb` to the next valid trb in the ring. Should not change state
  // of ring. Used only for iterating.
  void AdvancePointer(TRB*& trb) __TA_REQUIRES(mutex_) { trb = AdvancePointerHelper(trb); }
  // Helper to advance a pointer. Should not be directly used. Use a variant of AdvancePointer
  // instead.
  // Returns next TRB. Return value must be used!
  // If trb is not nullptr, only advances trb, but makes no changes to the ring.
  // If trb is nullptr, advances trbs_ and makes changes to the ring.
  TRB* AdvancePointerHelper(TRB* trb) __TA_REQUIRES(mutex_);
  // Checks if TRB is in range, start and end inclusive.
  bool IsTRBInRange(TRB* trb, TRB* start, TRB* end) __TA_REQUIRES(mutex_);
  zx::result<CRCR> PeekEnqueueCommandRingControlRegisterLocked(uint8_t cap_length)
      __TA_REQUIRES(mutex_);
  void SetDequeueTrbLocked(TRB* trb) __TA_REQUIRES(mutex_) {
    dequeue_trb_ = trb;
    ++dequeue_generation_;
  }
  fbl::Mutex mutex_;
  uint64_t token_ __TA_GUARDED(mutex_) = 0;
  // Monotonic across Init()/Deinit(); kept unreset so orphan drains stay
  // ordered and never collide with prior sequences.
  uint64_t next_pending_seq_ __TA_GUARDED(mutex_) = 0;
  AllocatorType trb_context_allocator_ __TA_GUARDED(mutex_);
  // Declare after trb_context_allocator_ so ~TransferRing() destroys queued
  // TRBContext nodes before tearing down their backing slab allocator.
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending_trbs_ __TA_GUARDED(mutex_);
  fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>> buffers_
      __TA_GUARDED(mutex_);
  std::map<zx_vaddr_t, dma_buffer::ContiguousBuffer*> virt_to_buffer_ __TA_GUARDED(mutex_);
  std::map<zx_paddr_t, dma_buffer::ContiguousBuffer*> phys_to_buffer_ __TA_GUARDED(mutex_);
  // Start of TRBs from perspective of enqueue pointer.
  // This pointer is incremented along with the enqueue pointer.
  TRB* trbs_ __TA_GUARDED(mutex_) = nullptr;
  zx_paddr_t trb_start_phys_ = 0;
  // Producer cycle bit (section 4.9.2)
  bool pcs_ __TA_GUARDED(mutex_) = true;
  TRB* dequeue_trb_ __TA_GUARDED(mutex_) = nullptr;
  uint64_t dequeue_generation_ __TA_GUARDED(mutex_) = 0;
  // High-water mark of last_pending_seq used to advance dequeue_trb_; kept
  // unreset alongside next_pending_seq_ across Init()/Deinit().
  uint64_t last_cancel_dequeue_seq_ __TA_GUARDED(mutex_) = 0;
  // Capacity (number of TRBs, including link TRBs in ring)
  size_t capacity_ __TA_GUARDED(mutex_) = 0;
  size_t page_size_ __TA_GUARDED(mutex_);
  const zx::bti* bti_ __TA_GUARDED(mutex_);
  EventRing* ring_ __TA_GUARDED(mutex_) = nullptr;
  bool is_32_bit_ __TA_GUARDED(mutex_);
  fdf::MmioBuffer* mmio_ __TA_GUARDED(mutex_);
  // Whether or not this transfer ring is stalled.
  // When a transfer ring is stalled, TRBs added to it
  // will not be processed by the controller until a ResetEndpoint
  // command TRB is placed on the command ring and the command ring doorbell is rang.
  bool stalled_ __TA_GUARDED(mutex_) = false;
  // Not guarded by a mutex since this is synchronized by the event ring.
  bool isochronous_ = false;
  // Tracks MissedServiceError resynchronization per transfer ring. All writes
  // happen under mutex_; atomic for the lock-free fast path in
  // TakeResynchronize().
  std::atomic<bool> resynchronize_{false};
  // Fault-injection flag kept inline so AllocateContext() stays inline.
  bool fail_allocate_context_for_testing_ __TA_GUARDED(mutex_) = false;
  const UsbXhci* hci_;
};

// The singleton xHCI command ring
class CommandRing : public TransferRing {
 public:
  zx_status_t Init(size_t page_size, zx::bti* bti, EventRing* ring, bool is_32bit,
                   fdf::MmioBuffer* mmio, UsbXhci* hci) {
    return TransferRing::Init(page_size, *bti, ring, is_32bit, mmio, hci);
  }
  // Generates a NOP command
  TRB Nop() {
    TRB retval;
    Control::Get().FromValue(0).set_Type(Control::NopCommand).ToTrb(&retval);
    return retval;
  }
};
}  // namespace usb_xhci

#endif  // SRC_DEVICES_USB_DRIVERS_XHCI_XHCI_TRANSFER_RING_H_
