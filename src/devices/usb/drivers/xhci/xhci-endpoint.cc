// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/xhci-endpoint.h"

#include <lib/fit/defer.h>
#include <zircon/assert.h>

#include <algorithm>
#include <optional>

#include "src/devices/usb/drivers/xhci/usb-xhci.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_xhci {

Endpoint::Endpoint(UsbXhci* hci, uint32_t device_id, uint8_t address)
    : usb::EndpointServer(hci->bti(), address, usb::ScatterGatherSupport::kSupported),
      hci_(hci),
      device_id_(device_id) {
  ZX_DEBUG_ASSERT(hci_ != nullptr);
}

namespace {

inline usb_setup_t ToBanjo(fdescriptor::UsbSetup setup) {
  return usb_setup_t{
      .bm_request_type = setup.bm_request_type(),
      .b_request = setup.b_request(),
      .w_value = setup.w_value(),
      .w_index = setup.w_index(),
      .w_length = setup.w_length(),
  };
}

std::optional<uint64_t> GetFrameId(const usb::RequestVariant& request) {
  return std::visit(
      [](const auto& req) -> std::optional<uint64_t> {
        using T = std::decay_t<decltype(req)>;
        if constexpr (std::is_same_v<T, usb::FidlRequest>) {
          const auto& info = req->information();
          if (info.has_value()) {
            const auto& isoch = info->isochronous();
            if (isoch.has_value()) {
              return isoch->frame_id();
            }
          }
          return std::nullopt;
        } else {
          if (!req.request()) {
            return std::nullopt;
          }
          return req.request()->header.frame;
        }
      },
      request);
}

std::optional<usb_setup_t> GetSetup(const usb::RequestVariant& request) {
  return std::visit(
      [](const auto& req) -> std::optional<usb_setup_t> {
        using T = std::decay_t<decltype(req)>;
        if constexpr (std::is_same_v<T, usb::FidlRequest>) {
          const auto& info = req->information();
          if (info.has_value()) {
            const auto& control = info->control();
            if (control.has_value()) {
              const auto& setup = control->setup();
              if (setup.has_value()) {
                return ToBanjo(*setup);
              }
            }
          }
          return std::nullopt;
        } else {
          if (!req.request()) {
            return std::nullopt;
          }
          return req.request()->setup;
        }
      },
      request);
}

std::optional<size_t> GetRequestLength(const usb::RequestVariant& request) {
  return std::visit(
      [](const auto& req) -> std::optional<size_t> {
        using T = std::decay_t<decltype(req)>;
        if constexpr (std::is_same_v<T, usb::FidlRequest>) {
          return req.length();
        } else {
          if (!req.request()) {
            return std::nullopt;
          }
          return req.request()->header.length;
        }
      },
      request);
}

}  // namespace

struct Endpoint::LockedQueue {
  static zx_status_t QueueRequestLocked(Endpoint& ep, DeviceState& state,
                                        std::optional<usb::RequestVariant>& request)
      __TA_REQUIRES(state.transaction_lock());
  static zx_status_t ControlRequestQueueLocked(Endpoint& ep, DeviceState& state,
                                               std::optional<usb::RequestVariant>& request)
      __TA_REQUIRES(state.transaction_lock());
  static zx_status_t NormalRequestQueueLocked(Endpoint& ep, DeviceState& state,
                                              std::optional<usb::RequestVariant>& request)
      __TA_REQUIRES(state.transaction_lock());
};

zx_status_t Endpoint::Init(EventRing* event_ring, fdf::MmioBuffer* mmio) {
  if (!hci_->Running()) {
    return ZX_ERR_BAD_STATE;
  }
  return transfer_ring_.Init(hci_->GetPageSize(), hci_->bti(), event_ring,
                             hci_->Is32BitController(), mmio, hci_);
}

Endpoint::~Endpoint() {
  {
    fbl::AutoLock _(&completion_lock_);
    ZX_DEBUG_ASSERT(active_transfer_completions_ == 0);
    ZX_DEBUG_ASSERT(transfer_completion_waiters_ == 0);
  }
  transfer_ring_.DeinitIfActive();
}

zx_status_t Endpoint::Connect(async_dispatcher_t* dispatcher,
                              fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end,
                              fbl::RefPtr<DeviceState> state) {
  if (!server_end.is_valid()) {
    return ZX_ERR_INVALID_ARGS;
  }
  // Keep a stack reference to DeviceState across lock release so DeviceState (which owns
  // `this->binding_lock_`) cannot be destroyed while `binding_lock_` is held. Hold `binding_lock_`
  // across `TryConnect` so binding installation and `binding_refs_` tracking stay atomic relative
  // to asynchronous `OnUnbound`; this cannot deadlock because `fidl::BindServer` does not invoke
  // the unbound callback synchronously and `usb::EndpointServer` releases its mutex before calling
  // virtual `OnUnbound`.
  fbl::RefPtr<DeviceState> state_ref = state ? std::move(state) : hci_->GetDeviceState(device_id_);
  fbl::AutoLock _(&binding_lock_);
  zx_status_t status = usb::EndpointServer::TryConnect(dispatcher, std::move(server_end));
  if (status == ZX_OK && state_ref) {
    binding_refs_.push_back(std::move(state_ref));
  }
  return status;
}

void Endpoint::OnUnbound(fidl::UnbindInfo info,
                         fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) {
  // Hold the DeviceState reference on the stack until OnUnbound finishes so that `this`
  // (owned by DeviceState) remains valid for the entire teardown callback even if
  // UsbXhci::DeviceOffline already dropped UsbXhci's reference in device_state_.
  fbl::RefPtr<DeviceState> state_ref;
  {
    fbl::AutoLock _(&binding_lock_);
    if (!binding_refs_.empty()) {
      state_ref = std::move(binding_refs_.back());
      binding_refs_.pop_back();
    }
  }

  bool disconnecting = true;
  bool ring_active = false;
  if (state_ref) {
    fbl::AutoLock _(&state_ref->transaction_lock());
    disconnecting = state_ref->IsDisconnecting() || !state_ref->GetSlot();
    ring_active = transfer_ring_.active();
  }

  if (hci_->Running() && !disconnecting && ring_active) {
    auto status = hci_->UsbHciCancelAll(device_id_, ep_addr());
    if (status != ZX_OK && status != ZX_ERR_IO_NOT_PRESENT) {
      fdf::error("Could not cancel all {}", zx_status_get_string(status));
    }

    status = hci_->RunSynchronously(kPrimaryInterrupter,
                                    hci_->UsbHciDisableEndpoint(device_id_, ep_addr()));
    if (status != ZX_OK && status != ZX_ERR_IO_NOT_PRESENT) {
      fdf::error("Could not disable endpoint {}", zx_status_get_string(status));
    }
  }

  WaitForTransferCompletions();
  usb::EndpointServer::OnUnbound(info, std::move(server_end));
}

fbl::RefPtr<DeviceState> Endpoint::GetActiveBoundDeviceState() {
  fbl::RefPtr<DeviceState> owner;
  {
    fbl::AutoLock _(&binding_lock_);
    if (!binding_refs_.empty()) {
      owner = binding_refs_.back();
    }
  }
  // Fast path; QueueRequestLocked() re-checks under transaction_lock().
  if (!owner || !hci_->IsDeviceStateInstalled(device_id_, owner.get())) {
    return nullptr;
  }
  return owner;
}

void Endpoint::QueueRequests(QueueRequestsRequest& request,
                             QueueRequestsCompleter::Sync& completer) {
  auto complete_all = [&](zx_status_t status) {
    for (auto& req : request.req()) {
      RequestComplete(status, 0, usb::FidlRequest{std::move(req)});
    }
  };
  if (!hci_->Running()) {
    complete_all(ZX_ERR_BAD_STATE);
    return;
  }
  auto state = GetActiveBoundDeviceState();
  if (!state) {
    complete_all(ZX_ERR_IO_NOT_PRESENT);
    return;
  }
  bool any_queued = false;
  for (auto& req : request.req()) {
    any_queued |= QueueRequestOnState(*state, usb::FidlRequest{std::move(req)});
  }
  if (!any_queued || !hci_->Running()) {
    return;
  }
  uint8_t slot = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (!hci_->Running() || state->IsDisconnecting() || !state->GetSlot() ||
        !transfer_ring_.active() || !hci_->IsDeviceStateInstalled(device_id_, state.get())) {
      return;
    }
    slot = state->GetSlot();
  }
  uint8_t index = static_cast<uint8_t>(XhciEndpointIndex(ep_addr()) - 1);
  hci_->RingDoorbell(slot, ep_addr() ? 2 + index : 1);
}

void Endpoint::CancelAll(CancelAllCompleter::Sync& completer) {
  if (!hci_->Running()) {
    completer.Reply(fit::as_error(ZX_ERR_BAD_STATE));
    return;
  }
  auto state = hci_->GetDeviceState(device_id_);
  if (!state) {
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (state->IsDisconnecting() || !state->GetSlot() || !transfer_ring_.active()) {
      completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
      return;
    }
  }
  auto status = hci_->UsbHciCancelAll(device_id_, ep_addr());
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  completer.Reply(fit::ok());
}

bool Endpoint::QueueRequestOnState(DeviceState& state, usb::RequestVariant request) {
  ZX_DEBUG_ASSERT(state.device_id() == device_id_);
  if (!hci_->Running()) {
    RequestComplete(ZX_ERR_BAD_STATE, 0, std::move(request));
    return false;
  }
  std::optional<usb::RequestVariant> pending_request(std::move(request));
  zx_status_t status = ZX_OK;
  {
    fbl::AutoLock transaction_lock(&state.transaction_lock());
    status = LockedQueue::QueueRequestLocked(*this, state, pending_request);
  }
  if (status != ZX_OK) {
    RequestComplete(status, 0, std::move(*pending_request));
    return false;
  }
  return true;
}

zx_status_t Endpoint::LockedQueue::QueueRequestLocked(Endpoint& ep, DeviceState& state,
                                                      std::optional<usb::RequestVariant>& request) {
  if (!ep.hci_->Running()) {
    return ZX_ERR_BAD_STATE;
  }
  if (!state.GetSlot() || state.IsDisconnecting() || !ep.transfer_ring_.active() ||
      !ep.hci_->IsDeviceStateInstalled(ep.device_id_, &state)) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  if (unlikely(ep.ep_addr() == 0)) {
    return ControlRequestQueueLocked(ep, state, request);
  }
  return NormalRequestQueueLocked(ep, state, request);
}

zx_status_t Endpoint::LockedQueue::ControlRequestQueueLocked(
    Endpoint& ep, DeviceState& state, std::optional<usb::RequestVariant>& request) {
  if (ep.transfer_ring_.stalled()) {
    return ZX_ERR_IO_REFUSED;
  }
  const auto setup_opt = GetSetup(*request);
  if (!setup_opt.has_value()) {
    return ZX_ERR_INVALID_ARGS;
  }
  const usb_setup_t setup_packet = *setup_opt;
  if (setup_packet.w_length > 0) {
    const auto req_len = GetRequestLength(*request);
    if (!req_len.has_value() || *req_len == 0) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (*req_len < setup_packet.w_length) {
      return ZX_ERR_BUFFER_TOO_SMALL;
    }
  }

  auto context = ep.transfer_ring_.AllocateContext();
  if (!context) {
    return ZX_ERR_NO_MEMORY;
  }
  TransferRing::State transaction;
  TRB* setup;
  zx_status_t status = ep.transfer_ring_.AllocateTRB(&setup, &transaction);
  if (status != ZX_OK) {
    ep.transfer_ring_.Restore(transaction);
    return status;
  }

  context->request.emplace(std::move(*request));
  request.reset();
  UsbRequestState pending_transfer;
  pending_transfer.context = std::move(context);
  pending_transfer.setup = setup;
  pending_transfer.transaction = transaction;
  auto rollback = fit::defer([&] {
    ep.transfer_ring_.Restore(transaction);
    request.emplace(std::move(*pending_transfer.context->request));
  });
  status = ep.ControlRequestAllocationPhase(&pending_transfer, setup_packet);
  if (status != ZX_OK) {
    return status;
  }
  status = ep.transfer_ring_.AllocateTRB(&pending_transfer.status_trb_ptr, nullptr);
  if (status != ZX_OK) {
    return status;
  }
  // Assign context before writing active cycle bits to Data or Status TRBs so any rollback
  // leaves every TRB on the ring inactive.
  status = ep.ControlRequestAssignContext(&pending_transfer, setup_packet);
  if (status != ZX_OK) {
    return status;
  }
  rollback.cancel();
  ep.ControlRequestStatusPhase(&pending_transfer, setup_packet);
  ep.ControlRequestDataPhase(&pending_transfer, setup_packet);
  ep.ControlRequestSetupPhase(&pending_transfer, setup_packet);
  ep.ControlRequestCommit(&pending_transfer);
  return ZX_OK;
}

zx_status_t Endpoint::ControlRequestAllocationPhase(UsbRequestState* state,
                                                    const usb_setup_t& setup) {
  state->setup_cycle = state->setup->status;
  state->setup->status = 0;
  if (setup.w_length > 0) {
    if (std::holds_alternative<Request>(*state->context->request)) {
      auto status = std::get<Request>(*state->context->request).PhysMap(hci_->bti());
      if (status != ZX_OK) {
        return status;
      }
    }

    auto iters = get_iter(*state->context->request, k64KiB);
    if (iters.is_error()) {
      return iters.error_value();
    }
    state->iters = std::move(iters.value());

    size_t pending_len = setup.w_length;
    TRB* current_trb = nullptr;
    for (const auto& iter : state->iters) {
      if (pending_len == 0) {
        break;
      }
      for (auto [paddr, len] : iter) {
        if (pending_len == 0 || !paddr) {
          break;
        }
        len = std::min(len, pending_len);
        if (!len) {
          continue;
        }
        pending_len -= len;
        state->packet_count++;
        TRB* prev = current_trb;
        zx_status_t trb_status = transfer_ring_.AllocateTRB(&current_trb, nullptr);
        if (trb_status != ZX_OK) {
          return trb_status;
        }
        static_assert(sizeof(TRB*) == sizeof(uint64_t));
        if (likely(prev)) {
          prev->ptr = reinterpret_cast<uint64_t>(current_trb);
        } else {
          state->first_trb = current_trb;
        }
      }
    }

    // Reject control requests whose Data stage has no buffer bytes or falls short of w_length.
    if (state->first_trb == nullptr) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (pending_len > 0) {
      return ZX_ERR_BUFFER_TOO_SMALL;
    }
  }
  return ZX_OK;
}

void Endpoint::ControlRequestStatusPhase(UsbRequestState* state, const usb_setup_t& setup) {
  state->interrupter = 0;
  bool status_in = true;
  // See table 4-7 in section 4.11.2.2
  if (state->first_trb && usb_request_is_in(setup.bm_request_type)) {
    status_in = false;
  }
  const uint32_t pcs = state->status_trb_ptr->status;
  state->status_trb_ptr->status = 0;
  auto* status_trb = static_cast<Status*>(state->status_trb_ptr);
  status_trb->set_DIRECTION(status_in).set_INTERRUPTER(state->interrupter).set_IOC(1);
  Control::FromTRB(state->status_trb_ptr)
      .set_Cycle(pcs)
      .set_Type(Control::Status)
      .ToTrb(state->status_trb_ptr);
}

void Endpoint::ControlRequestDataPhase(UsbRequestState* state, const usb_setup_t& setup) {
  // Data stage
  if (state->first_trb) {
    const uint8_t bm_request_type = setup.bm_request_type;
    size_t pending_len = setup.w_length;
    TRB* current = state->first_trb;
    for (const auto& iter : state->iters) {
      if (pending_len == 0) {
        break;
      }
      for (auto [paddr, len] : iter) {
        if (pending_len == 0 || !paddr) {
          break;
        }
        len = std::min(len, pending_len);
        if (!len) {
          continue;
        }
        pending_len -= len;
        state->packet_count--;
        TRB* next = reinterpret_cast<TRB*>(current->ptr);
        uint32_t pcs = current->status;
        current->status = 0;
        enum Control::Type type;
        if (current == state->first_trb) {
          state->first_cycle = (pcs != 0);
          type = Control::Data;
          ControlData* data = reinterpret_cast<ControlData*>(current);
          // Control transfers always get interrupter 0 (we consider those to be low-priority)
          // TODO(https://fxbug.dev/42109334): Change bus snooping options based on input from
          // higher-level drivers.
          data->set_CHAIN(next != nullptr)
              .set_DIRECTION(usb_request_is_in(bm_request_type))
              .set_INTERRUPTER(0)
              .set_LENGTH(len)
              .set_SIZE(state->packet_count)
              .set_ISP(true)
              .set_NO_SNOOP(!hci_->HasCoherentCache());
        } else {
          type = Control::Normal;
          Normal* data = reinterpret_cast<Normal*>(current);
          data->set_CHAIN(next != nullptr)
              .set_INTERRUPTER(0)
              .set_LENGTH(len)
              .set_SIZE(state->packet_count)
              .set_ISP(true)
              .set_NO_SNOOP(!hci_->HasCoherentCache());
        }
        current->ptr = paddr;
        Control::FromTRB(current).set_Cycle(pcs).set_Type(type).ToTrb(current);
        current = next;
      }
    }
    ZX_DEBUG_ASSERT(pending_len == 0);
  }
}

void Endpoint::ControlRequestSetupPhase(UsbRequestState* state, const usb_setup_t& setup) {
  // Per USB 2.0 Sections 8.5.3 and 9.3 (Table 9-2) and Intel xHCI 1.2 Section 4.11.2.2
  // (Table 4-7) and Section 6.4.1.2.1 (Table 6-26), control transfers with no Data stage
  // (wLength == 0, so state->first_trb == nullptr) must set Setup Stage TRB Transfer Type (TRT)
  // to 0 (No Data Stage) rather than OUT (2) or IN (3). See:
  // https://www.usb.org/document-library/usb-20-specification
  // https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf
  memcpy(&state->setup->ptr, &setup, sizeof(setup));
  Setup* setup_trb = reinterpret_cast<Setup*>(state->setup);
  uint32_t trt = Setup::NoDataStage;
  if (state->first_trb != nullptr) {
    trt = usb_request_is_in(setup.bm_request_type) ? Setup::IN : Setup::OUT;
  }
  setup_trb->set_INTERRUPTER(state->interrupter).set_length(8).set_IDT(1).set_TRT(trt);
}

zx_status_t Endpoint::ControlRequestAssignContext(UsbRequestState* state,
                                                  const usb_setup_t& setup) {
  if (!hci_->HasCoherentCache() && setup.w_length > 0) {
    if (std::holds_alternative<Request>(*state->context->request)) {
      if (auto* req = std::get<Request>(*state->context->request).request()) {
        const size_t flush_length = std::min<size_t>(req->header.length, setup.w_length);
        if (flush_length > 0) {
          usb_request_cache_flush_invalidate(req, 0, flush_length);
        }
      }
    } else {
      auto& fidl_req = std::get<usb::FidlRequest>(*state->context->request);
      const size_t flush_length = std::min<size_t>(fidl_req.length(), setup.w_length);
      if (flush_length > 0) {
        zx_status_t status = fidl_req.CacheFlushInvalidate(
            [this](const auto& vmo_id) { return GetMapped(vmo_id); }, 0, flush_length);
        if (status != ZX_OK) {
          fdf::warn("ControlRequestAssignContext CacheFlushInvalidate failed: {}",
                    zx_status_get_string(status));
        }
      }
    }
  }
  return transfer_ring_.AssignContext(state->status_trb_ptr, state->context, state->first_trb,
                                      state->setup);
}

void Endpoint::ControlRequestCommit(UsbRequestState* state) {
  // Start the transaction!
  if (!hci_->HasCoherentState()) {
    // Flush Data, Status, and Setup payload bytes (with Setup cycle still inactive) before
    // activating the Setup TRB cycle bit.
    if (state->first_trb != nullptr) {
      transfer_ring_.CommitTransaction({.trbs = state->first_trb, .pcs = state->first_cycle});
    } else {
      zx_cache_flush(state->status_trb_ptr, sizeof(TRB), ZX_CACHE_FLUSH_DATA);
    }
    zx_cache_flush(state->setup, sizeof(TRB), ZX_CACHE_FLUSH_DATA);
  }
  // Order prior Setup, Data, and Status TRB field writes before activating the Setup TRB cycle bit.
  DataMemoryBarrier();
  Control::FromTRB(state->setup)
      .set_Type(Control::Setup)
      .set_Cycle(state->setup_cycle)
      .ToTrb(state->setup);
  transfer_ring_.CommitTransaction(state->transaction);
}

zx::result<Endpoint::IsochParams> Endpoint::ComputeIsochParams(size_t total_len,
                                                               uint32_t max_packet_size,
                                                               uint32_t burst_size,
                                                               bool is_superspeed) {
  ZX_DEBUG_ASSERT(total_len > 0 && max_packet_size > 0);
  // xHCI 1.2 Section 6.2.3.4 (Table 6-9) limits Max Burst Size to 0..15 (burst_size 1..16).
  if (burst_size == 0 || burst_size > 16) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  // Compute Isochronous TDPC, TBC, and TLBPC per xHCI 1.2 Section 4.11.2.3.
  const uint64_t tdpc = 1 + ((static_cast<uint64_t>(total_len) - 1) / max_packet_size);
  if (tdpc > UINT32_MAX) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  uint64_t tbc = 0;
  uint64_t tlbpc = 0;
  if (is_superspeed) {
    tbc = (tdpc - 1) / burst_size;
    tlbpc = (tdpc - 1) % burst_size;
  } else {
    // Keep TBC at 0 for USB 2.0 (FS/HS) endpoints and clamp TLBPC to burst_size - 1 so
    // existing callers with oversized request buffers do not overflow hwreg or wrap modulo.
    tbc = 0;
    tlbpc = std::min<uint64_t>(tdpc, burst_size) - 1;
  }
  // Guard the 2-bit TBC and 4-bit TLBPC TRB fields before writing hwreg setters.
  if (tbc > 3 || tlbpc > 15) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  return zx::ok(IsochParams{
      .packet_count = static_cast<uint32_t>(tdpc),
      .tbc = static_cast<uint32_t>(tbc),
      .tlbpc = static_cast<uint32_t>(tlbpc),
  });
}

zx_status_t Endpoint::LockedQueue::NormalRequestQueueLocked(
    Endpoint& ep, DeviceState& state, std::optional<usb::RequestVariant>& request) {
  UsbRequestState pending_transfer;
  const uint8_t ep_index = XhciEndpointIndex(ep.ep_addr());
  if (ep.transfer_ring_.stalled()) {
    return ZX_ERR_IO_REFUSED;
  }
  if (!state.GetInputContext()) {
    return ZX_ERR_IO_NOT_PRESENT;
  }

  const auto req_len = GetRequestLength(*request);
  if (!req_len.has_value() || *req_len == 0 || *req_len > UINT32_MAX) {
    return ZX_ERR_INVALID_ARGS;
  }

  auto load_and_validate_isoch_context =
      [&]() __TA_REQUIRES(state.transaction_lock()) -> zx_status_t {
    if (!state.GetInputContext()) {
      return ZX_ERR_IO_NOT_PRESENT;
    }
    const dma_buffer::PagedBuffer& input_context = *state.GetInputContext();
    const EndpointContext endpoint_context =
        ReadEndpointContext(input_context, ep.hci_->slot_size_bytes(), ep_index);
    pending_transfer.burst_size = endpoint_context.MaxBurstSize() + 1;
    pending_transfer.max_packet_size = endpoint_context.MAX_PACKET_SIZE();
    // Isoc endpoints of the default interface (i.e. b_alternate_setting=0) are required to have
    // a w_max_packet_size=0 to prevent enumerated devices from reserving bandwidth by default.
    // Reject any request for a zero-length pipe as invalid (see USB 2.0 spec. 5.6.2).
    if (pending_transfer.max_packet_size == 0) {
      return ZX_ERR_INVALID_ARGS;
    }
    // Read device speed directly from the Input Context under transaction_lock().
    const SlotContext slot_context = ReadSlotContext(input_context, ep.hci_->slot_size_bytes());
    const bool is_superspeed =
        slot_context.SPEED() >= fidl::ToUnderlying(fdescriptor::UsbSpeed::kSuper);
    // Validate Isoch TBC and TLBPC bounds before sleeping or allocating ring TRBs so an invalid
    // request never leaves active cycle bits on Link or padding NOP TRBs.
    auto isoch_params = ComputeIsochParams(*req_len, pending_transfer.max_packet_size,
                                           pending_transfer.burst_size, is_superspeed);
    if (isoch_params.is_error()) {
      return isoch_params.error_value();
    }
    pending_transfer.isoch_params = isoch_params.value();
    return ZX_OK;
  };

  const bool is_isoch = ep.transfer_ring_.IsIsochronous();
  std::optional<uint64_t> frame_id;
  if (is_isoch) {
    frame_id = GetFrameId(*request);
    if (!frame_id.has_value()) {
      return ZX_ERR_INVALID_ARGS;
    }
    zx_status_t status = load_and_validate_isoch_context();
    if (status != ZX_OK) {
      return status;
    }

    const uint64_t initial_token = ep.transfer_ring_.token();
    // Release the lock while sleeping to avoid blocking other operations.
    state.transaction_lock().Release();
    status = ep.WaitForIsochronousReady(*frame_id);
    state.transaction_lock().Acquire();
    if (status != ZX_OK) {
      return status;
    }

    // Re-verify endpoint and ring state after re-acquiring transaction_lock().
    if (!ep.hci_->Running()) {
      return ZX_ERR_BAD_STATE;
    }
    if (state.IsDisconnecting() || !state.GetSlot() || !ep.transfer_ring_.active() ||
        !ep.hci_->IsDeviceStateInstalled(ep.device_id_, &state)) {
      return ZX_ERR_IO_NOT_PRESENT;
    }
    if (ep.transfer_ring_.stalled()) {
      return ZX_ERR_IO_REFUSED;
    }
    if (ep.transfer_ring_.token() != initial_token) {
      return ZX_ERR_CANCELED;
    }
    if (!ep.transfer_ring_.IsIsochronous()) {
      return ZX_ERR_BAD_STATE;
    }
    status = load_and_validate_isoch_context();
    if (status != ZX_OK) {
      return status;
    }
  }

  pending_transfer.context = ep.transfer_ring_.AllocateContext();
  if (!pending_transfer.context) {
    return ZX_ERR_NO_MEMORY;
  }
  pending_transfer.context->request.emplace(std::move(*request));
  request.reset();

  // Start the transaction
  pending_transfer.transaction = ep.transfer_ring_.SaveState();
  auto restore_request = fit::defer([&] {
    ep.transfer_ring_.Restore(pending_transfer.transaction);
    request.emplace(std::move(*pending_transfer.context->request));
  });
  zx_status_t status = ep.StartNormalTransaction(
      &pending_transfer, *req_len, static_cast<uint8_t>(state.GetInterrupterTarget()));
  if (status != ZX_OK) {
    return status;
  }
  // Assign context before writing active cycle bits to NOP or trailing transfer TRBs so any
  // rollback leaves every TRB on the ring inactive.
  status = ep.AssignNormalContext(&pending_transfer);
  if (status != ZX_OK) {
    return status;
  }
  restore_request.cancel();
  // Continue and commit the transaction -- starting the actual transfer.
  ep.ContinueNormalTransaction(&pending_transfer, frame_id);
  ep.CommitNormalTransaction(&pending_transfer);
  return ZX_OK;
}

zx_status_t Endpoint::WaitForIsochronousReady(uint64_t target_frame) {
  // Cannot schedule more than 895 ms into the future per section 4.11.2.5
  // in the xHCI specification (revision 1.2)
  constexpr int kMaxSchedulingInterval = 895;
  if (target_frame) {
    if (!hci_->Running()) {
      return ZX_ERR_BAD_STATE;
    }
    uint64_t frame = hci_->UsbHciGetCurrentFrame();
    while (static_cast<int32_t>(target_frame - frame) > kMaxSchedulingInterval) {
      uint32_t time = static_cast<uint32_t>((target_frame - frame) - kMaxSchedulingInterval);
      zx::nanosleep(zx::deadline_after(zx::msec(time)));
      if (!hci_->Running()) {
        return ZX_ERR_BAD_STATE;
      }
      frame = hci_->UsbHciGetCurrentFrame();
    }

    if (target_frame < frame) {
      return ZX_ERR_IO_MISSED_DEADLINE;
    }
  }
  return ZX_OK;
}

zx_status_t Endpoint::StartNormalTransaction(UsbRequestState* state, size_t req_len,
                                             uint8_t interrupter_target) {
  size_t packet_count = 0;

  // Normal transfer
  if (std::holds_alternative<Request>(*state->context->request)) {
    auto status = std::get<Request>(*state->context->request).PhysMap(hci_->bti());
    if (status != ZX_OK) {
      return status;
    }
  }
  size_t pending_len = req_len;
  uint32_t total_len = 0;
  auto iters = get_iter(*state->context->request, k64KiB);
  if (iters.is_error()) {
    return iters.error_value();
  }
  state->iters = std::move(iters.value());

  for (const auto& iter : state->iters) {
    if (pending_len == 0) {
      break;
    }
    for (auto [paddr, len] : iter) {
      if (pending_len == 0 || !paddr) {
        break;
      }
      len = std::min(len, pending_len);
      if (!len) {
        continue;
      }
      pending_len -= len;
      total_len += static_cast<uint32_t>(len);
      packet_count++;
    }
  }

  if (packet_count == 0 || total_len == 0) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (pending_len) {
    // Something doesn't add up here....
    return ZX_ERR_BAD_STATE;
  }
  // Allocate contiguous memory
  auto contig_trb_info = transfer_ring_.AllocateContiguous(packet_count);
  if (contig_trb_info.is_error()) {
    return contig_trb_info.error_value();
  }
  state->info = contig_trb_info.value();
  state->total_len = total_len;
  state->packet_count = packet_count;
  state->first_cycle = state->info.first()[0].status;
  state->first_trb = state->info.first().data();
  state->last_trb = state->info.trbs.data() + (packet_count - 1);
  state->interrupter = interrupter_target;

  return ZX_OK;
}

zx_status_t Endpoint::AssignNormalContext(UsbRequestState* state) {
  DataMemoryBarrier();
  if (!hci_->HasCoherentCache()) {
    if (std::holds_alternative<Request>(*state->context->request)) {
      if (auto* req = std::get<Request>(*state->context->request).request()) {
        usb_request_cache_flush_invalidate(req, 0, req->header.length);
      }
    } else {
      auto& fidl_req = std::get<usb::FidlRequest>(*state->context->request);
      if (fidl_req.length() > 0) {
        zx_status_t status =
            fidl_req.CacheFlushInvalidate([this](const auto& vmo_id) { return GetMapped(vmo_id); });
        if (status != ZX_OK) {
          fdf::warn("AssignNormalContext CacheFlushInvalidate failed: {}",
                    zx_status_get_string(status));
        }
      }
    }
  }
  return transfer_ring_.AssignContext(state->last_trb, state->context, state->first_trb);
}

void Endpoint::ContinueNormalTransaction(UsbRequestState* state, std::optional<uint64_t> frame_id) {
  // Data stage
  for (TRB& nop_trb : state->info.nop) {
    bool producer_cycle_state = nop_trb.status;
    bool cycle = (&nop_trb == state->first_trb) ? !producer_cycle_state : producer_cycle_state;
    nop_trb.status = 0;
    Control::FromTRB(&nop_trb).set_Cycle(cycle).ToTrb(&nop_trb);
  }
  ZX_DEBUG_ASSERT(state->first_trb != nullptr);
  const bool is_isoch = transfer_ring_.IsIsochronous();
  const IsochParams& isoch = state->isoch_params;
  // TD Size: packets remaining in the TD after this TRB (0 on the last TRB), clamped to 31
  // per xHCI 1.2 Section 4.11.2.4 so the 5-bit hwreg setter never overflows.
  const auto compute_isoch_td_size = [isoch_packet_count = isoch.packet_count,
                                      packet_size = state->max_packet_size](
                                         bool is_last, size_t transferred) -> uint32_t {
    if (is_last) {
      return 0;
    }
    constexpr uint32_t kMaxTdSize = 31;
    const uint32_t remaining =
        isoch_packet_count - static_cast<uint32_t>(transferred / packet_size);
    return std::min(remaining, kMaxTdSize);
  };
  size_t pending_len = state->total_len;
  size_t bytes_transferred = 0;
  TRB* current = state->info.trbs.data();
  for (const auto& iter : state->iters) {
    if (pending_len == 0) {
      break;
    }
    for (auto [paddr, len] : iter) {
      if (pending_len == 0 || !paddr) {
        break;
      }
      len = std::min(len, pending_len);
      if (!len) {
        continue;
      }
      pending_len -= len;
      bytes_transferred += len;
      state->packet_count--;
      TRB* next = current + 1;
      if (next == state->last_trb + 1) {
        next = nullptr;
      }
      uint32_t pcs = current->status;
      current->status = 0;
      enum Control::Type type;
      if (is_isoch && (current == state->info.trbs.data())) {
        ZX_DEBUG_ASSERT(frame_id.has_value());
        ZX_DEBUG_ASSERT(isoch.tbc <= 3 && isoch.tlbpc <= 15);
        // Force direct mode as workaround for USB audio latency issue.
        type = Control::Isoch;
        Isoch* data = reinterpret_cast<Isoch*>(current);
        data->set_CHAIN(next != nullptr)
            .set_SIA(*frame_id == 0)
            .set_TLBPC(isoch.tlbpc)
            .set_FrameID(*frame_id % 2048)
            .set_TBC(isoch.tbc)
            .set_INTERRUPTER(state->interrupter)
            .set_LENGTH(len)
            .set_SIZE(compute_isoch_td_size(next == nullptr, bytes_transferred))
            .set_NO_SNOOP(!hci_->HasCoherentCache())
            .set_IOC(next == nullptr)
            .set_ISP(true);
      } else {
        type = Control::Normal;
        Normal* data = reinterpret_cast<Normal*>(current);
        const size_t td_size = is_isoch ? compute_isoch_td_size(next == nullptr, bytes_transferred)
                                        : state->packet_count;
        data->set_CHAIN(next != nullptr)
            .set_INTERRUPTER(state->interrupter)
            .set_LENGTH(len)
            .set_SIZE(td_size)
            .set_NO_SNOOP(!hci_->HasCoherentCache())
            .set_IOC(next == nullptr)
            .set_ISP(true);
      }

      current->ptr = paddr;
      Control::FromTRB(current)
          .set_Cycle(unlikely(current == state->first_trb) ? !pcs : pcs)
          .set_Type(type)
          .ToTrb(current);
      current = next;
    }
  }
  ZX_DEBUG_ASSERT(pending_len == 0);
  ZX_DEBUG_ASSERT(state->packet_count == 0);
}

void Endpoint::CommitNormalTransaction(UsbRequestState* state) {
  if (!hci_->HasCoherentState()) {
    if (!state->info.nop.empty()) {
      zx_cache_flush(state->info.nop.data(), state->info.nop.size_bytes(), ZX_CACHE_FLUSH_DATA);
    }
    zx_cache_flush(state->info.trbs.data(), state->info.trbs.size_bytes(), ZX_CACHE_FLUSH_DATA);
  }
  DataMemoryBarrier();
  Control::FromTRB(state->first_trb).set_Cycle(state->first_cycle).ToTrb(state->first_trb);

  transfer_ring_.CommitTransaction(state->transaction);
}

}  // namespace usb_xhci
