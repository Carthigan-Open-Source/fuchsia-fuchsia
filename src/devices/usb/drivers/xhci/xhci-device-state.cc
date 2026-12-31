// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/xhci-device-state.h"

#include <lib/dma-buffer/buffer.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/types.h>

#include <atomic>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <fbl/intrusive_double_list.h>
#include <fbl/ref_ptr.h>

#include "src/devices/usb/drivers/xhci/usb-xhci.h"
#include "src/devices/usb/lib/usb-endpoint/include/usb-endpoint/usb-endpoint-server.h"

namespace usb_xhci {
namespace {

UsbXhci* RequireHci(UsbXhci* hci) {
  ZX_ASSERT(hci != nullptr);
  return hci;
}

// Completes aborted Banjo requests and drops FidlRequests without allocating in
// ~DeviceState(). Bypasses Endpoint::RequestComplete() (and needs no
// ScopedTransferCompletion) because refcount is 0 and no FIDL binding is live
// after Endpoint::OnUnbound(). Frees each TRBContext before invoking its
// callback; callers must hold no locks.
void CompleteAbortedRequests(fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> drained_trbs) {
  while (!drained_trbs.is_empty()) {
    std::unique_ptr<TRBContext> trb = drained_trbs.pop_front();
    std::optional<usb::RequestVariant> req = std::move(trb->request);
    trb.reset();
    if (req.has_value()) {
      UsbXhci::CompleteAbortedRequest(std::move(*req));
    }
  }
}

}  // namespace

DeviceState::DeviceState(uint32_t device_id, UsbXhci* hci)
    : device_id_(device_id),
      hci_(RequireHci(hci)),
      hci_alive_(hci_->alive_token()),
      tr_(hci_, device_id, 0) {}

DeviceState::~DeviceState() {
  // Sequencing flag, not a concurrent lifetime guard; see
  // UsbXhci::alive_token_ for the external serialization contract.
  const bool hci_alive = hci_alive_->load(std::memory_order_acquire);
  // Each DeviceState corresponds to one slot. When the device is removed, we should call
  // DisableSlotCommand on the corresponding slot.
  uint8_t slot = 0;
  bool need_disable = false;
  bool slot_disabled = false;
  {
    fbl::AutoLock _(&transaction_lock_);
    slot = slot_;
    need_disable = (slot_ != 0 && !slot_disable_started_);
    slot_disabled = (slot_ != 0 && slot_disable_started_ && slot_disable_status_ == ZX_OK);
  }
  if (need_disable && hci_alive && hci_->Running()) {
    auto status =
        hci_->RunSynchronously(kPrimaryInterrupter, hci_->DisableSlotCommand(*this).box());
    if (status == ZX_OK) {
      slot_disabled = true;
    } else if (status != ZX_ERR_IO_NOT_PRESENT) {
      fdf::error("Could not DisableSlot for {} on DeviceState destruction {}", GetSlot(), status);
    }
  }

  // Hardware may still DMA to an assigned slot's contexts, rings, requests, and
  // VMOs until the slot is disabled or the controller halts; quarantine them
  // (and defer Banjo completion / VMO unpinning until halt) when UsbXhci is
  // still alive and neither halt nor Disable Slot is confirmed. Skip the USBSTS
  // MMIO read, barrier, and ring scan when hci_alive && slot == 0.
  const bool quarantine_dma =
      hci_alive && slot != 0 && !slot_disabled && !hci_->IsControllerHalted();
  if (!hci_alive || (slot != 0 && !quarantine_dma)) {
    // Order prior teardown/disable/halt observation before releasing DMA or
    // completing requests.
    BarrierBeforeRelease();
  }

  UsbXhci::QuarantinedDma dma;
  std::unique_ptr<dma_buffer::PagedBuffer> device_context_to_release;
  zx_paddr_t device_context_phys = 0;
  fbl::RefPtr<DeviceState> parent_hub;
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> drained_trbs;
  {
    fbl::AutoLock _(&transaction_lock_);
    disconnecting_ = true;
    device_context_phys = GetDeviceContextPhysLocked();
    if (quarantine_dma) {
      if (input_context_) {
        dma.context_buffers.push_back(std::move(input_context_));
      }
      if (device_context_) {
        dma.context_buffers.push_back(std::move(device_context_));
        if (device_context_phys != 0) {
          dma.dcbaa_entries.emplace_back(slot, device_context_phys);
        }
      }
    } else {
      input_context_.reset();
      device_context_to_release = std::move(device_context_);
    }
    if (hub_.has_value()) {
      // hub_state is the only HubInfo member with non-trivial destruction.
      parent_hub = std::move(hub_->hub_state);
      hub_.reset();
    }
    auto drain_endpoint = [&](Endpoint& ep) {
      if (!hci_alive) {
        // UsbXhci::interrupters_ has already been or is about to be destroyed,
        // so detach EventRing pointers before ~Endpoint() -> DeinitIfActive().
        ep.transfer_ring().DetachEventRing();
      }
      if (!hci_alive || slot != 0) {
        // Drain pending_trbs_ so ~TransferRing() never destroys an uncompleted
        // BorrowedRequest.
        auto trbs = ep.transfer_ring().TakePendingTRBs();
        drained_trbs.splice(drained_trbs.end(), trbs);
      }
      if (quarantine_dma) {
        ep.transfer_ring().TakeBuffersAndDeinitIfActive(&dma.ring_buffers);
        // Endpoint::Connect() keeps a DeviceState reference in binding_refs_
        // until OnUnbound(), so any EndpointServer binding has already been
        // retired here (the same precondition ~EndpointServer() relies on).
        auto vmos = ep.TakePinnedVmosForQuarantine();
        for (auto& vmo : vmos) {
          dma.pinned_vmos.push_back(std::move(vmo));
        }
      }
    };
    drain_endpoint(tr_);
    for (auto& ring : rings_) {
      if (ring.has_value()) {
        drain_endpoint(*ring);
      }
    }
    slot_ = 0;
  }
  // Free drained TRBContexts (before ~TransferRing() destroys their slab
  // allocator) and either deposit quarantined DMA or complete requests inline
  // before dropping parent_hub so teardown runs bottom-up. In the quarantine
  // branch, pending requests stay deferred past parent_hub.reset() unless
  // QuarantineDeviceStateDma() observes a concurrent halt and releases inline.
  if (quarantine_dma) {
    while (!drained_trbs.is_empty()) {
      std::unique_ptr<TRBContext> trb = drained_trbs.pop_front();
      if (trb->request.has_value()) {
        dma.pending_requests.push_back(std::move(*trb->request));
      }
    }
    hci_->QuarantineDeviceStateDma(slot, std::move(dma));
  } else {
    // Clear dcbaa_[slot] while device_context_to_release keeps this Device
    // Context pinned, before unpinning it or dropping parent_hub.
    if (hci_alive) {
      hci_->ClearDcbaaEntryIfMatches(slot, UsbXhci::DcbaaClearPolicy::kContextPinned,
                                     device_context_phys);
    }
    device_context_to_release.reset();
    CompleteAbortedRequests(std::move(drained_trbs));
  }
  parent_hub.reset();
}

zx_status_t DeviceState::InitEndpoint(uint8_t ep_addr, EventRing* event_ring, fdf::MmioBuffer* mmio)
    __TA_REQUIRES(transaction_lock_) {
  if (disconnecting_) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return GetEndpoint(XhciEndpointIndex(ep_addr) - 1).Init(event_ring, mmio);
}

zx_status_t DeviceState::InitializeSlotBuffer(const UsbXhci& hci, uint8_t slot_id, uint8_t port_id,
                                              const std::optional<HubInfo>& hub_info,
                                              uint16_t interrupter_target,
                                              std::unique_ptr<dma_buffer::PagedBuffer>* out) {
  // Section 4.3.3
  // 6.2.5 (Input Context initialization)
  std::unique_ptr<dma_buffer::PagedBuffer> buffer;
  zx_status_t status = hci.buffer_factory().CreatePaged(
      hci.bti(), zx_system_get_page_size(), dma_buffer::CacheOptions::kDisabled, &buffer);
  if (status != ZX_OK) {
    return status;
  }
  if (hci.Is32BitController() && (buffer->phys()[0] >= UINT32_MAX)) {
    return ZX_ERR_NO_MEMORY;
  }
  // 6.2.5.1 -- Initialize input control context
  // NOTE: Input Control Context consumes 64 bytes if CSZ is 1.
  // Set Add Context Flags A0 (slot) and A1 (EP0) in Dword 1.
  size_t slot_size = hci.slot_size_bytes();
  ZX_ASSERT(buffer->size() >= slot_size * (1 + kMaxEndpoints));
  WriteInputControlContext(*buffer, {.drop_flags = 0, .add_flags = 0x3});
  // Initialize input slot context data structure (6.2.2) with 1 context entry
  // Set root hub port number to port number and context entries to 1
  SlotContext slot_context = {};
  if (hub_info) {
    slot_context.set_CONTEXT_ENTRIES(1)
        .set_ROUTE_STRING(hub_info->route_string)
        .set_PORTNO(hub_info->rh_port)
        .set_SPEED(hub_info->speed)
        .set_INTERRUPTER_TARGET(interrupter_target);
  } else {
    slot_context.set_CONTEXT_ENTRIES(1).set_PORTNO(port_id).set_SPEED(hci.GetPortSpeed(port_id));
  }
  WriteSlotContext(*buffer, slot_size, slot_context);
  *out = std::move(buffer);
  return ZX_OK;
}

zx_status_t DeviceState::InitializeEndpointContext(const UsbXhci& hci, uint8_t slot_id,
                                                   uint8_t port_id,
                                                   std::optional<HubInfo>& hub_info,
                                                   dma_buffer::PagedBuffer* slot_context_buffer) {
  CRCR trb_phys = tr_.transfer_ring().phys(hci.CapLength());
  size_t slot_size = hci.slot_size_bytes();
  uint16_t mps;
  usb_speed_t speed;
  if (hub_info) {
    speed = static_cast<uint8_t>(hub_info->speed);
    // TODO(https://fxbug.dev/42109653): USB 3.1 support. Section 6.2.2
    // Per USB 2.0 Specification Section 11.14 (Transaction Translator) and Section 11.23.1
    // (https://www.usb.org/document-library/usb-20-specification), High-Speed hubs bridge
    // downstream Low-/Full-Speed traffic via Single-TT or per-port Multi-TT split transactions.
    const bool is_ls_or_fs = (speed == fuchsia_hardware_usb_descriptor::UsbSpeed::kLow) ||
                             (speed == fuchsia_hardware_usb_descriptor::UsbSpeed::kFull);
    if (is_ls_or_fs && (hub_info->hub_speed == fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh) &&
        !hub_info->tt_info.has_value()) {
      if (!hub_info->hub_state) {
        return ZX_ERR_INVALID_ARGS;
      }
      hub_info->tt_info.emplace(tt_info_t{
          .tt_slot_id = hub_info->hub_state->GetSlot(),
          .tt_port_number = port_id,
          .multi_tt = hub_info->multi_tt,
      });
    }
    // Per Intel xHCI 1.2 Specification Section 6.2.2, Table 6-4 (Multi-TT [MTT], bit 25) and
    // Table 6-6 (Parent Hub Slot ID [bits 7:0], Parent Port Number [bits 15:8],
    // https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf),
    // Parent Hub Slot ID, Parent Port Number, and MTT are programmed for a Low- or Full-Speed
    // device connected through a parent High-Speed hub (Hub = 0 during Address Device), and must
    // remain 0 for High-Speed and SuperSpeed slots.
    if (is_ls_or_fs && hub_info->tt_info) {
      SlotContext slot_context = ReadSlotContext(*slot_context_buffer, slot_size);
      slot_context.set_PARENT_HUB_SLOT_ID(hub_info->tt_info->tt_slot_id)
          .set_PARENT_PORT_NUMBER(hub_info->tt_info->tt_port_number)
          .set_MULTI_TT(hub_info->tt_info->multi_tt);
      WriteSlotContext(*slot_context_buffer, slot_size, slot_context);
    }
  } else {
    speed = hci.GetPortSpeed(port_id);
  }
  switch (static_cast<fuchsia_hardware_usb_descriptor::UsbSpeed>(speed)) {
    // USB 2.0 §5.5.3 / Table 9-8: FS bMaxPacketSize0 may be 8, 16, 32, or 64.
    // Start at 8 (<= any FS bMaxPacketSize0; xHCI 1.2 §4.3.3);
    // SetMaxPacketSizeCommand (Evaluate Context, §4.6.7) updates FS
    // to bMaxPacketSize0. LS also starts at 8.
    case fuchsia_hardware_usb_descriptor::UsbSpeed::kFull:
    case fuchsia_hardware_usb_descriptor::UsbSpeed::kLow:
      mps = 8;
      break;
    case fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh:
      mps = 64;
      break;
    case fuchsia_hardware_usb_descriptor::UsbSpeed::kSuper:
      mps = 512;
      break;
    default:
      // TODO(https://fxbug.dev/42109653): UsbSpeed::kEnhancedSuper (512).
      mps = 8;
      break;
  }
  // Initialize endpoint context 0 on the fresh zero-initialized buffer.
  // Set CERR to 3, TR dequeue pointer, max packet size, EP type = control, DCS = 1.
  EndpointContext endpoint_context = {};
  endpoint_context.Init(EndpointContext::Control, trb_phys, mps);
  WriteEndpointContext(*slot_context_buffer, slot_size, 0, endpoint_context);
  return ZX_OK;
}

zx_status_t DeviceState::InitializeOutputContextBuffer(
    UsbXhci& hci, uint8_t slot_id, std::unique_ptr<dma_buffer::PagedBuffer>* out) {
  // Allocate an output device context data structure (6.2.1)
  // Update the DCBAA entry for this slot.
  std::unique_ptr<dma_buffer::PagedBuffer> output_context_buffer;
  zx_status_t status =
      hci.buffer_factory().CreatePaged(hci.bti(), zx_system_get_page_size(),
                                       dma_buffer::CacheOptions::kDisabled, &output_context_buffer);
  if (status != ZX_OK) {
    return status;
  }
  if (hci.Is32BitController() && (output_context_buffer->phys()[0] >= UINT32_MAX)) {
    return ZX_ERR_NO_MEMORY;
  }
  if (!hci.SetDcbaaEntryIfMatches(slot_id, this, output_context_buffer->phys()[0])) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  *out = std::move(output_context_buffer);
  return ZX_OK;
}

TRBPromise DeviceState::AddressDeviceCommand(UsbXhci* hci, uint8_t slot, uint8_t port,
                                             std::optional<HubInfo> hub_info,
                                             uint16_t interrupter_target, CommandRing* command_ring,
                                             fdf::MmioBuffer* mmio, bool bsr) {
  // Declare old_parent_hub before transaction_lock_ so any replaced parent
  // DeviceState drops after unlocking (hub_state is HubInfo's only
  // non-trivially-destructible member).
  fbl::RefPtr<DeviceState> old_parent_hub;
  // Serialize against ResetHci()/Disconnect() and reject halted/stopping
  // controllers, disconnecting slots, or command-context OOM before allocating
  // DMA buffers or reading PORTSC MMIO.
  fbl::AutoLock _(&transaction_lock_);
  if (disconnecting_ || hci->IsHaltedOrStopping()) {
    return fpromise::make_error_promise(ZX_ERR_IO_NOT_PRESENT);
  }
  auto command_context = command_ring->AllocateContext();
  if (!command_context) {
    fdf::error("No memory.");
    return fpromise::make_error_promise(ZX_ERR_NO_MEMORY);
  }
  std::unique_ptr<dma_buffer::PagedBuffer> slot_context_buffer;
  std::unique_ptr<dma_buffer::PagedBuffer> output_context_buffer;
  zx_status_t status =
      InitializeSlotBuffer(*hci, slot, port, hub_info, interrupter_target, &slot_context_buffer);
  if (status != ZX_OK) {
    fdf::error("Failed to initialize slot buffer: {}", zx_status_get_string(status));
    return fpromise::make_error_promise(status);
  }

  // Allocate the transfer ring (see section 4.9)
  status = tr_.Init(&hci->interrupter(interrupter_target).ring(), mmio);
  if (status != ZX_OK) {
    fdf::error("Failed to allocate the transfer ring: {}", zx_status_get_string(status));
    return fpromise::make_result_promise(
               fpromise::result<TRB*, zx_status_t>(fpromise::error(status)))
        .box();
  }
  auto deinit_tr = fit::defer([ring = &tr_.transfer_ring()] { ring->DeinitIfActive(); });

  status = InitializeEndpointContext(*hci, slot, port, hub_info, slot_context_buffer.get());
  if (status != ZX_OK) {
    fdf::error("Failed to initialize endpoint context: {}", zx_status_get_string(status));
    return fpromise::make_result_promise(
               fpromise::result<TRB*, zx_status_t>(fpromise::error(status)))
        .box();
  }

  status = InitializeOutputContextBuffer(*hci, slot, &output_context_buffer);
  if (status != ZX_OK) {
    if (status == ZX_ERR_IO_NOT_PRESENT) {
      fdf::debug(
          "Aborted output context initialization for slot {}: {} (slot displaced or inactive)",
          slot, zx_status_get_string(status));
    } else {
      fdf::error("Failed to initialize output context buffer: {}", zx_status_get_string(status));
    }
    return fpromise::make_error_promise(status);
  }
  // Clear dcbaa_[slot] (if still this context) before releasing
  // output_context_buffer and transaction_lock_ on any later failure.
  auto clear_dcbaa = fit::defer([hci, slot, phys = output_context_buffer->phys()[0]] {
    hci->ClearDcbaaEntryIfMatches(slot, UsbXhci::DcbaaClearPolicy::kContextPinned, phys);
  });

  // Issue an address device command for the device slot
  // See sections 3.3.4 and 6.4.3.4
  usb_xhci::AddressDeviceStruct command;
  command.ptr = slot_context_buffer->phys()[0];
  command.set_SlotID(slot);
  command.set_BSR(bsr);
  command_context->port_number = port;
  // Order uncached InputContext, EndpointContext, and DCBAA writes before
  // command_ring_.AddTRB().
  DataMemoryBarrier();

  // Publish port_state.slot_id alongside dcbaa_[slot] before TrySubmitCommand()
  // so a concurrent port-disconnect IRQ sees the slot. On pre-enqueue
  // TrySubmitCommand() failure, restore the port slot and clear dcbaa_[slot].
  uint8_t previous_port_slot_id = 0;
  if (!hub_info.has_value()) {
    fbl::AutoLock l(&hci->port_state_mutex());
    auto& port_state = hci->GetPortState(port);
    previous_port_slot_id = port_state.slot_id;
    port_state.slot_id = slot;
  }
  auto restore_port_slot =
      fit::defer([hci, port, slot, previous_port_slot_id, is_root_port = !hub_info.has_value()] {
        if (is_root_port) {
          fbl::AutoLock l(&hci->port_state_mutex());
          auto& port_state = hci->GetPortState(port);
          if (port_state.slot_id == slot) {
            port_state.slot_id = previous_port_slot_id;
          }
        }
      });

  zx::result<TRBPromise> submit_result = hci->TrySubmitCommand(command, std::move(command_context));
  if (submit_result.is_error()) {
    return fpromise::make_error_promise(submit_result.error_value());
  }
  restore_port_slot.cancel();
  clear_dcbaa.cancel();
  deinit_tr.cancel();
  if (hub_.has_value()) {
    old_parent_hub = std::move(hub_->hub_state);
  }
  hub_ = std::move(hub_info);
  interrupter_target_ = interrupter_target;
  input_context_ = std::move(slot_context_buffer);
  device_context_ = std::move(output_context_buffer);
  return std::move(submit_result.value());
}

void DeviceState::CreateInspectNode(inspect::Node node, uint16_t vendor_id, uint16_t product_id) {
  inspect_node_ = std::move(node);

  char vendor_id_string[5];
  snprintf(vendor_id_string, sizeof(vendor_id_string), "%04x", vendor_id);
  vendor_id_ = inspect_node_.CreateString("Vendor ID", vendor_id_string);

  char product_id_string[5];
  snprintf(product_id_string, sizeof(product_id_string), "%04x", product_id);
  product_id_ = inspect_node_.CreateString("Product ID", product_id_string);
}

}  // namespace usb_xhci
