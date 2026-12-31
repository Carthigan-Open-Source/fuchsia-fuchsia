// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/xhci-event-ring.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/executor.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/fpromise/promise.h>
#include <lib/zx/clock.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <limits>
#include <optional>
#include <utility>

#include <fbl/ref_ptr.h>

#include "src/devices/usb/drivers/xhci/usb-xhci.h"
#include "src/devices/usb/drivers/xhci/xhci-enumeration.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_xhci {

// The minimum required number of event ring segment table entries.
static constexpr uint16_t kMinERSTEntries = 16;

// The target number of TRBs we would like to have in our event ring, available
// to the HC, at startup.
static constexpr size_t kTargetEventRingTRBs = 2048;

// Per Intel xHCI 1.2 Specification Section 4.9.4 (Event Ring Management) and Section 5.5.2.3.3
// (Event Ring Dequeue Pointer Register,
// https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf),
// software should process as many Event TRBs as practical before writing ERDP to amortize MMIO
// overhead, while bounding un-relinquished entries so the Event Ring does not fill up.
static constexpr size_t kUpdateERDPAfterTRBs = 128;

namespace {

bool IsPortPollable(const PortState& port_state) {
  return !port_state.is_connected && !port_state.link_active &&
         !port_state.wait_for_port_status_change_;
}

std::optional<size_t> GetControlTransferMaxLength(const usb::RequestVariant& req_var) {
  if (std::holds_alternative<Request>(req_var)) {
    if (const usb_request_t* req = std::get<Request>(req_var).request()) {
      return req->setup.w_length;
    }
    return std::nullopt;
  }
  const auto& info = std::get<usb::FidlRequest>(req_var)->information();
  if (info.has_value()) {
    const auto& control = info->control();
    if (control.has_value()) {
      const auto& setup = control->setup();
      if (setup.has_value()) {
        return setup->w_length();
      }
    }
  }
  return std::nullopt;
}

}  // namespace

zx_status_t EventRingSegmentTable::Init(size_t page_size, const zx::bti& bti, bool is_32bit,
                                        uint32_t erst_max, ERSTSZ erst_size,
                                        const dma_buffer::BufferFactory& factory,
                                        fdf::MmioBuffer* mmio) {
  erst_size_ = erst_size;
  bti_ = &bti;
  page_size_ = page_size;
  is_32bit_ = is_32bit;
  mmio_.emplace(mmio->View(0));
  zx_status_t status =
      factory.CreatePaged(bti, page_size_, dma_buffer::CacheOptions::kDisabled, &erst_);
  if (status != ZX_OK) {
    return status;
  }
  if (is_32bit && (erst_->phys()[0] >= UINT32_MAX)) {
    return ZX_ERR_NO_MEMORY;
  }

  count_ = page_size / sizeof(ERSTEntry);
  if (count_ > erst_max) {
    count_ = erst_max;
  }
  entries_ = static_cast<ERSTEntry*>(erst_->virt());
  return ZX_OK;
}

zx_status_t EventRingSegmentTable::AddSegment(zx_paddr_t paddr) {
  if (offset_ >= count_) {
    if (offset_ > count_) {
      return ZX_ERR_BAD_STATE;
    }
    return ZX_ERR_NO_MEMORY;
  }
  ERSTEntry entry;
  entry.address_low = static_cast<uint32_t>(paddr & UINT32_MAX);
  entry.address_high = static_cast<uint32_t>(paddr >> 32);
  entry.size = static_cast<uint16_t>(page_size_ / kMinERSTEntries);
  entries_[offset_] = entry;
  DataMemoryBarrier();
  offset_++;
  erst_size_.set_TableSize(offset_).WriteTo(&mmio_.value());
  erst_pressure_++;
  return ZX_OK;
}

zx_status_t EventRing::Init(size_t page_size, const zx::bti& bti, fdf::MmioBuffer* buffer,
                            bool is_32bit, uint32_t erst_max, ERSTSZ erst_size, ERDP erdp_reg,
                            IMAN iman_reg, uint8_t cap_length, HCSPARAMS1 hcs_params_1,
                            CommandRing* command_ring, DoorbellOffset doorbell_offset, UsbXhci* hci,
                            HCCPARAMS1 hcc_params_1, uint64_t* dcbaa, uint16_t interrupter,
                            inspect::Node* interrupter_node) {
  fbl::AutoLock l(&segment_mutex_);
  erdp_reg_ = erdp_reg;
  hcs_params_1_ = hcs_params_1;
  mmio_ = buffer;
  bti_ = &bti;
  page_size_ = page_size;
  is_32bit_ = is_32bit;
  mmio_ = buffer;
  iman_reg_ = iman_reg;
  cap_length_ = cap_length;
  command_ring_ = command_ring;
  doorbell_offset_ = doorbell_offset;
  hci_ = hci;
  hcc_params_1_ = hcc_params_1;
  dcbaa_ = dcbaa;
  interrupter_ = interrupter;

  if (interrupter_node != nullptr) {
    total_event_trbs_ = interrupter_node->CreateUint("Total Event TRBs", 0);
    max_single_irq_event_trbs_ = interrupter_node->CreateUint("Max single IRQ event TRBs", 0);
    avoid_yield_loops_ = interrupter_node->CreateUint("Avoid yield loops", 0);
    events_ = interrupter_node->CreateChild("Events");
  }

  zx_status_t status =
      segments_.Init(page_size, bti, is_32bit, erst_max, erst_size, hci->buffer_factory(), mmio_);
  if (status != ZX_OK) {
    return status;
  }

  // Attempt to grow our event ring to the desired size.
  do {
    status = AddSegment(true);
    if (status != ZX_OK) {
      fdf::warn(
          "Event ring failed to add a segment during initialization. "
          "The EventRing currently has space for %zu TRBs (status %d)",
          segments_.TrbCount(), status);

      if (segments_.TrbCount() == 0) {
        return status;
      }
      break;
    }
  } while (segments_.CanGrow() && (segments_.TrbCount() < kTargetEventRingTRBs));

  return ZX_OK;
}

void EventRing::RemovePressure() {
  fbl::AutoLock l(&segment_mutex_);
  segments_.RemovePressure();
}

size_t EventRing::GetPressure() {
  fbl::AutoLock l(&segment_mutex_);
  return segments_.Pressure();
}

zx_status_t EventRing::AddSegmentIfNone() {
  if (!erdp_phys_) {
    return AddSegment();
  }
  return ZX_OK;
}

zx_status_t EventRing::AddSegment(bool initialization) {
  if (segments_.Pressure() < segments_.SegmentCount()) {
    segments_.AddPressure();
    return ZX_OK;
  }
  std::unique_ptr<dma_buffer::ContiguousBuffer> buffer;
  {
    std::unique_ptr<dma_buffer::ContiguousBuffer> buffer_tmp;
    zx_status_t status = hci_->buffer_factory().CreateContiguous(
        *bti_, page_size_,
        static_cast<uint32_t>(page_size_ == zx_system_get_page_size() ? 0 : page_size_ >> 12),
        dma_buffer::CacheOptions::kEnabled, &buffer_tmp);
    if (status != ZX_OK) {
      return status;
    }
    buffer = std::move(buffer_tmp);
  }
  if (is_32bit_ && (buffer->phys() >= UINT32_MAX)) {
    return ZX_ERR_NO_MEMORY;
  }
  if (!hci_->HasCoherentState()) {
    zx_cache_flush(buffer->virt(), page_size_, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  }
  zx_status_t status = segments_.AddSegment(buffer->phys());
  if (status != ZX_OK) {
    return status;
  }
  bool needs_iterator = false;
  if (!erdp_phys_) {
    erdp_phys_ = buffer->phys();
    erdp_virt_ = static_cast<TRB*>(buffer->virt());
    needs_iterator = true;
  }
  // Segments added to event ring on initialization (before event ring is used) are not considered
  // "new segments"
  buffers_.push_back(std::make_unique<SegmentBuf>(std::move(buffer), !initialization));
  if (needs_iterator) {
    buffers_it_ = buffers_.begin();
  }
  return ZX_OK;
}

zx_status_t EventRing::ClearPortChangeBits(uint8_t port_id, const PORTSC& sc) {
  ZX_DEBUG_ASSERT(sc.reg_value() != UINT32_MAX);
  if (sc.OCC()) {
    bool overcurrent = sc.OCA();
    PORTSC::Get(cap_length_, port_id)
        .FromValue(0)
        .set_CCS(sc.CCS())
        .set_PortSpeed(sc.PortSpeed())
        .set_PIC(sc.PIC())
        .set_PLS(sc.PLS())
        .set_PP(sc.PP())
        .set_OCC(1)
        .WriteTo(mmio_);
    if (overcurrent) {
      fdf::error("Port {} has overcurrent active.", static_cast<int>(port_id));
    } else {
      fdf::error("Overcurrent event on port {} cleared.", static_cast<int>(port_id));
    }
  }
  if (sc.CSC()) {
    // Connect status change
    fbl::AutoLock l(&hci_->port_state_mutex());
    hci_->GetPortState(port_id).retry = false;
  }
  // Per Intel xHCI 1.2 §§4.19.2 and 5.4.8 (Table 5-27), Port Status Change
  // Event Generation (PSCEG) is the logical OR of all PORTSC change bits (CSC,
  // PEC, WRC, OCC, PRC, PLC, CEC), and the xHC emits a Port Status Change
  // Event TRB only on a 0-to-1 transition of PSCEG. Clear PLC and CEC even
  // when CSC is 0 so an uncleared bit cannot leave PSCEG latched.
  if (sc.CSC() || sc.PLC() || sc.CEC()) {
    PORTSC::Get(cap_length_, port_id)
        .FromValue(0)
        .set_CCS(sc.CCS())
        .set_CEC(sc.CEC())
        .set_PLC(sc.PLC())
        .set_PortSpeed(sc.PortSpeed())
        .set_PIC(sc.PIC())
        .set_PLS(sc.PLS())
        .set_PP(sc.PP())
        .set_CSC(sc.CSC())
        .WriteTo(mmio_);
    if (sc.CEC()) {
      fdf::warn("Port {} config error change cleared.", static_cast<int>(port_id));
    }
  }
  if (sc.PEC()) {
    return ZX_ERR_BAD_STATE;
  }
  if (sc.PRC() || sc.WRC()) {
    PORTSC::Get(cap_length_, port_id)
        .FromValue(0)
        .set_CCS(sc.CCS())
        .set_PortSpeed(sc.PortSpeed())
        .set_PIC(sc.PIC())
        .set_PLS(sc.PLS())
        .set_PP(sc.PP())
        .set_PRC(sc.PRC())
        .set_WRC(sc.WRC())
        .WriteTo(mmio_);
  }
  return ZX_OK;
}

void EventRing::DisconnectPort(uint8_t port_id) {
  // Clear slot_id here rather than relying on DeviceOffline() to do it, so it
  // cannot go stale. DeviceOffline() disables the slot, and for a hub every
  // slot below it, before removing those devices from the bus.
  uint8_t slot_id = 0;
  {
    fbl::AutoLock l(&hci_->port_state_mutex());
    PortState& port_state = hci_->GetPortState(port_id);
    port_state.retry = false;
    port_state.link_active = false;
    port_state.is_connected = false;
    port_state.is_USB3 = false;
    slot_id = std::exchange(port_state.slot_id, 0);
  }
  if (slot_id) {
    ScheduleTask(hci_->DeviceOffline(slot_id));
  }
}

fpromise::promise<void, zx_status_t> EventRing::HandlePortStatusChangeEvent(uint8_t port_id) {
  auto sc = PORTSC::Get(cap_length_, port_id).ReadFrom(mmio_);
  if (sc.reg_value() == UINT32_MAX) {
    if (hci_->Running()) {
      fdf::warn("PORTSC read 0xFFFFFFFF during port status change (port {}); shutting down",
                port_id);
      hci_->Shutdown(ZX_ERR_IO_NOT_PRESENT);
    }
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }
  fdf::info(
      "xhci: HandlePortStatusChangeEvent port={} PORTSC=0x{:08x} (CCS={} PED={} PR={} PLS={} Speed={} CSC={} PRC={} PLC={} CEC={})",
      port_id, sc.reg_value(), sc.CCS(), sc.PED(), sc.PR(), static_cast<uint32_t>(sc.PLS()),
      sc.PortSpeed(), sc.CSC(), sc.PRC(), sc.PLC(), sc.CEC());
  std::optional<fpromise::promise<void, zx_status_t>> pending_enumeration;
  // Read status bits
  bool needs_enum = false;

  // xHCI doesn't provide a way of retrieving the port speed prior to a device being fully
  // online (without using ACPI or another out-of-band mechanism).
  // In order to correctly enumerate devices, we use heuristics to try and determine
  // whether or not a port is 2.0 or 3.0.
  if (sc.CCS()) {
    // Wait for the port to exit polling state, if applicable.
    // Only 2.0 ports should go into a polling state, so if we get here,
    // we can be sure that it's a 2.0 port. Some controllers may skip this step though....
    const bool is_usb2_speed = (sc.PortSpeed() >= 1 && sc.PortSpeed() <= 3);
    enum class LinkUpAction : uint8_t { kNone, kImmediate, kUsb2Delayed };
    bool issue_usb2_reset = false;
    LinkUpAction link_up_action = LinkUpAction::kNone;
    {
      fbl::AutoLock l(&hci_->port_state_mutex());
      PortState& port_state = hci_->GetPortState(port_id);
      if ((sc.PLS() == PORTSC::Polling) || is_usb2_speed ||
          (port_state.is_connected && !port_state.is_USB3)) {
        // USB 2.0 port connect
        if (!port_state.is_connected) {
          // USB 2.0 requires a port reset to advance to U0
          port_state.is_connected = true;
          port_state.is_USB3 = false;
          issue_usb2_reset = true;
          needs_enum = true;
          fdf::debug("Port {} is a USB 2 device and will be enumerated.", port_id);
        } else if (!port_state.link_active && sc.PR()) {
          // Port reset is still in progress (for example, an initial CSC=1 event TRB arrived
          // before PR transitioned to 0). Keep waiting for reset completion. Once PR=0, fall
          // through so that a failed reset (PED=0) does not keep the enumeration queue waiting.
          needs_enum = true;
        }
      } else {
        // USB 3.0 port connect, since we got a connect status bit set,
        // and were not polling.
        if (!port_state.is_connected) {
          port_state.is_connected = true;
          port_state.is_USB3 = true;
          fdf::debug("Port {} is a USB 3 device and will be enumerated.", port_id);
          needs_enum = true;
        }
        if ((sc.PLS() == PORTSC::U0) && sc.PED() && !sc.PR() && !port_state.link_active) {
          // Set the link active bit here to prevent us from onlining the same device twice.
          port_state.link_active = true;
          needs_enum = false;
          link_up_action = LinkUpAction::kImmediate;
        }
      }

      // Link could be active from connect status change above.
      // To prevent enumerating a device twice, we ensure that the link wasn't previously active
      // before enumerating.
      if (link_up_action == LinkUpAction::kNone && (sc.PLS() == PORTSC::U0) && sc.CCS() &&
          sc.PED() && !sc.PR() && !port_state.link_active) {
        if (!port_state.is_connected) {
          // Spontaneous initialization of USB 3.0 port without going through
          // CSC event. We know this is USB 3.0 since this cannot possibly happen
          // with a 2.0 port.
          port_state.is_USB3 = !is_usb2_speed;
          port_state.is_connected = true;
        }
        port_state.link_active = true;
        needs_enum = false;
        if (!port_state.is_USB3) {
          // USB 2.0 specification section 9.2.6.3
          // states that we must wait 10 milliseconds.
          link_up_action = LinkUpAction::kUsb2Delayed;
        } else {
          link_up_action = LinkUpAction::kImmediate;
        }
      }
    }
    if (issue_usb2_reset) {
      Usb2DeviceAttach(port_id);
      sc.set_CSC(false).set_PLC(false).set_CEC(false);
    }
    if (link_up_action == LinkUpAction::kUsb2Delayed) {
      pending_enumeration = hci_->Timeout(interrupter_, zx::deadline_after(zx::msec(10)))
                                .and_then([port_id, this] { return LinkUp(port_id); })
                                .box();
    } else if (link_up_action == LinkUpAction::kImmediate) {
      pending_enumeration = LinkUp(port_id);
    }

  } else {
    DisconnectPort(port_id);
  }

  const zx_status_t clear_status = ClearPortChangeBits(port_id, sc);
  if (clear_status != ZX_OK) {
    return fpromise::make_error_promise<zx_status_t>(clear_status);
  }
  if (pending_enumeration.has_value()) {
    return *std::move(pending_enumeration);
  }
  if (needs_enum) {
    return WaitForPortStatusChange(port_id)
        .and_then([port_id, this]() {
          // Retry enumeration
          SchedulePortStatusChange(port_id, true);
          return fpromise::ok();
        })
        .box();
  }
  return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
}

fpromise::promise<void, zx_status_t> EventRing::WaitForPortStatusChange(uint8_t port_id) {
  auto context = hci_->GetCommandRing()->AllocateContext();
  if (!context) {
    if (hci_->Running()) {
      fdf::error("No memory allocating port status change wait context for port {}; shutting down",
                 port_id);
      hci_->Shutdown(ZX_ERR_NO_MEMORY);
    }
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
  }
  fpromise::bridge<TRB*, zx_status_t> bridge;
  context->completer = std::move(bridge.completer);
  uint64_t generation = 0;
  // Destroyed after releasing port_state_mutex_ so abandoning its completer cannot re-enter.
  std::unique_ptr<TRBContext> stale_wait;
  {
    fbl::AutoLock l(&hci_->port_state_mutex());
    PortState& port_state = hci_->GetPortState(port_id);
    stale_wait = std::move(port_state.wait_for_port_status_change_);
    port_state.wait_for_port_status_change_ = std::move(context);
    generation = ++port_state.port_status_change_wait_generation;
  }
  SchedulePortStatusChangePoll(port_id, generation, 0);
  return bridge.consumer.promise().discard_value();
}

void EventRing::SchedulePortStatusChangePoll(uint8_t port_id, uint64_t wait_generation,
                                             uint32_t attempt) {
  // Synopsys controllers do not emit a Port Status Change Event TRB for every PORTSC transition
  // (for example, reset completion after a polled Ring0Bringup() port reset), so poll PORTSC for
  // a bounded amount of time. After that, keep waiting for a Port Status Change Event TRB.
  constexpr uint32_t kMaxPortStatusChangePolls = 100;
  constexpr zx::duration kPortStatusChangePollInterval = zx::msec(10);
  if (attempt >= kMaxPortStatusChangePolls) {
    return;
  }

  ScheduleTask(hci_->Timeout(interrupter_, zx::deadline_after(kPortStatusChangePollInterval))
                   .and_then([this, port_id, wait_generation,
                              attempt]() -> fpromise::result<void, zx_status_t> {
                     {
                       fbl::AutoLock l(&hci_->port_state_mutex());
                       PortState& port_state = hci_->GetPortState(port_id);
                       if (!hci_->Running() || !port_state.wait_for_port_status_change_ ||
                           port_state.port_status_change_wait_generation != wait_generation) {
                         // The wait was completed, replaced or aborted.
                         return fpromise::ok();
                       }
                     }

                     auto sc = PORTSC::Get(cap_length_, port_id).ReadFrom(mmio_);
                     if (!sc.CCS() || sc.PRC() || sc.WRC() || sc.PEC() || sc.OCC() ||
                         (!sc.PR() && sc.PED() && (sc.PLS() == PORTSC::U0))) {
                       std::unique_ptr<TRBContext> wait;
                       {
                         fbl::AutoLock l(&hci_->port_state_mutex());
                         PortState& port_state = hci_->GetPortState(port_id);
                         if (!port_state.wait_for_port_status_change_ ||
                             port_state.port_status_change_wait_generation != wait_generation) {
                           return fpromise::ok();
                         }
                         wait = std::move(port_state.wait_for_port_status_change_);
                       }
                       if (wait && wait->completer.has_value()) {
                         wait->completer->complete_ok(nullptr);
                       }
                       return fpromise::ok();
                     }

                     SchedulePortStatusChangePoll(port_id, wait_generation, attempt + 1);
                     return fpromise::ok();
                   })
                   .box());
}

void EventRing::CallPortStatusChanged(fbl::RefPtr<PortStatusChangeState> state) {
  if (!hci_->Running()) {
    fbl::AutoLock l(&enumeration_mutex_);
    enumerating_ = false;
    return;
  }
  if (state->port_index < state->port_count) {
    ScheduleTask(HandlePortStatusChangeEvent(static_cast<uint8_t>(state->port_index))
                     .then([=, this](fpromise::result<void, zx_status_t>& result)
                               -> fpromise::result<void, zx_status_t> {
                       if (result.is_error()) {
                         if (result.error() == ZX_ERR_BAD_STATE) {
                           return fpromise::error(ZX_ERR_BAD_STATE);
                         }
                       }
                       state->port_index++;
                       CallPortStatusChanged(state);
                       return fpromise::ok();
                     })
                     .box());
  } else {
    std::unique_ptr<TRBContext> enum_task;
    {
      fbl::AutoLock l(&enumeration_mutex_);
      if (enumeration_queue_.is_empty()) {
        enumerating_ = false;
        return;
      }
      enumerating_ = true;
      enum_task = enumeration_queue_.pop_front();
    }
    ScheduleTask(HandlePortStatusChangeEvent(enum_task->port_number)
                     .then([this, state, task = std::move(enum_task)](
                               fpromise::result<void, zx_status_t>& result) mutable
                               -> fpromise::result<void, zx_status_t> {
                       if (result.is_error()) {
                         if (result.error() == ZX_ERR_BAD_STATE) {
                           return fpromise::error(ZX_ERR_BAD_STATE);
                         }
                         task->completer->complete_error(result.error());
                       } else {
                         task->completer->complete_ok(nullptr);
                       }
                       state->port_index = state->port_count;
                       CallPortStatusChanged(state);
                       return result;
                     }));
  }
}

bool EventRing::EnqueuePortStatusChangeLocked(std::unique_ptr<TRBContext> ctx, bool preempt) {
  ZX_DEBUG_ASSERT(ctx != nullptr && ctx->completer.has_value() && ctx->port_number >= 1);
  if (preempt) {
    enumeration_queue_.push_front(std::move(ctx));
  } else {
    enumeration_queue_.push_back(std::move(ctx));
  }
  if (!enumerating_) {
    enumerating_ = true;
    return true;
  }
  return false;
}

void EventRing::StartQueuedPortStatusChange(fpromise::consumer<TRB*, zx_status_t> consumer,
                                            bool should_start) {
  ScheduleTask(consumer.promise().discard_value());
  if (should_start) {
    CallPortStatusChanged(fbl::MakeRefCounted<PortStatusChangeState>(0, 0));
  }
}

void EventRing::SchedulePortStatusChange(uint8_t port_id, bool preempt) {
  auto ctx = hci_->GetCommandRing()->AllocateContext();
  if (!ctx) {
    if (hci_->Running()) {
      fdf::error("No memory allocating port status change context for port {}; shutting down",
                 port_id);
      hci_->Shutdown(ZX_ERR_NO_MEMORY);
    }
    return;
  }
  ctx->port_number = port_id;
  fpromise::bridge<TRB*, zx_status_t> bridge;
  ctx->completer = std::move(bridge.completer);
  bool should_start = false;
  {
    fbl::AutoLock l(&enumeration_mutex_);
    should_start = EnqueuePortStatusChangeLocked(std::move(ctx), preempt);
  }
  StartQueuedPortStatusChange(std::move(bridge.consumer), should_start);
}

zx_status_t EventRing::Ring0Bringup() {
  hci_->WaitForBringup();
  if (!hci_->Running()) {
    fdf::info("Cannot bring up ring 0: xHCI controller is not running");
    return ZX_ERR_BAD_STATE;
  }
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> stale_tasks;
  {
    fbl::AutoLock l(&enumeration_mutex_);
    // Queue may be asynchronously pushed to, so use an empty check instead of ranged iteration.
    while (!enumeration_queue_.is_empty()) {
      stale_tasks.push_back(enumeration_queue_.pop_front());
    }
    enumerating_ = true;
  }
  while (!stale_tasks.is_empty()) {
    auto task = stale_tasks.pop_front();
    if (task->completer.has_value()) {
      task->completer->complete_ok(nullptr);
    }
  }
  CallPortStatusChanged(
      fbl::MakeRefCounted<PortStatusChangeState>(1, static_cast<size_t>(hci_->GetPortCount()) + 1));
  executor_.run_until_idle();
  ScheduleInitialConnectPoll(0);
  return ZX_OK;
}

// Poll unconnected root-hub ports in a bounded startup window (50 x 100 ms)
// after Ring0Bringup() (Intel xHCI 1.2 §§4.2, 4.3, 4.19.2, 5.4.8 Table 5-27,
// 6.4.2.3). Because the controller only emits a Port Status Change Event TRB
// on a 0-to-1 PSCEG transition, polling catches ports whose CCS/change bits
// latch after the initial scan without a PSCEG edge: clears/handles CSC, PLC,
// CEC, PRC, WRC, and OCC, and dispatches PEC (treated as ZX_ERR_BAD_STATE
// shutdown without W1C-clearing PEC). Does not acquire wake_lease_ on
// suspend-capable hosts; monotonic poll timers advance only while awake.
void EventRing::ScheduleInitialConnectPoll(uint32_t attempt) {
  constexpr uint32_t kMaxInitialConnectPolls = 50;
  constexpr zx::duration kInitialConnectPollInterval = zx::msec(100);
  if (attempt >= kMaxInitialConnectPolls || !hci_->Running()) {
    return;
  }
  const uint16_t port_count = hci_->GetPortCount();
  bool has_unconnected_port = false;
  {
    fbl::AutoLock l(&hci_->port_state_mutex());
    for (uint16_t port_id = 1; port_id <= port_count; port_id++) {
      if (IsPortPollable(hci_->GetPortState(port_id))) {
        has_unconnected_port = true;
        break;
      }
    }
  }
  if (!has_unconnected_port) {
    return;
  }
  const zx_status_t status = hci_->PostDelayedTask(
      interrupter_, zx::deadline_after(kInitialConnectPollInterval), [this, attempt] {
        if (!hci_->Running()) {
          return;
        }
        bool busy = false;
        {
          fbl::AutoLock l(&enumeration_mutex_);
          busy = enumerating_ || !enumeration_queue_.is_empty();
        }
        if (busy) {
          // Intentional: consume the 5 s startup poll budget during stalled enumeration to bound
          // timer lifetime.
          ScheduleInitialConnectPoll(attempt + 1);
          return;
        }
        std::array<uint8_t, std::numeric_limits<uint8_t>::max()> pollable_ports{};
        size_t num_pollable = 0;
        {
          fbl::AutoLock l(&hci_->port_state_mutex());
          const uint16_t count = hci_->GetPortCount();
          for (uint16_t port_id = 1; port_id <= count; port_id++) {
            if (IsPortPollable(hci_->GetPortState(port_id))) {
              ZX_ASSERT(num_pollable < pollable_ports.size());
              pollable_ports[num_pollable++] = static_cast<uint8_t>(port_id);
            }
          }
        }
        if (num_pollable == 0) {
          return;
        }
        std::array<uint8_t, std::numeric_limits<uint8_t>::max()> ports_to_schedule{};
        size_t num_ports_to_schedule = 0;
        for (size_t i = 0; i < num_pollable; i++) {
          const uint8_t port_id = pollable_ports[i];
          auto sc = PORTSC::Get(cap_length_, port_id).ReadFrom(mmio_);
          if (sc.reg_value() == UINT32_MAX) {
            fdf::warn("PORTSC read 0xFFFFFFFF during initial connect poll (port {}); stopping poll",
                      port_id);
            hci_->Shutdown(ZX_ERR_IO_NOT_PRESENT);
            return;
          }
          if (sc.CCS() || sc.CSC() || sc.PEC() || sc.PLC() || sc.CEC() || sc.PRC() || sc.WRC() ||
              sc.OCC()) {
            ZX_ASSERT(num_ports_to_schedule < ports_to_schedule.size());
            ports_to_schedule[num_ports_to_schedule++] = port_id;
          }
        }
        for (size_t i = 0; i < num_ports_to_schedule; i++) {
          SchedulePortStatusChange(ports_to_schedule[i]);
        }
        if (num_ports_to_schedule > 0) {
          executor_.run_until_idle();
        }
        ScheduleInitialConnectPoll(attempt + 1);
      });
  if (status != ZX_OK && status != ZX_ERR_IO_NOT_PRESENT) {
    fdf::warn("Failed to schedule initial connect poll: {}", zx_status_get_string(status));
  }
}

void EventRing::ScheduleTask(fpromise::promise<void, zx_status_t> promise) {
  auto continuation = promise.or_else([=, this](const zx_status_t& status) {
    // ZX_ERR_BAD_STATE is a special value that we use to signal
    // a fatal error in xHCI. When this occurs, we should immediately
    // attempt to shutdown the controller. This error cannot be recovered from.
    if (status == ZX_ERR_BAD_STATE) {
      if (hci_ && hci_->Running()) {
        fdf::error("Scheduled task returned a fatal error, shutting down");
        hci_->Shutdown(status);
      } else {
        fdf::warn("Scheduled task returned ZX_ERR_BAD_STATE during shutdown; ignoring");
      }
    } else if (status != ZX_ERR_IO_NOT_PRESENT) {
      fdf::warn("Scheduled task failed: {}", zx_status_get_string(status));
    }
  });
  executor_.schedule_task(std::move(continuation));
}

void EventRing::RunUntilIdle() { executor_.run_until_idle(); }

void EventRing::ClearPendingPortStatusChanges() {
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending_tasks;
  {
    fbl::AutoLock l(&enumeration_mutex_);
    while (!enumeration_queue_.is_empty()) {
      pending_tasks.push_back(enumeration_queue_.pop_front());
    }
    enumerating_ = false;
  }
  while (!pending_tasks.is_empty()) {
    auto task = pending_tasks.pop_front();
    if (task->completer.has_value()) {
      task->completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
    }
  }
  if (hci_) {
    fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending_waits;
    {
      fbl::AutoLock l(&hci_->port_state_mutex());
      const uint16_t port_count = hci_->GetPortCount();
      for (uint16_t port_id = 1; port_id <= port_count; port_id++) {
        auto wait = std::move(hci_->GetPortState(port_id).wait_for_port_status_change_);
        if (wait) {
          pending_waits.push_back(std::move(wait));
        }
      }
    }
    while (!pending_waits.is_empty()) {
      auto wait = pending_waits.pop_front();
      if (wait->completer.has_value()) {
        wait->completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
      }
    }
  }
  executor_.run_until_idle();
}

bool EventRing::StallWorkaroundForDefectiveHubs(std::unique_ptr<TRBContext>& context,
                                                const fbl::RefPtr<DeviceState>& device_state) {
  if (!context->request.has_value() || !std::holds_alternative<Request>(*context->request)) {
    return false;
  }
  // Workaround for full-speed hub issue in Gateway keyboard
  auto request = std::get<Request>(*context->request).request();
  if ((request->header.ep_address == 0) &&
      (request->setup.b_request == fdescriptor::StandardRequest::kGetDescriptor) &&
      (request->setup.w_index == 0) &&
      (request->setup.w_value ==
       usb_descriptor_w_value(fdescriptor::DescriptorType::kDeviceQualifier))) {
    usb_device_qualifier_descriptor_t* desc;
    if ((std::get<Request>(*context->request).Mmap(reinterpret_cast<void**>(&desc)) == ZX_OK) &&
        (request->header.length >= sizeof(*desc))) {
      memset(desc, 0, sizeof(*desc));
      desc->b_length = sizeof(*desc);
      desc->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDeviceQualifier);
      desc->b_device_protocol =
          0;  // Don't support multi-TT unless we're sure the device supports it.
      ScheduleTask(
          hci_->UsbHciResetEndpointAsync(request->header.device_id, 0, device_state)
              .then([ctx = std::move(context)](fpromise::result<void, zx_status_t>& result) {
                if (result.is_ok()) {
                  std::get<Request>(*ctx->request).Complete(ZX_OK, sizeof(*desc));
                } else {
                  std::get<Request>(*ctx->request).Complete(result.error(), 0);
                }
                return fpromise::result<void, zx_status_t>(fpromise::ok());
              }));

      return true;
    }
  }
  return false;
}

void EventRing::AdvanceErdp() {
  enum {
    STOP = 0,
    INCREMENT = 1,
    NEXT = 2,
    WRAP_AROUND = 3,
  } action = STOP;

  reevaluate_ = false;
  fbl::AutoLock l(&segment_mutex_);
  if (unlikely((reinterpret_cast<size_t>(erdp_virt_ + 1) / 4096) !=
               (reinterpret_cast<size_t>(erdp_virt_) / 4096))) {
    // Page transition -- next buffer
    auto next_buffer = buffers_it_;
    next_buffer++;
    ZX_DEBUG_ASSERT(next_buffer != buffers_it_);
    if (unlikely(next_buffer == buffers_.end())) {
      // Last buffer: wrap around
      action = WRAP_AROUND;
      buffers_it_->new_segment = false;
    } else if (unlikely(next_buffer->new_segment)) {
      if (!hci_->HasCoherentState()) {
        InvalidatePageCache(next_buffer->buf->virt(),
                            ZX_CACHE_FLUSH_INVALIDATE | ZX_CACHE_FLUSH_DATA);
        InvalidatePageCache(buffers_.front().buf->virt(),
                            ZX_CACHE_FLUSH_INVALIDATE | ZX_CACHE_FLUSH_DATA);
      }
      // New segment. Check for valid Completion Code to see if HW is using the new segment yet.
      if (static_cast<CommandCompletionEvent*>(next_buffer->buf->virt())->CompletionCode() ==
          CommandCompletionEvent::Invalid) {
        // Invalid completion code. New segment not in use yet, so we need to check if HW has
        // wrapped around to the first segment in the ring. We need to do this because adding a new
        // segment can race with the position of HW's enqueue pointer, it might have already started
        // writing to the first segment before seeing that there is a new segment available.
        if (Control::FromTRB(reinterpret_cast<TRB*>(buffers_.front().buf->virt())).Cycle() ==
            ccs_) {
          // HW hasn't started using the first segment, or the new segment, yet so we can't tell
          // which direction the enqueue pointer will move next. Set reevaluate_ and return an
          // invalid TRB to wait for the next interrupt and try again.
          reevaluate_ = true;
          return;
        }
        // HW has wrapped around to use the first segment.
        action = WRAP_AROUND;
      } else {
        // Valid completion code. New segment already in use.
        action = NEXT;
      }
    } else {
      // Not new segment.
      action = NEXT;
    }
    buffers_it_->new_segment = false;
  } else {
    action = INCREMENT;
  }

  switch (action) {
    case INCREMENT: {
      // Increment within segment
      erdp_virt_++;
      erdp_phys_ += sizeof(TRB);
    } break;
    case NEXT: {
      // Next segment
      buffers_it_++;
      erdp_virt_ = reinterpret_cast<TRB*>((*buffers_it_).buf->virt());
      erdp_phys_ = (*buffers_it_).buf->phys();
      segment_index_ = (segment_index_ + 1) & 0b111;
    } break;
    case WRAP_AROUND: {
      // Wrap around to first segment
      ccs_ = !ccs_;
      buffers_it_ = buffers_.begin();
      erdp_virt_ = reinterpret_cast<TRB*>((*buffers_it_).buf->virt());
      erdp_phys_ = (*buffers_it_).buf->phys();
      segment_index_ = 0;
    } break;
    default: {
      fdf::error("This should not happen.");
    } break;
  }
}

std::optional<Control> EventRing::CurrentErdp() {
  if (reevaluate_) {
    return std::nullopt;
  }
  if (!hci_->HasCoherentState()) {
    // Only the TRB at the dequeue pointer is about to be read.
    zx_cache_flush(erdp_virt_, sizeof(TRB), ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  }

  {
    fbl::AutoLock l(&segment_mutex_);
    if (unlikely(buffers_it_->new_segment)) {
      // On the first pass through a new segment the cycle bit is invalid and software should use
      // the completion code to check if the event TRB is valid. Section 4.9.4.1.
      if (static_cast<CommandCompletionEvent*>(erdp_virt_)->CompletionCode() ==
          CommandCompletionEvent::Invalid) {
        return std::nullopt;
      }

      // Barrier to ensure that the read of erdp_virt_ is ordered after the above validity check.
      ReadDataMemoryBarrier();
      return Control::FromTRB(erdp_virt_);
    }
  }

  auto control = Control::FromTRB(erdp_virt_);
  if (control.Cycle() != ccs_) {
    return std::nullopt;
  }

  // Barrier to ensure that all subsequent reads from erdp_virt_ are after the above cycle bit
  // check.
  ReadDataMemoryBarrier();

  return control;
}

zx_paddr_t EventRing::UpdateErdpReg(zx_paddr_t last_phys, size_t processed_trb_count,
                                    bool clear_ehb) {
  // Also run when reevaluate_ is true (the clear_ehb=false call requires
  // CurrentErdp().has_value(), which implies !reevaluate_): a batch write or
  // a prior avoid_yield pass can leave last_phys == erdp_phys_ with EHB set
  // in hardware when AdvanceErdp() sets reevaluate_ without moving erdp_phys_.
  if (last_phys != erdp_phys_ || reevaluate_) {
    if (async_id_.has_value()) {
      TRACE_ASYNC_END("UsbXhci", "EventRing::UpdateErdpReg", async_id_.value(),
                      "processed_trb_count", processed_trb_count);
    }
    // Drain runnable tasks on `executor_` before writing `ERDP` to MMIO:
    // `HandleCommandCompletionInterrupt()` resolves `TRBPromise` continuations with raw `TRB*`
    // pointers into the Event Ring DMA segment (xHCI 1.2 Section 6.4.2.2), and advancing `ERDP`
    // immediately relinquishes those Event Ring slots back to xHC DMA (Sections 4.9.4
    // and 5.5.2.3.3,
    // https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf).
    // Note: this only flushes tasks still queued on `executor_` on the IRQ thread; non-IRQ callers
    // of `RunUntilIdle()` (such as `RunSynchronously()` and `UsbHciHubDeviceRemoved()`) move
    // runnable tasks into their own local queues outside `synchronous_executor`'s mutex, so
    // draining here does not synchronize against a continuation already executing concurrently on
    // another thread (closing that pre-existing race would require passing `TRB` by value in
    // `TRBPromise`).
    executor_.run_until_idle();
    {
      // ERDP[3] (EHB, RW1C) and ERDP[2:0] (DESI) reside in the low Dword (+0x0), so Write64Reg's
      // final low-Dword store latches pointer, DESI, and EHB together. Only clear EHB after
      // draining the ring so hardware does not re-latch IMAN.IP mid-burst.
      fbl::AutoLock l(&segment_mutex_);
      erdp_reg_.set_Pointer(erdp_phys_).set_DESI(segment_index_).set_EHB(clear_ehb ? 1 : 0);
      hci_->Write64Reg(mmio_, erdp_reg_);
    }
    last_phys = erdp_phys_;
    async_id_.emplace(TRACE_NONCE());
    TRACE_ASYNC_BEGIN("UsbXhci", "EventRing::UpdateErdpReg", async_id_.value(), erdp_phys_);
  }
  return last_phys;
}

zx_status_t EventRing::HandleIRQ() {
  bool avoid_yield = false;
  size_t avoid_yield_loops = 0;
  zx_paddr_t last_phys = 0;
  uint64_t processed_trbs{0};

  auto update_inspect_data = fit::defer([&processed_trbs, this] {
    // Only restore IMAN.IE=1 while active so it stays masked once running_ is
    // cleared on Stop()/Shutdown() (any narrow race with InitiateControllerHalt()'s
    // IMAN write is benign because InitiateControllerHalt() first clears INTE=0).
    if (hci_->Running()) {
      iman_reg_.set_IP(0).set_IE(1).WriteTo(mmio_);
    }
    total_event_trbs_.Add(processed_trbs);
    if (max_single_irq_event_trbs_value_ < processed_trbs) {
      max_single_irq_event_trbs_value_ = processed_trbs;
      max_single_irq_event_trbs_.Set(max_single_irq_event_trbs_value_);
    }
  });

  // avoid_yield drains follow-on Event TRBs inline for up to
  // kMaxAvoidYieldLoops extra passes before yielding (xHCI 1.2 §§4.9.4,
  // 4.17.2, 5.5.2.1, 5.5.2.2, 5.5.2.3.3 Table 5-42):
  // - Non-coherent hosts: invalidating the page at erdp_virt_ refreshes later
  //   TRBs in that page hidden by stale CPU cache entries.
  // - All hosts: UpdateErdpReg() runs executor_.run_until_idle() before
  //   writing ERDP with EHB=1 (RW1C); TRBs produced in that window (e.g. from
  //   executor_ work) see EHB=1, delaying new IP assertion until ERDP is
  //   updated. Yielding on every follow-on TRB could wait up to an IMODI
  //   interval (~1 ms default), exceeding <125 us USB microframes; capping at
  //   kMaxAvoidYieldLoops avoids starving other interrupter tasks while leaving
  //   IMAN.IP=1 / IE=1 for the next IRQ (after irq_.ack() / IMODC=0).
  do {
    // Mask IMAN.IE and clear IMAN.IP (RW1C) for the initial IRQ entry or any
    // IP re-latched when the prior pass cleared EHB while TRBs remained.
    iman_reg_.set_IP(1).set_IE(0).WriteTo(mmio_);
    avoid_yield = false;
    size_t batch_trbs{0};

    if (reevaluate_) {
      AdvanceErdp();
    }

    std::optional<Control> control = CurrentErdp();
    while (control.has_value()) {
      ++processed_trbs;
      ++batch_trbs;
      switch (control->Type()) {
        case Control::PortStatusChangeEvent:
          if (!port_status_change_event_) {
            port_status_change_event_ = events_.CreateUint("PortStatusChangeEvent", 0);
          }
          port_status_change_event_->Add(1);
          HandlePortStatusChangeInterrupt();
          break;
        case Control::CommandCompletionEvent: {
          zx_status_t status = HandleCommandCompletionInterrupt();
          if (status != ZX_OK) {
            return status;
          }
        } break;
        case Control::TransferEvent:
          HandleTransferInterrupt();
          break;
        case Control::HostControllerEvent:
          if (!host_controller_event_) {
            host_controller_event_ = events_.CreateUint("HostControllerEvent", 0);
          }
          host_controller_event_->Add(1);
          // NOTE: We can't really do anything here. This typically indicates some kind of error
          // condition.
          fdf::debug("Host controller event: {}",
                     static_cast<CommandCompletionEvent*>(erdp_virt_)->CompletionCode());
          break;
        default:
          if (!unhandled_events_) {
            unhandled_events_ = events_.CreateLinearUintHistogram("UnhandledEvents", 1, 1, 40);
          }
          unhandled_events_->Insert(control->Type());
          fdf::error("Unexpected transfer event: {}", control->Type());
          break;
      }

      AdvanceErdp();
      control = CurrentErdp();

      if (batch_trbs == kUpdateERDPAfterTRBs && control.has_value()) {
        last_phys = UpdateErdpReg(last_phys, batch_trbs, /*clear_ehb=*/false);
        batch_trbs = 0;
      }
    }

    last_phys = UpdateErdpReg(last_phys, batch_trbs, /*clear_ehb=*/true);
    // Re-check CurrentErdp() on all hosts in case executor_.run_until_idle()
    // or concurrent DMA produced new Event TRBs, up to kMaxAvoidYieldLoops.
    if (avoid_yield_loops < kMaxAvoidYieldLoops) {
      if (!hci_->HasCoherentState()) {
        // Check for stale value in cache
        InvalidatePageCache(erdp_virt_, ZX_CACHE_FLUSH_INVALIDATE | ZX_CACHE_FLUSH_DATA);
      }
      if (CurrentErdp().has_value() && !hci_->IsHaltedOrStopping()) {
        avoid_yield = true;
        ++avoid_yield_loops;
        avoid_yield_loops_.Add(1);
      }
    }
  } while (avoid_yield);
  return ZX_OK;
}

void EventRing::HandlePortStatusChangeInterrupt() {
  // Section 4.3 -- USB device intialization
  // Section 6.4.2.3 (Port Status change TRB)
  auto change_event = static_cast<PortStatusChangeEvent*>(erdp_virt_);
  uint8_t port_id = static_cast<uint8_t>(change_event->PortID());
  if (port_id < 1 || port_id > hci_->GetPortCount()) {
    fdf::error("Invalid port ID {} in Port Status Change Event (max ports: {})", port_id,
               hci_->GetPortCount());
    return;
  }
  fdf::info("xhci: HandlePortStatusChangeInterrupt port={}", port_id);
  std::unique_ptr<TRBContext> event;
  {
    fbl::AutoLock l(&hci_->port_state_mutex());
    event = std::move(hci_->GetPortState(port_id).wait_for_port_status_change_);
  }
  // Resume interrupted wait
  if (event) {
    event->completer->complete_ok(nullptr);
  } else {
    SchedulePortStatusChange(port_id);
  }
}

zx_status_t EventRing::HandleCommandCompletionInterrupt() {
  auto completion_event = static_cast<CommandCompletionEvent*>(erdp_virt_);
  if (!command_completion_event_) {
    command_completion_event_ =
        events_.CreateLinearUintHistogram("CommandCompletionEvent", 1, 1, 40);
  }
  command_completion_event_->Insert(completion_event->CompletionCode());
  // Per xHCI 1.2 §4.6.1.1, §6.4.2.2, and §6.4.5 Table 6-90, a
  // CommandRingStopped (24) event sets Command TRB Pointer to the current
  // Command Ring Dequeue Pointer (the next TRB to execute, not a completed
  // command), so it must not retire a pending TRBContext. usb-xhci never sets
  // CRCR.CS or CRCR.CA, so ringing DB0 to restart the command ring (§4.6.1.1)
  // is left to any future stop/abort caller rather than auto-restarting here.
  // By contrast, per §4.6.1.2, CommandAborted (25) references the aborted
  // Command TRB and retires it if still pending on command_ring_.
  if (completion_event->CompletionCode() == CommandCompletionEvent::CommandRingStopped) {
    fdf::warn("Ignoring CommandRingStopped event (ptr={:#x}); command ring stopped",
              erdp_virt_->ptr);
    return ZX_OK;
  }
  const zx_paddr_t trb_paddr = erdp_virt_->ptr;
  // xHCI 1.2 §6.4.2.2 Table 6-38 marks bits [3:0] of Command TRB Pointer
  // RsvdZ; treat non-16-byte-aligned or zero pointers as unmapped so in-page
  // offsets cannot alias or bypass |trb == nullptr|.
  TRB* trb = (trb_paddr != 0 && (trb_paddr & (sizeof(TRB) - 1)) == 0)
                 ? command_ring_->PhysToVirt(trb_paddr)
                 : nullptr;
  std::unique_ptr<TRBContext> context;
  zx_status_t status = command_ring_->CompleteCommandTRB(trb, &context);
  // While halted/stopping (or on an empty running ring with a mapped/zero ptr),
  // stale/drained events are expected or benign; while running with a pending
  // command (ZX_ERR_IO) or an unmapped/misaligned non-zero ptr, shut down so
  // callers in RunSynchronously() do not wedge.
  if (status != ZX_OK) {
    const bool fatal_while_running =
        status == ZX_ERR_IO || (status == ZX_ERR_CANCELED && trb == nullptr && trb_paddr != 0);
    if (status == ZX_ERR_BAD_STATE || (fatal_while_running && !hci_->IsHaltedOrStopping())) {
      fdf::error(
          "command_ring_->CompleteCommandTRB(): {} (completion_code={}, ptr={:#x}); "
          "shutting down controller",
          zx_status_get_string(status), completion_event->CompletionCode(), trb_paddr);
      hci_->Shutdown(ZX_ERR_BAD_STATE);
      return ZX_ERR_BAD_STATE;
    }
    fdf::warn(
        "command_ring_->CompleteCommandTRB(): {} (completion_code={}, ptr={:#x}); "
        "ignoring stale command",
        zx_status_get_string(status), completion_event->CompletionCode(), trb_paddr);
    return ZX_OK;
  }

  if (completion_event->CompletionCode() != CommandCompletionEvent::Success) {
    // Log all failing commands for now. As error handling is added to the command callbacks, this
    // can be reduced.
    fdf::warn("Received command completion event with completion code: {}",
              completion_event->CompletionCode());
  }

  if (context->completer.has_value()) {
    context->completer.value().complete_ok(completion_event);
  }
  return ZX_OK;
}

void EventRing::HandleTransferInterrupt() {
  if (!transfer_event_) {
    transfer_event_ = events_.CreateLinearUintHistogram("TransferEvent", 1, 1, 40);
  }
  auto transfer_event = static_cast<TransferEvent*>(erdp_virt_);
  transfer_event_->Insert(transfer_event->CompletionCode());

  uint8_t slot_id = static_cast<uint8_t>(transfer_event->SlotID());
  const size_t max_slots = hci_->DeviceStateCount();
  if (slot_id < 1 || slot_id > max_slots) {
    fdf::warn("Invalid slot ID {} in transfer event (max slots: {})", slot_id, max_slots);
    return;
  }
  auto device_state = hci_->GetDeviceState(slot_id - 1);
  if (!device_state) {
    fdf::warn("Device state invalid");
    return;
  }
  fbl::AutoLock l(&device_state->transaction_lock());
  if (!device_state->IsValid()) {
    fdf::warn("Device state invalid");
    return;
  }

  Endpoint* ep;

  // Guard against underflow.
  if (unlikely(static_cast<uint8_t>(transfer_event->EndpointID()) == 0)) {
    fdf::error("Invalid EndpointID in TransferEvent, must be nonzero");
    return;
  }

  uint8_t endpoint_id = static_cast<uint8_t>(transfer_event->EndpointID() - 1);
  if (unlikely(endpoint_id == 0)) {
    ep = &device_state->GetEndpoint();
  } else {
    ep = device_state->TryGetEndpoint(endpoint_id - 1);
    if (!ep) {
      fdf::warn("Transfer event for uninitialized endpoint {} on slot {}",
                transfer_event->EndpointID(), transfer_event->SlotID());
      return;
    }
  }
  if (!ep->transfer_ring().active()) {
    fdf::warn("Transfer event for inactive endpoint {} on slot {}", transfer_event->EndpointID(),
              transfer_event->SlotID());
    return;
  }

  if (transfer_event->CompletionCode() == CommandCompletionEvent::RingOverrun) {
    fdf::debug("Transfer ring overrrun on slot {} endpoint {}", transfer_event->SlotID(),
               transfer_event->EndpointID());
    return;
  }
  if (transfer_event->CompletionCode() == CommandCompletionEvent::RingUnderrun) {
    fdf::debug("Transfer ring underrun on slot {} endpoint {}", transfer_event->SlotID(),
               transfer_event->EndpointID());
    return;
  }

  if (transfer_event->CompletionCode() == CommandCompletionEvent::EndpointNotEnabledError) {
    fdf::warn("Endpoint not enabled error for slot {} endpoint {}", transfer_event->SlotID(),
              transfer_event->EndpointID());
    return;
  }

  auto& ring = ep->transfer_ring();
  // Stop Endpoint may emit Stopped (26/27/28) for any endpoint type (xHCI 1.2
  // §§4.6.9, 6.4.2.1, 6.4.5). Return early without reading the TRB pointer or
  // clearing resynchronize_ so UsbHciCancelAllAsync() drains pending TDs
  // outside HandleTransferInterrupt() (after StopEndpoint completes), keeping
  // resync tracking if that drain is skipped (e.g. canceled promise or
  // ring-token mismatch).
  const uint32_t completion_code = transfer_event->CompletionCode();
  if (completion_code == CommandCompletionEvent::Stopped ||
      completion_code == CommandCompletionEvent::StoppedLengthInvalid ||
      completion_code == CommandCompletionEvent::StoppedShortPacket) {
    fdf::debug("Ignoring stopped transfer event (code {}) on slot {} endpoint {}", completion_code,
               transfer_event->SlotID(), transfer_event->EndpointID());
    return;
  }

  // Hold a transfer-completion scope from before CompleteTRB()/l.release()
  // through out-of-lock ep->GetMapped() and ep->RequestComplete() calls so
  // Endpoint::OnUnbound() waits before usb::EndpointServer::OnUnbound()
  // flushes deferred completions and releases registered VMOs.
  Endpoint::ScopedTransferCompletion completion_guard = ep->BeginTransferCompletion();
  if (transfer_event->CompletionCode() == CommandCompletionEvent::MissedServiceError) {
    fdf::debug("Missed service error on slot {} endpoint {}", transfer_event->SlotID(),
               transfer_event->EndpointID());
    std::unique_ptr<TRBContext> context;
    ring.CompleteTRB(nullptr, &context);
    if (context) {
      // Resynchronize pending TDs on the next event reaching CompleteTRB().
      ring.set_resynchronize(true);
    }
    l.release();
    if (!context) {
      fdf::warn("Missed service error on slot {} endpoint {} with no pending TRB",
                transfer_event->SlotID(), transfer_event->EndpointID());
      return;
    }
    if (context->request.has_value()) {
      ep->RequestComplete(ZX_ERR_IO_MISSED_DEADLINE, 0, std::move(*context->request));
    }
    return;
  }

  if (transfer_event->CompletionCode() == CommandCompletionEvent::StallError) {
    fdf::debug("Transfer ring stall on slot {} endpoint {}", transfer_event->SlotID(),
               transfer_event->EndpointID());
    ring.set_stall(true);

    // Per Intel xHCI 1.2 Sections 4.10.2.1, 4.17.4, and 6.4.2.1 (Table 6-37), a Stall Error
    // Transfer Event halts the endpoint and (when its TRB Pointer is non-zero) identifies the
    // stalled Transfer TRB at the head of the Transfer Ring. Complete that head TD into `context`
    // before draining any trailing TDs with TakePendingTRBs(), so `pending_trbs_` is not emptied
    // before CompleteTRB() inspects it. See:
    // https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf
    std::unique_ptr<TRBContext> context;
    if (erdp_virt_->ptr) {
      TRB* trb = ring.PhysToVirt(erdp_virt_->ptr);
      ring.CompleteTRB(trb, &context);
    }
    // set_stall(true) blocks queueing until ResetEndpoint and
    // SetTRDequeuePointer succeed.
    auto completions = ring.TakePendingTRBs(/*advance_dequeue=*/true);
    l.release();

    if (context) {
      if (completions.is_empty()) {
        bool handled = StallWorkaroundForDefectiveHubs(context, device_state);
        if (handled) {
          fdf::debug("Handled stall with workaround for defective hubs");
          return;
        }
      }
      if (context->request.has_value()) {
        ep->RequestComplete(ZX_ERR_IO_REFUSED, 0, std::move(*context->request));
      }
    }
    while (true) {
      auto completion = completions.pop_front();
      if (!completion) {
        break;
      }
      if (completion->request.has_value()) {
        ep->RequestComplete(ZX_ERR_IO_REFUSED, 0, std::move(*completion->request));
      }
    }
    return;
  }

  // If there is no transfer TRB pointer here then it probably indicates an event type that we don't
  // handle. Section 4.17.4.
  if (unlikely(!erdp_virt_->ptr)) {
    fdf::error("Unhandled event (completion code {}) with no transfer TRB pointer.",
               transfer_event->CompletionCode());
    return;
  }

  TRB* trb = ring.PhysToVirt(erdp_virt_->ptr);

  if (transfer_event->CompletionCode() == CommandCompletionEvent::ShortPacket) {
    TRB* last_trb = trb;
    zx_status_t status = ring.HandleShortPacket(trb, transfer_event->TransferLength(), &last_trb);
    if (status != ZX_OK && (device_state->IsDisconnecting() || hci_->IsHaltedOrStopping())) {
      fdf::warn(
          "Ignoring short packet on already-drained ring for slot {} endpoint {} while "
          "halted/stopping: {}",
          transfer_event->SlotID(), transfer_event->EndpointID(), zx_status_get_string(status));
      return;
    }

    // If the TRB is not at the head of the pending list then we're out of sync with the device,
    // which indicates a bug in the driver.
    ZX_ASSERT(status == ZX_OK);

    if (trb != last_trb) {
      // We'll get a second event for this TRB, we have recorded TransferLength in the appropriate
      // TRBContext.
      return;
    }
  }

  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> resynchronize_completions;
  auto cleanup = fit::defer([&resynchronize_completions, &ep]() {
    while (true) {
      auto completion = resynchronize_completions.pop_front();
      if (!completion) {
        break;
      }
      if (completion->request.has_value()) {
        ep->RequestComplete(ZX_ERR_IO_MISSED_DEADLINE, 0, std::move(*completion->request));
      }
    }
  });
  if (ring.TakeResynchronize()) {
    // Resynchronize (4.11.2.5.2). Just find the next successful TRB.
    resynchronize_completions = ring.TakePendingTRBsUntil(trb);
  }

  // Read while the ring lock is still held; the error path below runs after it is released.
  const bool is_isochronous = ring.IsIsochronous();

  // If the TRB is not at the head of the pending list then we're out of sync with the device, which
  // indicates a bug in the driver.
  std::unique_ptr<TRBContext> context;
  zx_status_t status = ring.CompleteTRB(trb, &context);

  // TODO(https://fxbug.dev/42059338): Once we reliably keep track of TRBs, this error handling
  // should be removed and replaced by: ZX_ASSERT(status == ZX_OK).
  if (status != ZX_OK) {
    if (status == ZX_ERR_CANCELED &&
        (device_state->IsDisconnecting() || hci_->IsHaltedOrStopping())) {
      l.release();
      fdf::warn(
          "Ignoring transfer completion (code {}) on already-drained ring for slot {} endpoint {} "
          "while halted/stopping",
          transfer_event->CompletionCode(), transfer_event->SlotID(), transfer_event->EndpointID());
      return;
    }
    fdf::error("Lost a TRB! Completion code is {}", transfer_event->CompletionCode());

    auto completions = ring.TakePendingTRBs(/*advance_dequeue=*/false);
    l.release();

    // CompleteTRB already popped the head off the list, so complete it first.
    if (context && context->request.has_value()) {
      ep->RequestComplete(ZX_ERR_IO, 0, std::move(*context->request));
    }

    size_t index = 1;
    bool found = false;
    while (true) {
      auto completion = completions.pop_front();
      if (!completion) {
        break;
      }

      if (completion->trb == trb) {
        fdf::error("Current TRB was found at index {}", index);
        found = true;
      }
      if (completion->request.has_value()) {
        ep->RequestComplete(ZX_ERR_IO, 0, std::move(*completion->request));
      }
      index++;
    }
    if (!found) {
      fdf::error("Current TRB was not found");
    }

    return;
  }

  l.release();

  if ((transfer_event->CompletionCode() != CommandCompletionEvent::Success) &&
      (transfer_event->CompletionCode() != CommandCompletionEvent::ShortPacket)) {
    // DataBuffer Error (code 2) on an isochronous endpoint means the controller could not
    // buffer an incoming microframe. It is expected and non-fatal under load: isochronous
    // transfers are loss-tolerant and need no retry or endpoint reset. Do not log it. At high
    // channel counts it occurs hundreds to thousands of times per second, and each log call is
    // a syscall on the event ring interrupt thread that delays later events, including the
    // command completions RunSynchronously callers are waiting on.
    if (transfer_event->CompletionCode() != CommandCompletionEvent::DataBufferError ||
        !is_isochronous) {
      // asix-88179 will stall the endpoint if we're sending data too fast. The driver expects us
      // to give it a ZX_ERR_IO_INVALID response when this happens.
      fdf::warn("transfer_event->CompletionCode() == {}", transfer_event->CompletionCode());
    }
    ep->RequestComplete(ZX_ERR_IO_INVALID, 0, std::move(*context->request));
    return;
  }

  if (!context->request.has_value()) {
    return;
  }
  auto& req_var = *context->request;

  // Control Data stage TRBs clamp to setup.w_length (xHCI Section 4.11.2.2), so clamp both the
  // reported completion length and cache flush window to w_length on EP0.
  const std::optional<size_t> control_w_length =
      (endpoint_id == 0) ? GetControlTransferMaxLength(req_var) : std::nullopt;
  size_t length = 0;
  if (context->short_transfer_len.has_value()) {
    length = context->short_transfer_len.value();
  } else if (std::holds_alternative<Request>(req_var)) {
    if (const usb_request_t* req = std::get<Request>(req_var).request()) {
      length = req->header.length;
    }
  } else {
    length = std::get<usb::FidlRequest>(req_var).length();
  }
  if (control_w_length.has_value()) {
    length = std::min(length, *control_w_length);
  }

  if (!hci_->HasCoherentCache() && length > 0) {
    if (std::holds_alternative<Request>(req_var)) {
      if (usb_request_t* req = std::get<Request>(req_var).request()) {
        const size_t flush_length = std::min<size_t>(length, req->header.length);
        if (flush_length > 0) {
          usb_request_cache_flush_invalidate(req, 0, flush_length);
        }
      }
    } else {
      auto& fidl_req = std::get<usb::FidlRequest>(req_var);
      const size_t flush_length = std::min(length, fidl_req.length());
      if (flush_length > 0) {
        zx_status_t status = fidl_req.CacheFlushInvalidate(
            [ep](const auto& vmo_id) { return ep->GetMapped(vmo_id); }, 0, flush_length);
        if (status != ZX_OK) {
          fdf::warn("HandleTransferInterrupt CacheFlushInvalidate failed: {}",
                    zx_status_get_string(status));
        }
      }
    }
  }

  ep->RequestComplete(ZX_OK, length, std::move(req_var));
}

fpromise::promise<void, zx_status_t> EventRing::LinkUp(uint8_t port_id) {
  // Port is in U0 state (link up)
  // Enumerate device
  fdf::debug("Event Link Up {}.", port_id);
  return EnumerateDevice(hci_, port_id, std::nullopt);
}

void EventRing::Usb2DeviceAttach(uint16_t port_id) {
  auto sc = PORTSC::Get(cap_length_, port_id).ReadFrom(mmio_);
  PORTSC::Get(cap_length_, port_id)
      .FromValue(0)
      .set_CCS(sc.CCS())
      .set_CEC(sc.CEC())
      .set_PLC(sc.PLC())
      .set_PortSpeed(sc.PortSpeed())
      .set_PIC(sc.PIC())
      .set_PLS(sc.PLS())
      .set_PP(sc.PP())
      .set_CSC(sc.CSC())
      .set_PR(1)
      .WriteTo(mmio_);
}

}  // namespace usb_xhci
