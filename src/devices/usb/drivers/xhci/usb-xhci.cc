// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/usb-xhci.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <lib/ddk/metadata.h>
#include <lib/ddk/platform-defs.h>
#include <lib/driver/component/cpp/driver_export.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/pci/cpp/pci.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fpromise/promise.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <lib/trace/event.h>
#include <lib/zx/bti.h>
#include <lib/zx/clock.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <threads.h>
#include <unistd.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls-next.h>
#include <zircon/syscalls.h>
#include <zircon/types.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <limits>
#include <memory>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/alloc_checker.h>
#include <fbl/intrusive_double_list.h>
#include <usb/descriptors.h>
#include <usb/usb-request.h>

#include "src/devices/usb/drivers/xhci/registers.h"
#include "src/devices/usb/drivers/xhci/xhci-context.h"
#include "src/devices/usb/drivers/xhci/xhci-enumeration.h"

namespace usb_xhci {
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace {

uint32_t kMicroframesPerFrame = 8;  // Per 3.2 spec, 1 frame is 1 ms, 1 microframe is 125 us.

// Obtains the slot index for a specified endpoint.
uint32_t Log2(uint32_t value) { return 31 - __builtin_clz(value); }

uint32_t RoundUp(uint32_t dividend, uint32_t divisor) { return 1 + (dividend - 1) / divisor; }

bool IsValidUsbSpeed(usb_speed_t speed) {
  switch (static_cast<fdescriptor::UsbSpeed>(speed)) {
    case fdescriptor::UsbSpeed::kFull:
    case fdescriptor::UsbSpeed::kLow:
    case fdescriptor::UsbSpeed::kHigh:
    case fdescriptor::UsbSpeed::kSuper:
    case fdescriptor::UsbSpeed::kEnhancedSuper:
      return true;
    default:
      return false;
  }
}

Endpoint* GetEndpointForAddressLocked(DeviceState& state, uint8_t ep_address)
    __TA_REQUIRES(state.transaction_lock()) {
  ZX_DEBUG_ASSERT(UsbXhci::IsValidEndpointAddress(ep_address));
  return ep_address ? state.TryGetEndpoint(XhciEndpointIndex(ep_address) - 1)
                    : &state.GetEndpoint();
}

fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TakeCancelableTrbsLocked(
    DeviceState& state, Endpoint* ep, Endpoint::ScopedTransferCompletion& guard)
    __TA_REQUIRES(state.transaction_lock()) {
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> trbs;
  if (ep && ep->transfer_ring().active()) {
    trbs = ep->transfer_ring().TakePendingTRBs();
    if (!trbs.is_empty()) {
      guard = ep->BeginTransferCompletion();
    }
  }
  return trbs;
}

void CompleteCanceledTrbs(Endpoint* ep, fbl::DoublyLinkedList<std::unique_ptr<TRBContext>>& trbs) {
  ZX_DEBUG_ASSERT(ep != nullptr || trbs.is_empty());
  for (auto& trb : trbs) {
    if (trb.request.has_value()) {
      ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(*trb.request));
    }
  }
}

uint32_t MaxActiveContextEntriesLocked(DeviceState& state, uint8_t exclude_index)
    __TA_REQUIRES(state.transaction_lock()) {
  for (uint8_t i = kMaxEndpoints - 2; i >= 1; --i) {
    if (i == exclude_index) {
      continue;
    }
    if (Endpoint* ep = state.TryGetEndpoint(i - 1); ep && ep->transfer_ring().active()) {
      return i + 1;
    }
  }
  return 1;
}

void RestoreEnableEndpointInputContext(const dma_buffer::PagedBuffer& input_context,
                                       size_t slot_size_bytes, uint8_t index,
                                       uint32_t context_entries) {
  WriteInputControlContext(input_context, {.drop_flags = 0, .add_flags = 0});
  const EndpointContext cleared_ep = {};
  WriteEndpointContext(input_context, slot_size_bytes, index, cleared_ep);
  SlotContext slot_context = ReadSlotContext(input_context, slot_size_bytes);
  slot_context.set_CONTEXT_ENTRIES(context_entries);
  WriteSlotContext(input_context, slot_size_bytes, slot_context);
  // Order uncached InputContext rollback before releasing transaction_lock().
  DataMemoryBarrier();
}

// Computes the interval value for a specified endpoint.
int ComputeInterval(const usb_endpoint_descriptor_t* ep, usb_speed_t speed) {
  uint8_t interval = ep->b_interval;
  if (usb_ep_is_ctrl(ep) || usb_ep_is_bulk(ep)) {
    if (speed == fdescriptor::UsbSpeed::kHigh) {
      interval = std::clamp(interval, static_cast<uint8_t>(1), static_cast<uint8_t>(16));
      return Log2(interval);
    } else {
      return 0;
    }
  }

  // now we deal with interrupt and isochronous endpoints
  // first make sure bInterval is in legal range
  // See table 6-12 in xHCI specification section 6.2.3.6
  if (usb_ep_is_int(ep) &&
      (speed == fdescriptor::UsbSpeed::kLow || speed == fdescriptor::UsbSpeed::kFull)) {
    interval = static_cast<uint8_t>(std::clamp(static_cast<int>(interval), 1, 255));
  } else {
    interval = static_cast<uint8_t>(std::clamp(static_cast<int>(interval), 1, 16));
  }

  switch (static_cast<fdescriptor::UsbSpeed>(speed)) {
    case fdescriptor::UsbSpeed::kLow:
      return Log2(interval) + 3;  // + 3 to convert 125us to 1ms
    case fdescriptor::UsbSpeed::kFull:
      if (usb_ep_is_isoch(ep)) {
        return (interval - 1) + 3;
      } else {
        return Log2(interval) + 3;
      }
    case fdescriptor::UsbSpeed::kSuper:
    case fdescriptor::UsbSpeed::kHigh:
      return interval - 1;
    default:
      return 0;
  }
}

}  // namespace

bool UsbXhci::Running() const { return running_; }

void UsbXhci::RingDoorbell(uint8_t slot, uint8_t target) {
  DOORBELL::Get(doorbell_offset_, slot).FromValue(0).set_Target(target).WriteTo(&mmio_.value());
}

uint16_t UsbXhci::InterrupterMapping() {
  // No inactive interrupters. Find one with least pressure.
  uint16_t idx = 0;
  size_t min_pressure = interrupter(0).ring().GetPressure();
  for (uint16_t i = 0; i < interrupters_.size(); i++) {
    if (!interrupter(i).active()) {
      continue;
    }
    size_t pressure = interrupter(i).ring().GetPressure();
    if (min_pressure < pressure) {
      idx = i;
      min_pressure = pressure;
    }
  }
  return idx;
}

fpromise::promise<void, zx_status_t> UsbXhci::Timeout(uint16_t target_interrupter,
                                                      zx::time deadline) {
  return interrupter(target_interrupter).Timeout(deadline);
}

zx_status_t UsbXhci::PostDelayedTask(uint16_t target_interrupter, zx::time deadline,
                                     fit::closure task) {
  if (target_interrupter >= interrupters_.size()) {
    return ZX_ERR_INVALID_ARGS;
  }
  return interrupter(target_interrupter).PostDelayedTask(deadline, std::move(task));
}

fpromise::promise<void, zx_status_t> UsbXhci::DisableSlotCommand(uint32_t slot_id) {
  auto state = slot_id > 0 ? GetDeviceState(slot_id - 1) : nullptr;
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    // TODO(https://fxbug.dev/42067447): Use and test appropriate result status.
    return fpromise::make_error_promise<zx_status_t>(ZX_OK);
  }
  return DisableSlotCommand(*state, state);
}

std::vector<fbl::RefPtr<DeviceState>> UsbXhci::CollectDisconnectSubtree(
    fbl::RefPtr<DeviceState> root) {
  std::vector<fbl::RefPtr<DeviceState>> targets;
  std::vector<bool> visited(max_slots_ + 1, false);
  targets.push_back(root);
  if (root->device_id() <= max_slots_) {
    visited[root->device_id()] = true;
  }

  // The vector is modified in the loop, avoid ranged-for loop here.
  size_t idx = 0;
  while (idx < targets.size()) {
    fbl::RefPtr<DeviceState> cur = targets[idx++];
    std::vector<uint8_t> child_ids;
    {
      fbl::AutoLock _(&cur->transaction_lock());
      cur->Disconnect();
      if (auto& hub = cur->GetHubLocked(); hub.has_value()) {
        for (std::optional<uint8_t>& entry : hub->port_to_device) {
          std::optional<uint8_t> child_id_opt = std::exchange(entry, std::nullopt);
          if (child_id_opt.has_value() && IsValidDeviceId(*child_id_opt) &&
              !visited[*child_id_opt]) {
            visited[*child_id_opt] = true;
            child_ids.push_back(*child_id_opt);
          }
        }
      }
    }
    for (uint8_t child_id : child_ids) {
      if (fbl::RefPtr<DeviceState> child = GetDeviceState(child_id)) {
        targets.push_back(std::move(child));
      }
    }
  }
  return targets;
}

bool UsbXhci::DrainDeviceTransferRings(const fbl::RefPtr<DeviceState>& state) {
  auto drain_endpoint = [&](std::optional<uint8_t> ep_index) {
    Endpoint::ScopedTransferCompletion completion_guard;
    fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> trbs;
    Endpoint* ep = nullptr;
    {
      fbl::AutoLock _(&state->transaction_lock());
      ep = ep_index.has_value() ? state->TryGetEndpoint(*ep_index) : &state->GetEndpoint();
      if (!ep) {
        return false;
      }
      trbs = ep->transfer_ring().TakePendingTRBs();
      if (!trbs.is_empty()) {
        completion_guard = ep->BeginTransferCompletion();
      }
    }
    for (auto& trb : trbs) {
      if (trb.request.has_value()) {
        ep->RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0, std::move(*trb.request));
      }
    }
    return !trbs.is_empty();
  };
  bool drained = false;
  for (uint8_t i = 0; i < kMaxEndpoints; ++i) {
    drained |= drain_endpoint(i);
  }
  drained |= drain_endpoint(std::nullopt);
  return drained;
}

// Caller must confirm IsControllerHalted() or a ZX_OK DisableSlotCommand()
// and issue BarrierBeforeRelease() before draining. clear_dcbaa requires
// IsControllerHalted() and no prior ZX_OK DisableSlotCommand() (a running
// xHC may read the entry, and a disabled slot may already be reused).
void UsbXhci::DrainAndResetDeviceOnInterrupter(const fbl::RefPtr<DeviceState>& state,
                                               bool clear_dcbaa) {
  if (clear_dcbaa) {
    fbl::AutoLock _(&state->transaction_lock());
    ClearDcbaaEntryIfMatches(state->GetSlot(), DcbaaClearPolicy::kContextPinned,
                             state->GetDeviceContextPhysLocked());
  }
  (void)DrainDeviceTransferRings(state);
  state->ResetHci();
}

bool UsbXhci::DrainDisabledSubtree(
    const std::vector<fbl::RefPtr<DeviceState>>& targets,
    const fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>& results,
    std::string_view context, std::vector<fbl::RefPtr<DeviceState>>* removable_downstream,
    zx_status_t* root_error) {
  auto disable_status = [&](size_t i) -> zx_status_t {
    if (!results.is_ok() || i >= results.value().size()) {
      return ZX_ERR_IO;
    }
    return results.value()[i].is_ok() ? ZX_OK : results.value()[i].error();
  };
  auto get_slot = [](const fbl::RefPtr<DeviceState>& state) -> uint8_t {
    fbl::AutoLock _(&state->transaction_lock());
    return state->GetSlot();
  };

  bool any_slot_disabled = false;
  for (size_t i = 0; i < targets.size(); ++i) {
    const zx_status_t err = disable_status(i);
    if (err == ZX_OK) {
      any_slot_disabled = true;
      continue;
    }
    const uint8_t slot = get_slot(targets[i]);
    if (err == ZX_ERR_IO_NOT_PRESENT && running_ && IsHaltedOrStopping()) {
      // Hardware stopped or was surprise-removed while the driver is still active; transition
      // through Shutdown() so pending requests drain once HCHalted asserts and the controller node
      // is removed.
      fdf::warn(
          "DisableSlotCommand aborted during {} for device {} (slot {}) because controller "
          "stopped ({}); shutting down",
          context, targets[i]->device_id(), slot, zx_status_get_string(err));
      Shutdown(ZX_ERR_IO_NOT_PRESENT);
    } else if (err != ZX_ERR_IO_NOT_PRESENT) {
      fdf::warn("DisableSlotCommand failed during {} for device {} (slot {}): {}", context,
                targets[i]->device_id(), slot, zx_status_get_string(err));
    }
  }

  bool root_drained = false;
  *root_error = ZX_OK;
  const bool controller_halted = IsControllerHalted();
  if (controller_halted || any_slot_disabled) {
    // Order prior halt or disable observation to completion before clearing
    // dcbaa_[slot], completing requests, or unpinning rings.
    BarrierBeforeRelease();
  }
  for (size_t i = 0; i < targets.size(); ++i) {
    const zx_status_t err = disable_status(i);
    const bool slot_disabled = err == ZX_OK;
    if (controller_halted || slot_disabled) {
      DrainAndResetDeviceOnInterrupter(targets[i], /*clear_dcbaa=*/!slot_disabled);
      ClearDeviceStateIfMatches(targets[i]->device_id(), targets[i].get());
      if (i == 0) {
        root_drained = true;
      } else {
        removable_downstream->push_back(targets[i]);
      }
    } else {
      const uint8_t slot = get_slot(targets[i]);
      if (running_) {
        fdf::error(
            "Skipping drain and bus RemoveDevice for device {} (slot {}) during {}: controller is "
            "still running after DisableSlotCommand failed ({})",
            targets[i]->device_id(), slot, context, zx_status_get_string(err));
      } else {
        fdf::warn(
            "Deferring drain for device {} (slot {}) during {}: controller has not halted after "
            "DisableSlotCommand failed ({})",
            targets[i]->device_id(), slot, context, zx_status_get_string(err));
      }
      if (i == 0) {
        *root_error = err;
      }
    }
  }
  if (targets.empty()) {
    *root_error = ZX_ERR_IO_NOT_PRESENT;
  }
  return root_drained;
}

zx_status_t UsbXhci::RemoveSubtreeFromBusOnDdkDispatcher(
    const fbl::RefPtr<DeviceState>& root,
    const std::vector<fbl::RefPtr<DeviceState>>& removable_downstream, zx_status_t root_error) {
  if (!running_ || !IsBusConnected()) {
    return ZX_OK;
  }

  auto remove_if_added = [this](const fbl::RefPtr<DeviceState>& state) -> zx_status_t {
    bool added = false;
    {
      fbl::AutoLock _(&state->transaction_lock());
      added = state->TakeBusDeviceAddedForRemovalLocked();
    }
    if (!added || !running_) {
      return ZX_OK;
    }

    BusClient bus = SnapshotBusClient();
    if (!IsBusClientOpen(bus)) {
      if (bus) {
        ClearBusClientIfMatching(bus);
      }
      return ZX_OK;
    }

    auto result = (*bus)->RemoveDevice({{.device_id = state->device_id()}});
    if (result.is_ok()) {
      return ZX_OK;
    }

    const auto& err = result.error_value();
    if (err.is_framework_error()) {
      // Peer closure indicates usb-bus has unbound; drop the stale client and treat removal as
      // complete.
      if (err.framework_error().is_peer_closed()) {
        fdf::debug("xhci: bus UsbHciInterface closed during RemoveDevice({})", state->device_id());
        ClearBusClientIfMatching(bus);
        return ZX_OK;
      }
      return err.framework_error().status();
    }

    return err.domain_error();
  };

  for (const fbl::RefPtr<DeviceState>& t : removable_downstream) {
    zx_status_t status = remove_if_added(t);
    if (status != ZX_OK) {
      fdf::error("Failed to remove downstream device {}: {}", t->device_id(),
                 zx_status_get_string(status));
    }
  }

  if (!root) {
    return root_error;
  }
  return remove_if_added(root);
}

fpromise::promise<void, zx_status_t> UsbXhci::DisableSlotCommand(
    DeviceState& state, fbl::RefPtr<DeviceState> keep_alive) {
  ZX_ASSERT(!keep_alive || keep_alive.get() == &state);
  uint8_t slot = 0;
  uint8_t port = 0;
  zx_paddr_t expected_dcbaa = 0;
  bool connected_to_hub = false;
  {
    fbl::AutoLock lock(&state.transaction_lock());
    if (!state.IsValid()) {
      fdf::error("DisableSlotCommand state is not valid");
      state.Disconnect();
      state.slot_disabled_.Signal();
      // TODO(https://fxbug.dev/42067447): Use and test appropriate result status.
      return fpromise::make_error_promise<zx_status_t>(ZX_OK);
    }
    state.Disconnect();
    if (state.ExchangeSlotDisableStarted()) {
      // A Disable Slot command has already been issued for this slot.
      if (std::optional<zx_status_t> status = state.SlotDisableStatusLocked(); status.has_value()) {
        if (*status != ZX_OK) {
          return fpromise::make_error_promise<zx_status_t>(*status);
        }
        return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
      }
      // Per Intel xHCI 1.2 Specification Sections 4.6.4 ("Disable Slot") and 6.1 ("Device
      // Context Base Address Array",
      // https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf),
      // concurrent callers must wait for the in-flight Disable Slot command to complete before
      // unpinning transfer rings or releasing Device Context structures referenced by the DCBAA.
      // Even during shutdown (!running_), waiters stay queued until the initiator completes after
      // the controller halts and pending commands are aborted so dcbaa_[slot] and DMA buffers are
      // never released while the xHC may still access them.
      if (!keep_alive) {
        return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
      }
      fpromise::bridge<void, zx_status_t> bridge;
      state.AddSlotDisableWaiterLocked(std::move(bridge.completer));
      lock.release();
      return bridge.consumer.promise()
          .then([keep_alive = std::move(keep_alive)](fpromise::result<void, zx_status_t>& result)
                    -> fpromise::result<void, zx_status_t> { return result; })
          .box();
    }
    slot = state.GetSlot();
    port = state.GetPort();
    expected_dcbaa = state.GetDeviceContextPhysLocked();
    // A hub attached directly to a root hub port also has HubInfo, but it still owns the root
    // port's slot. Only devices downstream of an external hub have a non-zero parent port.
    connected_to_hub =
        state.GetHubLocked().has_value() && state.GetHubLocked()->parent_port_number != 0;
  }

  // When keep_alive is null (only from DeviceState::~DeviceState(), when refcount is already 0),
  // asynchronous cleanup must not capture or dereference &state because RunSynchronously() may
  // return early if the controller halts while an interrupter executor still owns the task.
  auto signal = fit::defer([keep_alive] {
    if (keep_alive) {
      keep_alive->CompleteSlotDisable(ZX_ERR_IO_NOT_PRESENT);
    }
  });

  {
    fbl::AutoLock l(&port_state_mutex_);
    if (!connected_to_hub && port > 0 && port <= port_state_.size() &&
        GetPortState(port).slot_id == slot) {
      GetPortState(port).slot_id = 0;
    }
  }
  const DcbaaClearPolicy clear_policy =
      keep_alive ? DcbaaClearPolicy::kContextPinned : DcbaaClearPolicy::kRequireEmptySlot;
  if (IsHaltedOrStopping()) {
    if (IsControllerHalted()) {
      // Order the USBSTS.HCH read before clearing dcbaa_[slot] (the helper
      // issues a post-store barrier before any subsequent unpin).
      BarrierBeforeRelease();
      ClearDcbaaEntryIfMatches(slot, clear_policy, expected_dcbaa);
    }
    state.CompleteSlotDisable(ZX_ERR_IO_NOT_PRESENT);
    signal.cancel();
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }

  DisableSlot cmd;
  cmd.set_slot(slot);
  auto context = command_ring_.AllocateContext();
  if (!context) {
    state.CompleteSlotDisable(ZX_ERR_BAD_STATE);
    signal.cancel();
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_BAD_STATE);
  }

  return SubmitCommand(cmd, std::move(context))
      .then([this, keep_alive = std::move(keep_alive), slot, expected_dcbaa, clear_policy,
             signal = std::move(signal)](fpromise::result<TRB*, zx_status_t>& result) mutable
                -> fpromise::result<void, zx_status_t> {
        zx_status_t status = ZX_OK;
        if (result.is_error()) {
          status = result.error();
          if (status == ZX_ERR_IO_NOT_PRESENT && IsControllerHalted()) {
            // Order the USBSTS.HCH read before clearing dcbaa_[slot] (the
            // helper issues a post-store barrier before any subsequent unpin).
            BarrierBeforeRelease();
            ClearDcbaaEntryIfMatches(slot, clear_policy, expected_dcbaa);
          }
        } else {
          TRB* trb = result.value();
          auto* completion_event = static_cast<CommandCompletionEvent*>(trb);
          if (completion_event->CompletionCode() == CommandCompletionEvent::Success ||
              completion_event->CompletionCode() == CommandCompletionEvent::SlotNotEnabledError) {
            ClearDcbaaEntryIfMatches(slot, clear_policy, expected_dcbaa);
          } else {
            status = ZX_ERR_IO;
          }
        }
        if (keep_alive) {
          keep_alive->CompleteSlotDisable(status);
        }
        signal.cancel();
        if (status != ZX_OK) {
          return fpromise::error(status);
        }
        return fpromise::ok();
      })
      .box();
}

TRBPromise UsbXhci::EnableSlotCommand() {
  TRB trb;
  Control::Get().FromValue(0).set_Type(Control::EnableSlot).ToTrb(&trb);
  auto context = command_ring_.AllocateContext();
  return SubmitCommand(trb, std::move(context));
}

fpromise::promise<OwnedRequest, void> UsbXhci::UsbHciRequestQueue(OwnedRequest usb_request) {
  fpromise::bridge<OwnedRequest, void> bridge;
  usb_request_complete_callback_t completion;
  completion.callback = [](void* ctx, usb_request_t* req) {
    auto completer = static_cast<fpromise::completer<OwnedRequest, void>*>(ctx);
    completer->complete_ok(OwnedRequest(req, sizeof(usb_request_t)));
    delete completer;
  };
  completion.ctx = new fpromise::completer<OwnedRequest, void>(std::move(bridge.completer));
  UsbHciRequestQueue(usb_request.take(), &completion);
  return bridge.consumer.promise().box();
}

TRBPromise UsbXhci::SubmitEp0ContextCommand(
    std::string_view caller, uint8_t slot_id,
    fit::function<zx_status_t(TransferRing& ep0_ring, InputControlContext* control,
                              EndpointContext* endpoint_context, usb_xhci::AddressDeviceStruct* cmd,
                              TRBContext* context)>
        setup) {
  fbl::RefPtr<DeviceState> state = GetDeviceState(SlotIdToDeviceId(slot_id));
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", caller);
    return fpromise::make_error_promise(ZX_ERR_IO_NOT_PRESENT);
  }
  // Hold transaction_lock() across TrySubmitCommand() (matching
  // DeviceState::AddressDeviceCommand(); lock order: transaction_lock_ ->
  // command_ring_.mutex_) so DisableSlotCommand() cannot mark the slot
  // disconnecting and enqueue Disable Slot ahead of command submission.
  fbl::AutoLock _(&state->transaction_lock());
  if (state->IsDisconnecting() || IsHaltedOrStopping() || !state->GetInputContext()) {
    return fpromise::make_error_promise(ZX_ERR_IO_NOT_PRESENT);
  }
  auto context = command_ring_.AllocateContext();
  if (!context) {
    fdf::error("No memory.");
    return fpromise::make_error_promise(ZX_ERR_NO_MEMORY);
  }
  const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
  const InputControlContext prev_control = ReadInputControlContext(input_context);
  const EndpointContext prev_endpoint_context =
      ReadEndpointContext(input_context, slot_size_bytes_, 0);

  InputControlContext control = prev_control;
  EndpointContext endpoint_context = prev_endpoint_context;
  usb_xhci::AddressDeviceStruct cmd;
  zx_status_t status =
      setup(state->GetEndpoint().transfer_ring(), &control, &endpoint_context, &cmd, context.get());
  if (status != ZX_OK) {
    return fpromise::make_error_promise(status);
  }

  WriteInputControlContext(input_context, control);
  WriteEndpointContext(input_context, slot_size_bytes_, 0, endpoint_context);
  auto restore_input_context = fit::defer([&] {
    WriteInputControlContext(input_context, prev_control);
    WriteEndpointContext(input_context, slot_size_bytes_, 0, prev_endpoint_context);
    // Order uncached InputContext rollback before releasing
    // state->transaction_lock().
    DataMemoryBarrier();
  });

  cmd.ptr = input_context.phys()[0];
  // Order uncached InputContext writes before publishing the command TRB
  // (mirrors sibling command paths; TransferRing::AddTRB() also barriers).
  DataMemoryBarrier();
  zx::result<TRBPromise> submit_result = TrySubmitCommand(cmd, std::move(context));
  if (submit_result.is_error()) {
    return fpromise::make_error_promise(submit_result.error_value());
  }
  restore_input_context.cancel();
  return std::move(submit_result.value());
}

TRBPromise UsbXhci::AddressDeviceCommand(uint8_t slot_id, uint8_t port_id) {
  if (!IsValidSlotId(slot_id)) {
    return fpromise::make_error_promise(ZX_ERR_INVALID_ARGS);
  }
  return SubmitEp0ContextCommand(
      __func__, slot_id,
      [this, slot_id, port_id](
          TransferRing& ep0_ring, InputControlContext* control, EndpointContext* endpoint_context,
          usb_xhci::AddressDeviceStruct* cmd, TRBContext* context) -> zx_status_t {
        zx::result<CRCR> trb_phys = ep0_ring.PeekCommandRingControlRegister(cap_length_);
        if (trb_phys.is_error()) {
          return trb_phys.error_value();
        }
        // Per xHCI 1.2 §§4.3.4, 4.6.5, 6.2.5.1, and 6.4.3.4, Address Device
        // requires Drop Context Flags = 0 and Add Context Flags = 0x3 (Slot
        // A0 and EP0 A1). Resynchronize EP0 TR Dequeue Pointer/DCS after
        // BSR=1 control transfers while preserving MAX_PACKET_SIZE.
        control->drop_flags = 0;
        control->add_flags = 0x3;
        endpoint_context->Init(EndpointContext::Control, trb_phys.value(),
                               static_cast<uint16_t>(endpoint_context->MAX_PACKET_SIZE()));
        cmd->set_BSR(0);
        cmd->set_SlotID(slot_id);
        context->port_number = port_id;
        return ZX_OK;
      });
}

std::optional<usb_speed_t> UsbXhci::GetDeviceSpeed(uint8_t slot) {
  auto state = slot > 0 ? GetDeviceState(slot - 1) : nullptr;
  if (!state) {
    return std::nullopt;
  }
  uint8_t port = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (state->IsDisconnecting()) {
      return std::nullopt;
    }
    if (const auto& hub = state->GetHubLocked(); hub.has_value()) {
      return hub->speed == fdescriptor::UsbSpeed::kUndefined ? std::nullopt
                                                             : std::optional(hub->speed);
    }
    port = state->GetPort();
  }
  size_t port_count = 0;
  {
    fbl::AutoLock _(&port_state_mutex_);
    port_count = port_state_.size();
  }
  if (!mmio_.has_value() || port == 0 || port > port_count) {
    return std::nullopt;
  }
  const PORTSC sc = PORTSC::Get(cap_length_, port).ReadFrom(&mmio_.value());
  // PCIe surprise removal returns all-ones (invalid PortSpeed nibble 15).
  if (sc.reg_value() == UINT32_MAX || sc.PortSpeed() == fdescriptor::UsbSpeed::kUndefined) {
    return std::nullopt;
  }
  return static_cast<usb_speed_t>(sc.PortSpeed());
}

usb_speed_t UsbXhci::GetPortSpeed(uint8_t port_id) const {
  return static_cast<usb_speed_t>(
      PORTSC::Get(cap_length_, port_id).ReadFrom(&mmio_.value()).PortSpeed());
}

TRBPromise UsbXhci::AddressDeviceCommand(uint8_t slot_id, uint8_t port_id,
                                         std::optional<HubInfo> hub_info, bool bsr) {
  if (!IsValidSlotId(slot_id)) {
    return fpromise::make_error_promise(ZX_ERR_INVALID_ARGS);
  }
  fbl::RefPtr<DeviceState> state = GetDeviceState(SlotIdToDeviceId(slot_id));
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return fpromise::make_error_promise(ZX_ERR_IO_NOT_PRESENT);
  }
  return state->AddressDeviceCommand(this, slot_id, port_id, std::move(hub_info),
                                     InterrupterMapping(), &command_ring_, &mmio_.value(), bsr);
}

void UsbXhci::SetDeviceInformation(uint8_t slot, uint8_t port, const std::optional<HubInfo>& hub) {
  auto state = fbl::MakeRefCounted<DeviceState>(slot - 1, this);
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->SetDeviceInformation(slot, port, hub);
    if (hub) {
      auto hub_state = hub->hub_state;
      // Here, the hub_state is expected to be different from the device's state,
      // otherwise a double-acquire occurs.
      ZX_ASSERT(hub_state != state);
      fbl::AutoLock _(&hub_state->transaction_lock());
      if (hub_state->IsDisconnecting()) {
        return;
      }
      if (auto& parent_hub = hub_state->GetHubLocked(); parent_hub.has_value()) {
        parent_hub->port_to_device[port - 1] = static_cast<uint8_t>(slot - 1);
      }
    }
  }
  SetDeviceState(slot - 1, std::move(state));
}

TRBPromise UsbXhci::SetMaxPacketSizeCommand(uint8_t slot_id, uint8_t bMaxPacketSize0) {
  if (!IsValidSlotId(slot_id) || !IsValidFullSpeedEndpoint0MaxPacketSize(bMaxPacketSize0)) {
    return fpromise::make_error_promise(ZX_ERR_INVALID_ARGS);
  }
  return SubmitEp0ContextCommand(
      __func__, slot_id,
      [slot_id, bMaxPacketSize0](TransferRing& /*ep0_ring*/, InputControlContext* control,
                                 EndpointContext* endpoint_context,
                                 usb_xhci::AddressDeviceStruct* cmd,
                                 TRBContext* /*context*/) -> zx_status_t {
        // Per xHCI 1.2 §§4.6.7, 6.2.3.3, 6.2.5.1, and 6.4.3.6, Evaluate
        // Context requires Drop Context Flags = 0 and Add Context Flag A1
        // (0x2) so the xHC re-evaluates only Endpoint 0 MAX_PACKET_SIZE.
        control->drop_flags = 0;
        control->add_flags = 0x2;
        endpoint_context->set_MAX_PACKET_SIZE(bMaxPacketSize0);
        Control::Get().FromValue(0).set_Type(Control::EvaluateContextCommand).ToTrb(cmd);
        cmd->set_SlotID(slot_id);
        return ZX_OK;
      });
}

zx_status_t UsbXhci::DeviceOnline(uint32_t slot, uint16_t port, usb_speed_t speed) {
  fdf::debug("Device online. slot - {} port - {}", slot, port);
  fbl::RefPtr<DeviceState> state = slot > 0 ? GetDeviceState(slot - 1) : nullptr;
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return ZX_ERR_IO_NOT_PRESENT;
  }
  uint32_t hub_id = 0;
  bool is_root_hub = false;
  bool is_usb_3 = false;
  {
    fbl::AutoLock transaction_lock(&state->transaction_lock());
    if (state->IsDisconnecting()) {
      return ZX_ERR_IO_NOT_PRESENT;
    }
    const std::optional<HubInfo>& hub = state->GetHubLocked();
    if (!hub.has_value() || !hub->hub_state) {
      is_root_hub = true;
      {
        fbl::AutoLock l(&port_state_mutex_);
        is_usb_3 = GetPortState(port).is_USB3;
      }
      hub_id = static_cast<uint32_t>(is_usb_3 ? UsbHciGetMaxDeviceCount() - 1
                                              : UsbHciGetMaxDeviceCount() - 2);
    } else {
      hub_id = SlotIdToDeviceId(hub->hub_state->GetSlot());
    }
  }
  return PostCallback([this, slot, port, speed, hub_id, is_root_hub, is_usb_3,
                       state = std::move(state)] {
    {
      fbl::AutoLock _(&state->transaction_lock());
      if (state->IsDisconnecting()) {
        return;
      }
    }

    BusClient bus = SnapshotBusClient();
    if (IsHaltedOrStopping() || !IsBusClientOpen(bus)) {
      if (bus && !IsBusClientOpen(bus)) {
        ClearBusClientIfMatching(bus);
      }
      return;
    }

    if (is_root_hub) {
      fdf::info("xhci: DeviceOnline slot={} port={} speed={} is_usb_3={} -> calling bus.AddDevice",
                slot, port, speed, is_usb_3);
    }

    auto add_result = (*bus)->AddDevice({{
        .device_id = slot - 1,
        .hub_id = hub_id,
        .speed = static_cast<fdescriptor::UsbSpeed>(speed),
    }});
    if (add_result.is_error()) {
      const auto& err = add_result.error_value();
      if (err.is_framework_error() && err.framework_error().is_peer_closed()) {
        fdf::debug("xhci: bus UsbHciInterface closed during AddDevice({})", slot - 1);
        ClearBusClientIfMatching(bus);
      }
      return;
    }

    bool already_removed = false;
    {
      fbl::AutoLock _(&state->transaction_lock());
      already_removed = !state->MarkBusDeviceAddedLocked();
    }

    // If UsbHciHubDeviceRemoved() ran concurrently and transitioned the state to kRemoved
    // before AddDevice() returned, remove the newly registered device now so usb-bus does not
    // retain an orphan. Non-reentrant disconnects remain in kNotAdded until their queued
    // RemoveSubtreeFromBusOnDdkDispatcher() runs next on ddk_interaction_dispatcher_.
    if (already_removed && running_) {
      BusClient current_bus = SnapshotBusClient();
      if (IsBusClientOpen(current_bus)) {
        auto remove_result = (*current_bus)->RemoveDevice({{.device_id = slot - 1}});
        if (remove_result.is_error()) {
          const auto& err = remove_result.error_value();
          if (err.is_framework_error() && err.framework_error().is_peer_closed()) {
            ClearBusClientIfMatching(current_bus);
          } else {
            const zx_status_t remove_status =
                err.is_domain_error() ? err.domain_error() : err.framework_error().status();
            fdf::warn("DeviceOnline cleanup bus.RemoveDevice({}) failed: {}", slot - 1,
                      zx_status_get_string(remove_status));
          }
        }
      }
    }
  })
             ? ZX_OK
             : ZX_ERR_IO_NOT_PRESENT;
}

fpromise::promise<void, zx_status_t> UsbXhci::DeviceOffline(uint32_t slot) {
  if (slot == 0 || slot > max_slots_) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  auto state = GetDeviceState(slot - 1);
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (state->IsDisconnecting()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
  }
  // Disconnect the device and every device downstream of it if it is a hub. Disable the slots
  // before completing pending requests. Completing a request unpins its buffers, and the
  // controller may still be accessing them until the slot is disabled.
  auto targets = CollectDisconnectSubtree(state);
  std::vector<fpromise::promise<void, zx_status_t>> disable_promises;
  disable_promises.reserve(targets.size());
  for (auto& t : targets) {
    disable_promises.push_back(DisableSlotCommand(*t, t));
  }
  return fpromise::join_promise_vector(std::move(disable_promises))
      .then([this, targets = std::move(targets)](
                fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>& results) mutable
                -> fpromise::promise<void, zx_status_t> {
        std::vector<fbl::RefPtr<DeviceState>> removable_downstream;
        zx_status_t root_error = ZX_OK;
        const bool root_drained = DrainDisabledSubtree(targets, results, "DeviceOffline",
                                                       &removable_downstream, &root_error);
        if (!root_drained && removable_downstream.empty()) {
          return !running_ ? fpromise::make_result_promise<void, zx_status_t>(fpromise::ok())
                           : fpromise::make_error_promise<zx_status_t>(root_error);
        }
        fbl::RefPtr<DeviceState> root = root_drained ? targets[0] : nullptr;
        fpromise::bridge<void, zx_status_t> bridge;
        // Use bridge.consumer.promise_or(ZX_ERR_IO_NOT_PRESENT) so that if PostCallback() rejects
        // the task during teardown or Stop() shuts down ddk_interaction_dispatcher_ before the
        // task runs, the promise resolves with ZX_ERR_IO_NOT_PRESENT instead of abandoning
        // downstream continuations.
        PostCallback([this, root = std::move(root),
                      removable_downstream = std::move(removable_downstream), root_error,
                      completer = std::move(bridge.completer)] mutable {
          if (root) {
            if (root->slot_disabled_.Wait(zx::duration::infinite()) != ZX_OK) {
              Shutdown(ZX_ERR_BAD_STATE);
            }
          }
          for (auto& t : removable_downstream) {
            if (t->slot_disabled_.Wait(zx::duration::infinite()) != ZX_OK) {
              Shutdown(ZX_ERR_BAD_STATE);
            }
          }
          const zx_status_t status =
              RemoveSubtreeFromBusOnDdkDispatcher(root, removable_downstream, root_error);
          if (status != ZX_OK) {
            completer.complete_error(status);
          } else {
            completer.complete_ok();
          }
          // Wake kPrimaryInterrupter after resolving the bridge because
          // synchronous_executor does not wake itself on cross-thread resume.
          // ZX_ERR_IO_NOT_PRESENT is expected when the interrupter is not
          // running (before Start(), after StartIrqThread() failure, or after
          // Stop()); teardown drains executors after
          // ShutdownDdkInteractionDispatcher().
          const zx_status_t wake_status =
              PostDelayedTask(kPrimaryInterrupter, zx::time::infinite_past(),
                              [this] { RunUntilIdle(kPrimaryInterrupter); });
          if (wake_status != ZX_OK && wake_status != ZX_ERR_IO_NOT_PRESENT) {
            fdf::warn("Failed to wake primary interrupter after DeviceOffline: {}",
                      zx_status_get_string(wake_status));
          }
        });
        return bridge.consumer.promise_or(fpromise::error(ZX_ERR_IO_NOT_PRESENT));
      })
      .box();
}

void UsbXhci::CreateDeviceInspectNode(uint32_t slot, uint16_t vendor_id, uint16_t product_id) {
  auto state = slot > 0 ? GetDeviceState(slot - 1) : nullptr;
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return;
  }

  char name[64];
  snprintf(name, sizeof(name), "Device %hu", slot);
  auto node = inspect_root_node().CreateChild(name);
  state->CreateInspectNode(std::move(node), vendor_id, product_id);
}

void UsbXhci::ResetPort(uint16_t port) {
  PORTSC sc = PORTSC::Get(cap_length_, port).ReadFrom(&mmio_.value());
  PORTSC::Get(cap_length_, port)
      .FromValue(0)
      .set_CCS(sc.CCS())
      .set_PortSpeed(sc.PortSpeed())
      .set_PIC(sc.PIC())
      .set_PLS(sc.PLS())
      .set_PP(sc.PP())
      .set_PR(1)
      .WriteTo(&mmio_.value());
}

fpromise::promise<void, zx_status_t> UsbXhci::UsbHciHubDeviceAddedAsync(uint32_t device_id,
                                                                        uint32_t port,
                                                                        usb_speed_t speed) {
  return fpromise::make_promise([this, device_id, port,
                                 speed]() -> fpromise::promise<void, zx_status_t> {
           if (IsHaltedOrStopping()) {
             return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
           }
           if (!IsValidDeviceId(device_id) || port == 0 ||
               port > std::numeric_limits<uint8_t>::max() || !IsValidUsbSpeed(speed)) {
             return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
           }
           auto state = GetDeviceState(device_id);
           if (!state) {
             fdf::warn("UsbHciHubDeviceAddedAsync called for inactive hub device_id {}", device_id);
             return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
           }
           // Acquire a slot
           HubInfo hub;
           {
             fbl::AutoLock _(&state->transaction_lock());
             const std::optional<HubInfo>& parent_hub = state->GetHubLocked();
             if (!IsDeviceStateInstalled(device_id, state.get()) || state->IsDisconnecting() ||
                 !parent_hub || !parent_hub->hub_configured) {
               return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
             }
             // Per Intel xHCI 1.2 §6.2.2 Table 6-4, SlotContext's 20-bit
             // Route String holds 5 tiers of 4-bit port fields.
             constexpr uint8_t kRouteStringTiers = 5;
             constexpr uint32_t kRouteStringBitsPerTier = 4;
             constexpr uint32_t kMaxRouteStringPort = 15;
             if (parent_hub->hub_depth >= kRouteStringTiers) {
               return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
             }
             hub.speed = speed;
             hub.parent_port_number = static_cast<uint8_t>(port);
             hub.multi_tt = parent_hub->multi_tt;
             const uint32_t shift =
                 static_cast<uint32_t>(parent_hub->hub_depth) * kRouteStringBitsPerTier;
             // Saturate ports > 15 to 15 (driver policy, matching Linux
             // usb_alloc_dev) so >15-port hubs cannot overflow adjacent
             // 4-bit nibbles.
             const uint32_t route_port = std::min<uint32_t>(port, kMaxRouteStringPort);
             hub.route_string = parent_hub->route_string | (route_port << shift);
             hub.hub_depth = parent_hub->hub_depth;
             hub.hub_speed = static_cast<uint8_t>(parent_hub->speed);
             hub.rh_port = parent_hub->rh_port;
             hub.tt_info = parent_hub->tt_info;
           }
           hub.hub_state = std::move(state);
           fdf::info(
               "Hub found: Speed: {}, Port: {}, Parent port:{} "
               "Route String:{}, Multi_tt:{}, Device ID:{}",
               hub.hub_speed, port, hub.parent_port_number, hub.route_string, hub.multi_tt,
               device_id);

           return EnumerateDevice(this, static_cast<uint8_t>(port),
                                  std::make_optional(std::move(hub)));
         })
      .box();
}

fpromise::promise<void, zx_status_t> UsbXhci::ConfigureHubAsync(uint32_t device_id,
                                                                usb_speed_t speed,
                                                                const usb_hub_descriptor_t* desc,
                                                                bool multi_tt) {
  if (!desc || !IsValidDeviceId(device_id)) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  auto state = GetDeviceState(device_id);
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }
  HubInfo hub;
  std::optional<HubInfo> prev_hub;
  uint32_t prev_context_entries = 0;
  uint32_t prev_speed = 0;
  uint32_t prev_multi_tt = 0;
  uint32_t prev_hub_bit = 0;
  uint32_t prev_port_count = 0;
  uint32_t prev_ttt = 0;
  struct AddressDeviceStruct cmd;
  std::unique_ptr<TRBContext> context;
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (state->IsDisconnecting() || IsHaltedOrStopping() || !state->GetInputContext()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
    prev_hub = state->GetHubLocked();
    hub.speed = speed;
    hub.hub_speed = speed;
    hub.multi_tt = (speed == fdescriptor::UsbSpeed::kHigh) && multi_tt;
    hub.hub_configured = true;
    hub.rh_port = state->GetPort();
    if (state->GetHubLocked()) {
      hub.hub_state = state->GetHubLocked()->hub_state;
      hub.parent_port_number = state->GetHubLocked()->parent_port_number;
      hub.route_string = state->GetHubLocked()->route_string;
      hub.hub_depth = state->GetHubLocked()->hub_configured
                          ? state->GetHubLocked()->hub_depth
                          : static_cast<uint8_t>(state->GetHubLocked()->hub_depth + 1);
      hub.rh_port = state->GetHubLocked()->rh_port;
      hub.tt_info = state->GetHubLocked()->tt_info;
      if (state->GetHubLocked()->hub_configured) {
        std::copy(std::begin(state->GetHubLocked()->port_to_device),
                  std::end(state->GetHubLocked()->port_to_device), std::begin(hub.port_to_device));
      }
    }
    state->GetHubLocked() = hub;
    uint8_t slot = state->GetSlot();
    // Per Intel xHCI 1.2 Specification Section 6.2.2 (Tables 6-4, 6-5, 6-6) and Section 6.2.2.2
    // (Configure Endpoint Command Usage,
    // https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf),
    // Configure Endpoint with A0 = 1 requires Context Entries >= 1 (preserving any higher active
    // endpoint DCI already enabled) and MTT = 1 only for a High-Speed hub with Multi-TT enabled
    // (when Hub = 1 on a non-High-Speed hub, MTT must be 0; ancestor TT state for downstream
    // Low-/Full-Speed children is preserved in hub.tt_info).
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    SlotContext slot_context = ReadSlotContext(input_context, slot_size_bytes_);
    prev_context_entries = slot_context.CONTEXT_ENTRIES();
    prev_speed = slot_context.SPEED();
    prev_multi_tt = slot_context.MULTI_TT();
    prev_hub_bit = slot_context.HUB();
    prev_port_count = slot_context.PORT_COUNT();
    prev_ttt = slot_context.TTT();
    slot_context.set_CONTEXT_ENTRIES(std::max<uint32_t>(slot_context.CONTEXT_ENTRIES(), 1))
        .set_SPEED(speed)
        .set_MULTI_TT(hub.multi_tt)
        .set_HUB(1)
        .set_PORT_COUNT(desc->b_nbr_ports)
        .set_TTT((speed == fdescriptor::UsbSpeed::kHigh)
                     ? ((le16toh(desc->w_hub_characteristics) >> 5) & 3)
                     : 0);
    WriteSlotContext(input_context, slot_size_bytes_, slot_context);
    WriteInputControlContext(input_context, {.drop_flags = 0, .add_flags = 1});
    // Use ConfigureEndpointCommand according to sections 6.2.2.2 and 6.2.2.3.
    Control::Get().FromValue(0).set_Type(Control::ConfigureEndpointCommand).ToTrb(&cmd);
    cmd.set_SlotID(slot).set_BSR(0);
    cmd.ptr = input_context.phys()[0];
    DataMemoryBarrier();
    context = command_ring_.AllocateContext();
  }
  return SubmitCommand(cmd, std::move(context))
      .then([=, this](fpromise::result<TRB*, zx_status_t>& result)
                -> fpromise::promise<void, zx_status_t> {
        bool restore_dma_context = true;
        auto rollback_hub = fit::defer([=, this, &restore_dma_context] {
          fbl::AutoLock _(&state->transaction_lock());
          if (!state->IsDisconnecting()) {
            state->GetHubLocked() = prev_hub;
            if (restore_dma_context && state->GetInputContext()) {
              const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
              WriteInputControlContext(input_context, {.drop_flags = 0, .add_flags = 0});
              SlotContext slot_context = ReadSlotContext(input_context, slot_size_bytes_);
              slot_context.set_CONTEXT_ENTRIES(prev_context_entries)
                  .set_SPEED(prev_speed)
                  .set_MULTI_TT(prev_multi_tt)
                  .set_HUB(prev_hub_bit)
                  .set_PORT_COUNT(prev_port_count)
                  .set_TTT(prev_ttt);
              WriteSlotContext(input_context, slot_size_bytes_, slot_context);
            }
          }
        });
        if (result.is_error()) {
          // Leave InputContext unmodified if hardware has not asserted HCHalted, while still
          // rolling back pure software state on DeviceState.
          restore_dma_context = result.error() != ZX_ERR_IO_NOT_PRESENT || IsControllerHalted();
          return fpromise::make_error_promise<zx_status_t>(result.error());
        }
        auto completion = reinterpret_cast<CommandCompletionEvent*>(result.value());
        if (completion->CompletionCode() != CommandCompletionEvent::Success) {
          fdf::error("Failed to configure endpoint: CompletionCode() == {}",
                     completion->CompletionCode());
          return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO);
        }
        rollback_hub.cancel();
        if (speed != fdescriptor::UsbSpeed::kSuper) {
          return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
        }
        std::optional<usb::Request<void>> request_wrapper;
        zx_status_t status =
            usb::Request<void>::Alloc(&request_wrapper, 0, 0, UsbHciGetRequestSize());
        if (status != ZX_OK) {
          return fpromise::make_error_promise<zx_status_t>(status);
        }
        usb_request_t* request = request_wrapper->request();
        request->direct = true;
        request->header.device_id = device_id;
        request->header.ep_address = 0;
        request->setup.bm_request_type = kClassDeviceOut;
        {
          fbl::AutoLock _(&state->transaction_lock());
          if (state->IsDisconnecting()) {
            return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
          }
          request->setup.w_value = state->GetHubLocked()->hub_depth;
        }
        request->setup.w_index = 0;
        request->setup.b_request = USB_HUB_SET_DEPTH;
        request->setup.w_length = 0;
        return UsbHciRequestQueue(std::move(*request_wrapper))
            .then(
                [](fpromise::result<OwnedRequest>& result) -> fpromise::result<void, zx_status_t> {
                  if (result.value().request()->response.status != ZX_OK) {
                    return fpromise::error(result.value().request()->response.status);
                  }
                  return fpromise::ok();
                });
      })
      .box();
}

void UsbXhci::DisconnectAllDevices() const {
  const size_t slot_count = DeviceStateCount();
  for (size_t i = 0; i < slot_count; i++) {
    if (auto state = GetDeviceState(static_cast<uint32_t>(i))) {
      fbl::AutoLock _(&state->transaction_lock());
      state->Disconnect();
    }
  }
}

void UsbXhci::ResetAllDevices() const {
  const size_t slot_count = DeviceStateCount();
  for (size_t i = 0; i < slot_count; i++) {
    if (auto state = GetDeviceState(static_cast<uint32_t>(i))) {
      state->ResetHci();
    }
  }
}

void UsbXhci::ShutdownDdkInteractionDispatcher() {
  // Release bus_ outside ddk_interaction_lock_.
  BusClient bus_to_destroy;

  {
    fbl::AutoLock _(&ddk_interaction_lock_);
    ddk_interaction_shutting_down_ = true;
    if (!ddk_interaction_dispatcher_.get()) {
      bus_to_destroy = std::move(bus_);
      return;
    }
    ddk_interaction_dispatcher_.ShutdownAsync();
  }

  ddk_interaction_shutdown_.Wait();

  fdf::SynchronizedDispatcher dispatcher_to_destroy;
  {
    fbl::AutoLock _(&ddk_interaction_lock_);
    dispatcher_to_destroy = std::move(ddk_interaction_dispatcher_);
    bus_to_destroy = std::move(bus_);
  }
}

bool UsbXhci::CanBlockCurrentThread() {
  const std::optional<uint32_t> options = fdf::Dispatcher::GetCurrent()->options();
  return !options.has_value() || (*options & FDF_DISPATCHER_OPTION_ALLOW_SYNC_CALLS) != 0;
}

void UsbXhci::InitiateControllerHalt() {
  if (stopped_cleanly_.load(std::memory_order_acquire) || !mmio_.has_value()) {
    return;
  }
  USBCMD cmd = USBCMD::Get(cap_length_).ReadFrom(&mmio_.value());
  if (cmd.reg_value() == std::numeric_limits<uint32_t>::max()) {
    // On PCIe surprise removal MMIO reads return all-ones (0xFFFFFFFF); skip RMW writes so we do
    // not write RESET=1 (HCRST) or touch IMAN registers on a removed controller.
    fdf::warn("USBCMD read 0xFFFFFFFF; skipping controller halt");
    return;
  }
  // Clear USBCMD.ENABLE (RS), USBCMD.RESET (never trigger HCRST on halt), USBCMD.INTE, and
  // USBCMD.HSEE and mask IMAN(i).IE across all interrupters before tearing down interrupters so
  // no further hardware interrupts fire.
  cmd.set_ENABLE(0).set_RESET(0).set_INTE(0).set_HSEE(0).WriteTo(&mmio_.value());
  if (runtime_offset_.reg_value() != 0 &&
      runtime_offset_.reg_value() != std::numeric_limits<uint32_t>::max()) {
    for (size_t i = 0; i < interrupters_.size(); ++i) {
      MaskInterrupterIman(runtime_offset_, static_cast<uint16_t>(i), &mmio_.value());
    }
  }
}

void UsbXhci::WaitForControllerHalt(std::string_view caller) {
  InitiateControllerHalt();
  halt_wait_entries_.fetch_add(1, std::memory_order_release);
  if (IsControllerHalted()) {
    return;
  }
  halt_poll_entries_.fetch_add(1, std::memory_order_release);
  const zx::duration timeout(halt_timeout_ns_.load(std::memory_order_acquire));
  const zx::time deadline = zx::deadline_after(timeout);
  while (!IsControllerHalted()) {
    if (zx::clock::get_monotonic() >= deadline) {
      fdf::error(
          "Timed out waiting for xHCI controller to halt during {}; keeping active DMA buffers "
          "pinned",
          caller);
      break;
    }
    zx::nanosleep(zx::deadline_after(kHaltPollInterval));
  }
}

bool UsbXhci::AssertControllerHaltedOrTerminate(std::string_view caller) const {
  const bool halted = IsControllerHalted();
  if (HasPendingDma() && mmio_.has_value() && !halted) {
    fdf::error(
        "xHCI controller did not halt during {}; self-terminating to quarantine pinned DMA pages",
        caller);
    ZX_ASSERT_MSG(false, "xHCI controller failed to halt with DMA buffers pinned");
  }
  return halted;
}

void UsbXhci::NotifyDeferredHaltDoneForTesting() {
  if (fit::closure cb = std::move(deferred_halt_done_for_testing_)) {
    cb();
  }
}

void UsbXhci::ScheduleDeferredHaltPoll(std::string_view action) {
  const zx_status_t post_status = halt_poll_task_.PostDelayed(dispatcher(), kHaltPollInterval);
  if (post_status != ZX_OK) {
    // Do not invoke FinishDeferredShutdownOnDispatcher() while !IsControllerHalted(): hardware may
    // still be within its 16 ms halt window, and Stop() / ~UsbXhci() will perform the bounded wait.
    fdf::warn("Failed to {} deferred halt poll: {}", action, zx_status_get_string(post_status));
    halt_poll_state_ = DeferredHaltPollState::kIdle;
    deferred_shutdown_remove_status_.reset();
    NotifyDeferredHaltDoneForTesting();
  }
}

void UsbXhci::StartDeferredShutdownOnDispatcher(bool was_running, zx_status_t status) {
  if (halt_poll_state_ == DeferredHaltPollState::kStopped) {
    deferred_shutdown_remove_status_.reset();
    return;
  }
  if (was_running && status != ZX_OK && !deferred_shutdown_remove_status_.has_value()) {
    deferred_shutdown_remove_status_ = status;
  }
  if (halt_poll_state_ == DeferredHaltPollState::kPolling) {
    return;
  }
  if (IsControllerHalted()) {
    FinishDeferredShutdownOnDispatcher();
    return;
  }
  halt_poll_entries_.fetch_add(1, std::memory_order_release);
  halt_poll_state_ = DeferredHaltPollState::kPolling;
  const zx::duration timeout(halt_timeout_ns_.load(std::memory_order_acquire));
  halt_poll_deadline_ = zx::deadline_after(timeout);
  if (!halt_poll_task_.has_handler()) {
    halt_poll_task_.set_handler([this] { PollControllerHaltOnDispatcher(); });
  }
  ScheduleDeferredHaltPoll("schedule");
}

void UsbXhci::PollControllerHaltOnDispatcher() {
  if (halt_poll_state_ != DeferredHaltPollState::kPolling) {
    return;
  }
  if (IsControllerHalted()) {
    FinishDeferredShutdownOnDispatcher();
    return;
  }
  if (zx::clock::get_monotonic() >= halt_poll_deadline_) {
    fdf::error(
        "Timed out waiting for xHCI controller to halt during Shutdown; keeping active DMA buffers "
        "pinned");
    FinishDeferredShutdownOnDispatcher();
    return;
  }
  ScheduleDeferredHaltPoll("reschedule");
}

void UsbXhci::FinishDeferredShutdownOnDispatcher() {
  if (halt_poll_state_ == DeferredHaltPollState::kPolling) {
    halt_poll_state_ = DeferredHaltPollState::kIdle;
  }
  // Self-terminate rather than calling controller_->Remove() while active DMA remains pinned:
  // controller_->Remove() removes the child usb-bus node, which can hang trying to stop while
  // bus.AddDevice() is blocked on an undrained EP0 transfer (leaving xhci alive with pinned DMA
  // and blocking any subsequent Stop()).
  if (AssertControllerHaltedOrTerminate("Shutdown")) {
    if (DrainPendingOnce()) {
      for (auto& it : interrupters_) {
        it.ring().RunUntilIdle();
      }
    }
  }
  if (deferred_shutdown_remove_status_.has_value()) {
    const zx_status_t status = *deferred_shutdown_remove_status_;
    deferred_shutdown_remove_status_.reset();
    RemoveControllerOnError(status);
  }
  NotifyDeferredHaltDoneForTesting();
}

void UsbXhci::CancelDeferredHaltPollOnDispatcher() {
  halt_poll_state_ = DeferredHaltPollState::kStopped;
  halt_poll_task_.Cancel();
  deferred_shutdown_remove_status_.reset();
  NotifyDeferredHaltDoneForTesting();
}

void UsbXhci::TeardownHardwareAndDispatchers(std::string_view caller, bool wait_for_halt,
                                             bool remask_after_stop) {
  if (wait_for_halt) {
    WaitForControllerHalt(caller);
  }
  for (auto& it : interrupters_) {
    it.Stop();
  }
  if (remask_after_stop) {
    // Re-mask USBCMD/IMAN after all interrupter dispatchers have stopped so an in-flight
    // EventRing::HandleIRQ() exit cannot leave IMAN(i).IE re-enabled.
    InitiateControllerHalt();
  }
  for (auto& it : interrupters_) {
    it.ring().ClearPendingPortStatusChanges();
  }
  // Mark every slot disconnecting under its transaction_lock() before draining so no concurrent
  // request queue call can enqueue new TRBs once teardown draining starts.
  DisconnectAllDevices();
  DrainUntilQuiescent();
  // Deliberately terminate the driver host before ShutdownDdkInteractionDispatcher() or returning
  // to DriverServer2::Stop() if hardware failed to halt: DriverServer2::Stop() ignores
  // StopCompleter errors and closes the driver binding, after which driver_host waits indefinitely
  // for all driver dispatchers (including ddk_interaction_dispatcher_, which may be blocked in
  // bus.AddDevice() on an unhalted EP0 transfer) before invoking ~UsbXhci(). Self-terminating here
  // guarantees Zircon closes the BTI and quarantines all pinned DMA pages instead of hanging
  // driver_host or unpinning active DMA in destructors.
  (void)AssertControllerHaltedOrTerminate(caller);
  // Order AssertControllerHaltedOrTerminate()'s USBSTS.HCH MMIO read before
  // HasPendingDma() acquires quarantine_lock_ (matching DrainPendingOnce()).
  ReadDataSynchronizationBarrier();
  if (HasPendingDma() && mmio_.has_value()) {
    // Re-drain before ShutdownDdkInteractionDispatcher() in case hardware asserted USBSTS.HCHalted
    // after the first DrainUntilQuiescent() skipped transfer rings or quarantined DMA, so any
    // in-flight bus.AddDevice() waiting on EP0 is unblocked first.
    DrainUntilQuiescent();
  }
  ShutdownDdkInteractionDispatcher();
  DrainUntilQuiescent();
  ResetAllDevices();
}

void UsbXhci::CleanupFailedInit() {
  const bool has_hardware = HasPendingDma() && mmio_.has_value();
  fdf::info(
      "xhci: Init() failed, signaling bringup_ and stopping {} interrupters (has_hardware={})",
      interrupters_.size(), has_hardware);
  running_ = false;
  sync_completion_signal(&bringup_);
  CancelDeferredHaltPollOnDispatcher();
  CancelSetInterfaceStartPollOnDispatcher(ZX_ERR_BAD_STATE);
  TeardownHardwareAndDispatchers("failed Init", /*wait_for_halt=*/has_hardware,
                                 /*remask_after_stop=*/has_hardware);
  compat_server_.reset();
  bindings_.CloseAll(ZX_ERR_CANCELED);
  if (outgoing()) {
    (void)outgoing()->RemoveService<fuchsia_hardware_usb_hci::UsbHciService>();
  }
  stopped_cleanly_.store(true, std::memory_order_release);
  FinalizeTeardown();
  phy_ = {};
}

void UsbXhci::Stop(fdf::StopCompleter completer) {
  fdf::info("xhci: Stop() entered, signaling bringup_ and stopping interrupters");
  running_ = false;
  sync_completion_signal(&bringup_);
  CancelDeferredHaltPollOnDispatcher();
  CancelSetInterfaceStartPollOnDispatcher(ZX_ERR_BAD_STATE);
  const bool has_hardware = HasPendingDma() && mmio_.has_value();
  TeardownHardwareAndDispatchers("Stop", /*wait_for_halt=*/has_hardware,
                                 /*remask_after_stop=*/has_hardware);
  stopped_cleanly_.store(true, std::memory_order_release);
  phy_ = {};
  fdf::info("xhci: Stop() completed cleanly");
  completer(zx::ok());
}

// Caller must confirm IsControllerHalted() and issue BarrierBeforeRelease()
// before draining active rings.
bool UsbXhci::DrainAllDeviceTransferRings() const {
  if (!HasDeviceState()) {
    return false;
  }
  bool pending = false;
  const size_t slot_count = DeviceStateCount();
  for (size_t i = 0; i < slot_count; i++) {
    auto state = GetDeviceState(static_cast<uint32_t>(i));
    if (!state) {
      continue;
    }
    pending |= DrainDeviceTransferRings(state);
  }
  return pending;
}

bool UsbXhci::DrainPendingOnce() {
  auto trbs = command_ring_.TakePendingTRBs();
  bool pending = !trbs.is_empty();
  for (auto& trb : trbs) {
    if (trb.completer.has_value()) {
      trb.completer.value().complete_error(ZX_ERR_IO_NOT_PRESENT);
    }
  }
  // Per Intel xHCI 1.2 §§5.4.1-5.4.2 (USBCMD.R/S, USBSTS.HCH), clearing R/S
  // stops the xHC within 16 ms after pipelined transactions finish, asserting
  // HCH = 1. Order any caller's prior USBSTS.HCH = 1 MMIO read before
  // HasPendingDma() touches quarantine_lock_ (DSB on AArch64; fence ir,iorw
  // on RISC-V RVWMO because main-memory mutex ops do not order device I/O),
  // and skip reading USBSTS when empty.
  ReadDataSynchronizationBarrier();
  if (HasPendingDma() && IsControllerHalted()) {
    // Order the halt observation to completion before acquiring
    // quarantine_lock_, completing requests, or unpinning DMA in
    // DrainAllDeviceTransferRings(), ReleaseQuarantinedDeviceStateDma(), or a
    // subsequent ResetAllDevices().
    BarrierBeforeRelease();
    pending |= DrainAllDeviceTransferRings();
    pending |= ReleaseQuarantinedDeviceStateDma();
  }
  return pending;
}

// Intentionally stored in a single halt-released bag (matching
// DrainDisabledSubtree() not escalating a failed Disable Slot on a running
// unhalted controller to Shutdown()): a Banjo request quarantined while the
// controller keeps running stays pending (and quarantined FIDL requests,
// buffers, and VMOs stay pinned) until halt (such as Stop(), Shutdown(), or
// ~UsbXhci()), and an in-flight Disable Slot that later succeeds does not
// release its slot's DMA.
void UsbXhci::QuarantineDeviceStateDma(uint8_t slot, QuarantinedDma dma) {
  if (dma.empty()) {
    return;
  }
  fdf::warn(
      "Quarantining DMA for slot {} on DeviceState destruction while controller is unhalted "
      "({} contexts, {} ring buffers, {} pending requests, {} VMOs)",
      slot, dma.context_buffers.size(), dma.ring_buffers.size_slow(), dma.pending_requests.size(),
      dma.pinned_vmos.size());
  {
    auto append = [](auto& dst, auto& src) {
      dst.reserve(dst.size() + src.size());
      for (auto& item : src) {
        dst.push_back(std::move(item));
      }
    };
    fbl::AutoLock _(&quarantine_lock_);
    append(quarantined_dma_.context_buffers, dma.context_buffers);
    quarantined_dma_.ring_buffers.splice(quarantined_dma_.ring_buffers.end(), dma.ring_buffers);
    append(quarantined_dma_.pending_requests, dma.pending_requests);
    append(quarantined_dma_.pinned_vmos, dma.pinned_vmos);
    append(quarantined_dma_.dcbaa_entries, dma.dcbaa_entries);
  }
  // Re-check halt state after dropping quarantine_lock_ so entries deposited
  // concurrently with a DrainPendingOnce() halt transition do not stay pinned.
  // Order the mutex unlock before the USBSTS.HCH MMIO read (DSB on AArch64;
  // fence iorw,iorw on RISC-V RVWMO because main-memory release does not
  // order device I/O). Only DrainPendingOnce() needs the drained-requests
  // result.
  DataSynchronizationBarrier();
  if (IsControllerHalted()) {
    // Order the halt observation to completion before acquiring
    // quarantine_lock_, completing requests, or unpinning quarantined DMA.
    BarrierBeforeRelease();
    (void)ReleaseQuarantinedDeviceStateDma();
  }
}

bool UsbXhci::ReleaseQuarantinedDeviceStateDma() {
  QuarantinedDma released;
  {
    fbl::AutoLock _(&quarantine_lock_);
    released = std::exchange(quarantined_dma_, {});
  }
  // Clear matching dcbaa_[slot] entries while released.context_buffers keeps
  // the quarantined Device Context pages pinned (before ~QuarantinedDma()).
  for (const auto& [slot, phys] : released.dcbaa_entries) {
    ClearDcbaaEntryIfMatches(slot, DcbaaClearPolicy::kContextPinned, phys);
  }
  const bool drained_requests = !released.pending_requests.empty();
  for (auto& req : released.pending_requests) {
    CompleteAbortedRequest(std::move(req));
  }
  return drained_requests;
}

size_t UsbXhci::QuarantinedEntryCountForTesting() const {
  fbl::AutoLock _(&quarantine_lock_);
  return quarantined_dma_.entry_count();
}

void UsbXhci::DrainUntilQuiescent() {
  // Flush any outstanding async I/O
  // TODO(https://fxbug.dev/42120782): Migrate to joins
  auto pump_interrupters = [this] {
    for (size_t pass = 0; pass < interrupters_.size(); ++pass) {
      for (auto& it : interrupters_) {
        it.ring().RunUntilIdle();
      }
    }
  };
  pump_interrupters();
  while (DrainPendingOnce()) {
    pump_interrupters();
  }
}

void UsbXhci::AbortPendingCommands() { (void)DrainPendingOnce(); }

UsbXhci::~UsbXhci() {
  running_ = false;
  sync_completion_signal(&bringup_);
  CancelSetInterfaceStartPollOnDispatcher(ZX_ERR_BAD_STATE);
  if (!mmio_.has_value() || !HasPendingDma()) {
    ShutdownDdkInteractionDispatcher();
    FinalizeTeardown();
    return;
  }
  if (stopped_cleanly_.load(std::memory_order_acquire)) {
    // Stop() already halted the controller, drained pending work, and closed
    // phy_ to signal host teardown; skip further MMIO accesses because the PHY
    // may already have gated clocks or powered down the controller.
    ShutdownDdkInteractionDispatcher();
    FinalizeTeardown();
    return;
  }

  const USBCMD cmd = USBCMD::Get(cap_length_).ReadFrom(&mmio_.value());
  const bool hardware_removed = cmd.reg_value() == std::numeric_limits<uint32_t>::max();
  TeardownHardwareAndDispatchers(
      "destruction",
      /*wait_for_halt=*/!hardware_removed && (cmd.ENABLE() || !IsControllerHalted()),
      /*remask_after_stop=*/!hardware_removed);
  FinalizeTeardown();
}

// USB HCI protocol implementation.
void UsbXhci::UsbHciRequestQueue(usb_request_t* usb_request,
                                 const usb_request_complete_callback_t* complete_cb) {
  Request request(usb_request, *complete_cb, sizeof(usb_request_t));

  request.TraceFlow();

  if (!IsValidDeviceId(request.request()->header.device_id)) {
    request.Complete(ZX_ERR_INVALID_ARGS, 0);
    return;
  }
  uint8_t ep_addr = request.request()->header.ep_address;
  if (!IsValidEndpointAddress(ep_addr)) {
    request.Complete(ZX_ERR_INVALID_ARGS, 0);
    return;
  }
  if (!running_) {
    request.Complete(ZX_ERR_IO_NOT_PRESENT, 0);
    return;
  }
  auto state = GetDeviceState(request.request()->header.device_id);
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    request.Complete(ZX_ERR_IO_NOT_PRESENT, 0);
    return;
  }
  Endpoint* ep;
  uint8_t slot;
  uint8_t ep_index = XhciEndpointIndex(ep_addr);
  {
    fbl::AutoLock lock(&state->transaction_lock());
    slot = state->GetSlot();
    if (!running_ || !slot || state->IsDisconnecting()) {
      lock.release();
      request.Complete(ZX_ERR_IO_NOT_PRESENT, 0);
      return;
    }
    if (unlikely(ep_addr == 0)) {
      ep = &state->GetEndpoint();
    } else {
      ep = &state->GetEndpoint(ep_index - 1);
    }
  }
  if (!ep->QueueRequestOnState(*state, std::move(request))) {
    return;
  }
  if (!running_) {
    return;
  }
  if (unlikely(ep_addr == 0)) {
    RingDoorbell(slot, 1);
  } else {
    RingDoorbell(slot, 2 + (ep_index - 1));
  }
}

void UsbXhci::UsbHciSetBusInterface(const usb_bus_interface_protocol_t* bus_intf) {}

void UsbXhci::FinishPendingSetInterfaceOnDispatcher(zx_status_t status) {
  if (!pending_set_interface_.has_value()) {
    return;
  }
  PendingSetInterface pending = std::move(*pending_set_interface_);
  pending_set_interface_.reset();
  if (status == ZX_OK) {
    // Unblock interrupter threads waiting for bringup.
    sync_completion_signal(&bringup_);
    // Matched by busReadyMarker in tests/e2e/common_test.go.
    fdf::info("xhci: SetInterface completed, signaled bringup_");
    if (pending.completer.is_reply_needed()) {
      pending.completer.Reply(zx::ok());
    }
    return;
  }
  ClearBusClientIfMatching(pending.bus);
  if (pending.completer.is_reply_needed()) {
    pending.completer.Reply(zx::error(status));
  }
}

void UsbXhci::CancelSetInterfaceStartPollOnDispatcher(zx_status_t status) {
  set_interface_poll_task_.Cancel();
  FinishPendingSetInterfaceOnDispatcher(status);
}

void UsbXhci::PollSetInterfaceStartOnDispatcher() {
  // Value is semi arbitrary. The value only needs to be large enough that it is considered unusual
  // that the system is halted for any longer.
  static constexpr zx::duration kAbnormalHaltedDuration = zx::sec(12);

  if (!pending_set_interface_.has_value()) {
    return;
  }
  if (!running_ || stopped_cleanly_.load(std::memory_order_acquire) || !mmio_.has_value()) {
    FinishPendingSetInterfaceOnDispatcher(ZX_ERR_IO_NOT_PRESENT);
    return;
  }

  const USBSTS sts = USBSTS::Get(cap_length_).ReadFrom(&mmio_.value());
  if (sts.reg_value() == std::numeric_limits<uint32_t>::max()) {
    fdf::warn("xhci: SetInterface USBSTS read 0xFFFFFFFF; aborting controller start");
    FinishPendingSetInterfaceOnDispatcher(ZX_ERR_IO_NOT_PRESENT);
    return;
  }
  if (!sts.HCHalted()) {
    FinishPendingSetInterfaceOnDispatcher(ZX_OK);
    return;
  }

  const zx::time now = zx::clock::get_monotonic();
  const zx::duration delta_time = now - pending_set_interface_->start_time;
  if (delta_time > kAbnormalHaltedDuration && !pending_set_interface_->abnormal_logged) {
    fdf::info("Still halted after {} seconds", delta_time.to_secs());
    pending_set_interface_->abnormal_logged = true;
  }
  if (now >= pending_set_interface_->deadline) {
    fdf::error("xhci: Timed out waiting for controller to leave halted state during SetInterface");
    FinishPendingSetInterfaceOnDispatcher(ZX_ERR_TIMED_OUT);
    return;
  }

  async_dispatcher_t* driver_dispatcher = dispatcher();
  if (driver_dispatcher == nullptr ||
      set_interface_poll_task_.PostDelayed(driver_dispatcher, kStartPollInterval) != ZX_OK) {
    FinishPendingSetInterfaceOnDispatcher(ZX_ERR_BAD_STATE);
  }
}

void UsbXhci::SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) {
  if (!request.interface().is_valid()) {
    fdf::error("xhci: SetInterface called with invalid interface");
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  // Check lifecycle state directly rather than IsHaltedOrStopping(): the controller is expected
  // to be halted (HCHalted == 1) until SetInterface enables it below.
  if (!running_ || stopped_cleanly_.load(std::memory_order_acquire) || !mmio_.has_value()) {
    fdf::warn("xhci: SetInterface rejected while controller is stopped or uninitialized");
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }

  // Bind the new bus interface client, allowing re-registration if the prior peer closed.
  BusClient new_bus = std::make_shared<fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHciInterface>>(
      std::move(request.interface()));
  BusClient replaced_bus;
  {
    fbl::AutoLock _(&ddk_interaction_lock_);
    if (ddk_interaction_shutting_down_) {
      completer.Reply(zx::error(ZX_ERR_BAD_STATE));
      return;
    }
    if (IsBusClientOpen(bus_) || pending_set_interface_.has_value()) {
      fdf::error("xhci: SetInterface called while bus interface is already bound");
      completer.Reply(zx::error(ZX_ERR_ALREADY_BOUND));
      return;
    }
    replaced_bus = std::move(bus_);
    bus_ = new_bus;
  }
  replaced_bus.reset();

  // Guard USBCMD against PCIe surprise removal (all-ones MMIO read) so we never perform an RMW
  // write that asserts RESET=1 (HCRST) on a removed controller.
  USBCMD cmd = USBCMD::Get(cap_length_).ReadFrom(&mmio_.value());
  if (cmd.reg_value() == std::numeric_limits<uint32_t>::max()) {
    fdf::warn("xhci: SetInterface USBCMD read 0xFFFFFFFF; aborting controller start");
    ClearBusClientIfMatching(new_bus);
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  cmd.set_ENABLE(1).set_RESET(0).set_INTE(1).set_HSEE(1).set_EWE(0).WriteTo(&mmio_.value());

  const USBSTS sts = USBSTS::Get(cap_length_).ReadFrom(&mmio_.value());
  if (sts.reg_value() == std::numeric_limits<uint32_t>::max()) {
    fdf::warn("xhci: SetInterface USBSTS read 0xFFFFFFFF; aborting controller start");
    ClearBusClientIfMatching(new_bus);
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  if (!running_ || stopped_cleanly_.load(std::memory_order_acquire)) {
    ClearBusClientIfMatching(new_bus);
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  if (!sts.HCHalted()) {
    // Unblock interrupter threads waiting for bringup.
    sync_completion_signal(&bringup_);
    // Matched by busReadyMarker in tests/e2e/common_test.go.
    fdf::info("xhci: SetInterface completed, signaled bringup_");
    completer.Reply(zx::ok());
    return;
  }

  // Controller has not cleared HCHalted yet; poll asynchronously on dispatcher() so Stop() and
  // deferred Shutdown() are never wedged behind slow, hung, or surprise-removed hardware.
  const zx::time start_time = zx::clock::get_monotonic();
  const zx::duration timeout(start_timeout_ns_.load(std::memory_order_acquire));
  pending_set_interface_.emplace(PendingSetInterface{
      .completer = completer.ToAsync(),
      .bus = std::move(new_bus),
      .start_time = start_time,
      .deadline = start_time + timeout,
  });
  if (!set_interface_poll_task_.has_handler()) {
    set_interface_poll_task_.set_handler([this] { PollSetInterfaceStartOnDispatcher(); });
  }
  async_dispatcher_t* driver_dispatcher = dispatcher();
  if (driver_dispatcher == nullptr ||
      set_interface_poll_task_.PostDelayed(driver_dispatcher, kStartPollInterval) != ZX_OK) {
    FinishPendingSetInterfaceOnDispatcher(ZX_ERR_BAD_STATE);
  }
}
size_t UsbXhci::UsbHciGetMaxDeviceCount() {
  // Last two slots represent the virtual hubs (USB 2.0 and 3.0 respectively)
  return params_.MaxSlots() + 2;
}

zx_status_t UsbXhci::UsbHciEnableEndpoint(uint32_t device_id,
                                          const usb_endpoint_descriptor_t* ep_desc,
                                          const usb_ss_ep_comp_descriptor_t* ss_com_desc,
                                          bool enable) {
  if (!ep_desc) {
    return ZX_ERR_INVALID_ARGS;
  }

  if (!running_) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  if (!IsValidDeviceId(device_id)) {
    // TODO: Root hub endpoint support
    return ZX_ERR_OUT_OF_RANGE;
  }
  if (!IsValidEndpointAddress(ep_desc->b_endpoint_address) || ep_desc->b_endpoint_address == 0) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (!enable) {
    return RunSynchronously(kPrimaryInterrupter,
                            UsbHciDisableEndpoint(device_id, ep_desc, ss_com_desc));
  }
  return RunSynchronously(kPrimaryInterrupter,
                          UsbHciEnableEndpoint(device_id, ep_desc, ss_com_desc));
}

fpromise::promise<void, zx_status_t> UsbXhci::UsbHciEnableEndpoint(
    uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
    const usb_ss_ep_comp_descriptor_t* ss_com_desc) {
  if (!ep_desc || !IsValidDeviceId(device_id)) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  if (!IsValidEndpointAddress(ep_desc->b_endpoint_address) || ep_desc->b_endpoint_address == 0) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  auto state = GetDeviceState(device_id);
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }
  uint8_t index = 0;
  uint64_t ring_token = 0;
  TRBPromise enable_promise;
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (state->IsDisconnecting() || IsHaltedOrStopping() || !state->GetInputContext()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
    // Reject enabling an already-active endpoint (for example, when another
    // client owns the interface) instead of letting TransferRing::Init() return
    // ZX_ERR_BAD_STATE and tear down the controller.
    index = XhciEndpointIndex(ep_desc->b_endpoint_address);
    if (Endpoint* ep = state->TryGetEndpoint(index - 1); ep && ep->transfer_ring().active()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_ALREADY_BOUND);
    }
    auto context = command_ring_.AllocateContext();
    if (!context) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
    }
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();

    // Allocate the transfer ring (4.9) before touching InputContext so
    // InitEndpoint() failures need no DMA reads or rollback.
    zx_status_t status = state->InitEndpoint(
        ep_desc->b_endpoint_address, &this->interrupter(state->GetInterrupterTarget()).ring(),
        &mmio_.value());
    if (status != ZX_OK) {
      // Endpoint::Init() returns ZX_ERR_BAD_STATE if Shutdown()/Stop() races
      // after IsHaltedOrStopping(). ScheduleTask() already ignores BAD_STATE
      // once !Running(), so map !Running() failures to ZX_ERR_IO_NOT_PRESENT
      // for a consistent disconnect status while keeping Running() faults.
      if (!Running()) {
        status = ZX_ERR_IO_NOT_PRESENT;
      }
      return fpromise::make_error_promise<zx_status_t>(status);
    }

    // Read Input Slot Context (6.2.2) and raise CONTEXT_ENTRIES if needed.
    SlotContext slot_context = ReadSlotContext(input_context, slot_size_bytes_);
    const uint32_t context_entries = slot_context.CONTEXT_ENTRIES();
    if (index >= context_entries) {
      slot_context.set_CONTEXT_ENTRIES(index + 1);
    }
    ring_token = state->GetEndpoint(index - 1).transfer_ring().token();
    EndpointContext endpoint_context = {};
    CRCR trb_phys = state->GetEndpoint(index - 1).transfer_ring().phys(cap_length_);
    // Initialize endpoint context (4.3.6): CErr (0 for isoch, else 3),
    // TR dequeue pointer, max packet size, EP type, and DCS = ring RCS.
    fdescriptor::EndpointType ep_type = usb_ep_type(ep_desc);
    state->GetEndpoint(index - 1).set_ep_type(ep_type);
    if (usb_ep_is_isoch(ep_desc)) {
      state->GetEndpoint(index - 1).transfer_ring().SetIsochronous();
    }
    uint32_t ep_index = fidl::ToUnderlying(ep_type);
    if (usb_ep_is_in(ep_desc)) {
      ep_index += 4;
    }
    const uint32_t max_packet_size = le16toh(ep_desc->w_max_packet_size) & 0x07FF;
    endpoint_context.Init(static_cast<EndpointContext::EndpointType>(ep_index), trb_phys,
                          static_cast<uint16_t>(max_packet_size));
    const uint32_t slot_speed = slot_context.SPEED();
    int interval = ComputeInterval(ep_desc, slot_speed);
    if (interval == -1) {
      interval = 1;
    }
    endpoint_context.set_Interval(interval);
    // Section 6.2.3.4
    uint32_t max_burst = 0;
    if (ss_com_desc) {
      max_burst = ss_com_desc->b_max_burst;
    } else if ((slot_speed == fdescriptor::UsbSpeed::kHigh) &&
               (usb_ep_is_isoch(ep_desc) || usb_ep_is_int(ep_desc))) {
      max_burst = (le16toh(ep_desc->w_max_packet_size) >> 11) & 3;
    }
    endpoint_context.set_MaxBurstSize(max_burst);
    if (usb_ep_is_isoch(ep_desc) || usb_ep_is_int(ep_desc)) {
      const uint32_t max_esit_payload =
          (ss_com_desc && le16toh(ss_com_desc->w_bytes_per_interval) > 0)
              ? le16toh(ss_com_desc->w_bytes_per_interval)
              : (max_packet_size * (max_burst + 1));
      endpoint_context.set_MAX_ESIT_PAYLOAD_LOW(max_esit_payload & 0xFFFF);
    }
    WriteEndpointContext(input_context, slot_size_bytes_, index, endpoint_context);
    WriteSlotContext(input_context, slot_size_bytes_, slot_context);
    WriteInputControlContext(input_context,
                             {.drop_flags = 0, .add_flags = 1u | (1u << (index + 1))});
    TRB trb;
    trb.ptr = input_context.phys()[0];
    Control::Get()
        .FromValue((device_id + 1) << 24)
        .set_Type(Control::ConfigureEndpointCommand)
        .ToTrb(&trb);
    // Order uncached InputContext writes before publishing the command TRB
    // (lock order: transaction_lock_ -> command_ring_.mutex_, matching
    // UsbHciDisableEndpoint() and SubmitEp0ContextCommand()).
    DataMemoryBarrier();
    zx::result<TRBPromise> submit_result = TrySubmitCommand(trb, std::move(context));
    if (submit_result.is_error()) {
      // transaction_lock_ was held continuously from InitEndpoint(), so no
      // requests could queue on the ring and no TRB drain is needed. No TRB was
      // published or doorbell rung (same-slot InputContext serialization for
      // concurrent commands lands in https://fxrev.dev/2060972).
      RestoreEnableEndpointInputContext(input_context, slot_size_bytes_, index, context_entries);
      state->GetEndpoint(index - 1).transfer_ring().DeinitIfActive();
      return fpromise::make_error_promise<zx_status_t>(submit_result.error_value());
    }
    enable_promise = std::move(submit_result.value());
  }
  // TODO(https://fxbug.dev/42109415): Implement async support
  return enable_promise
      .then([=, this](fpromise::result<TRB*, zx_status_t>& result)
                -> fpromise::result<void, zx_status_t> {
        auto free_buffers = fit::defer([=, this] {
          Endpoint::ScopedTransferCompletion completion_guard;
          fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> trbs;
          Endpoint* ep = nullptr;
          {
            fbl::AutoLock _(&state->transaction_lock());
            ep = state->TryGetEndpoint(index - 1);
            if (!ep || !ep->transfer_ring().active() || ep->transfer_ring().token() != ring_token) {
              return;
            }
            // Order the prior IsControllerHalted() or command-completion read
            // before rewriting InputContext, draining queued requests, or
            // unpinning DMA (RestoreEnableEndpointInputContext() adds a
            // trailing barrier before unlocking and unpinning).
            BarrierBeforeRelease();
            if (!state->IsDisconnecting() && state->GetInputContext()) {
              // An in-flight UsbHciDisableEndpoint() on a higher endpoint keeps
              // its ring active() until completion calls Deinit(), so a
              // FIFO-earlier enable failure still counts it (matching prior
              // snapshot behavior) until same-slot InputContext commands are
              // serialized (https://fxrev.dev/2060972).
              RestoreEnableEndpointInputContext(*state->GetInputContext(), slot_size_bytes_, index,
                                                MaxActiveContextEntriesLocked(*state, index));
            }
            trbs = TakeCancelableTrbsLocked(*state, ep, completion_guard);
            ep->transfer_ring().DeinitIfActive();
          }
          CompleteCanceledTrbs(ep, trbs);
        });
        if (result.is_error()) {
          if (result.error() == ZX_ERR_IO_NOT_PRESENT && !IsControllerHalted()) {
            // Leave InputContext and TransferRing pinned when an in-flight
            // command is aborted on an unhalted controller; ResetAllDevices() /
            // ~DeviceState() tear them down once halted (or BTI quarantine on
            // self-termination).
            free_buffers.cancel();
          }
          return fpromise::error(result.error());
        }
        auto completion = static_cast<CommandCompletionEvent*>(result.value());
        if (completion->CompletionCode() == CommandCompletionEvent::BandwidthError) {
          // TODO(https://fxbug.dev/42068887): We could handle this by implementing bandwidth
          // negotiation (see Section 4.16.1). For now just return an error to the client.
          return fpromise::error(ZX_ERR_NO_RESOURCES);
        }
        if (completion->CompletionCode() != CommandCompletionEvent::Success) {
          fdf::error("Failed to configure endpoint: CompletionCode() == {}",
                     completion->CompletionCode());
          return fpromise::error(ZX_ERR_IO);
        }
        free_buffers.cancel();
        return fpromise::ok();
      })
      .box();
}

fpromise::promise<void, zx_status_t> UsbXhci::UsbHciDisableEndpoint(
    uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
    const usb_ss_ep_comp_descriptor_t* ss_com_desc) {
  if (!ep_desc) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  return UsbHciDisableEndpoint(device_id, ep_desc->b_endpoint_address);
}

fpromise::promise<void, zx_status_t> UsbXhci::UsbHciDisableEndpoint(uint32_t device_id,
                                                                    uint8_t ep_addr) {
  if (!IsValidDeviceId(device_id) || !IsValidEndpointAddress(ep_addr) || ep_addr == 0) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  auto state = GetDeviceState(device_id);
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }
  uint8_t index = XhciEndpointIndex(ep_addr);
  uint32_t prev_context_entries;
  uint64_t ring_token;
  TRBPromise disable_promise;
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (state->IsDisconnecting() || IsHaltedOrStopping() || !state->GetInputContext()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
    // Disabling an already-disabled endpoint is a no-op. Callers may disable on both an
    // interface alt-setting change and an endpoint close.
    Endpoint* target_ep = state->TryGetEndpoint(index - 1);
    if (!target_ep || !target_ep->transfer_ring().active()) {
      return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
    }
    // Identifies the ring this call disables. If the token has changed when the command
    // completes, that ring is gone and the endpoint has been enabled again with a new one.
    ring_token = target_ep->transfer_ring().token();
    auto context = command_ring_.AllocateContext();
    if (!context) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
    }
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    // Set the Drop Context flag for the disabled endpoint and A0 = 1 for the Slot Context,
    // and update CONTEXT_ENTRIES to the highest remaining active endpoint context index (or 1
    // for EP0 if no non-EP0 endpoints remain active), per xHCI 1.2 section 6.2.2.2.
    SlotContext slot_context = ReadSlotContext(input_context, slot_size_bytes_);
    prev_context_entries = slot_context.CONTEXT_ENTRIES();
    slot_context.set_CONTEXT_ENTRIES(MaxActiveContextEntriesLocked(*state, index));
    WriteSlotContext(input_context, slot_size_bytes_, slot_context);
    WriteInputControlContext(input_context, {.drop_flags = 1u << (index + 1), .add_flags = 1});
    TRB trb;
    trb.ptr = input_context.phys()[0];
    Control::Get()
        .FromValue((device_id + 1) << 24)
        .set_Type(Control::ConfigureEndpointCommand)
        .ToTrb(&trb);
    DataMemoryBarrier();
    // See UsbHciResetEndpointAsync() for transaction_lock_ ->
    // command_ring_.mutex_ ordering.
    disable_promise = SubmitCommand(trb, std::move(context));
  }
  // TODO(https://fxbug.dev/42109415): Implement async support
  return disable_promise
      .then([=, this](fpromise::result<TRB*, zx_status_t>& result)
                -> fpromise::result<void, zx_status_t> {
        auto restore_context_entries = fit::defer([=, this]() {
          fbl::AutoLock _(&state->transaction_lock());
          if (!state->IsDisconnecting() && state->GetInputContext()) {
            const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
            WriteInputControlContext(input_context, {.drop_flags = 0, .add_flags = 0});
            SlotContext slot_context = ReadSlotContext(input_context, slot_size_bytes_);
            slot_context.set_CONTEXT_ENTRIES(prev_context_entries);
            WriteSlotContext(input_context, slot_size_bytes_, slot_context);
          }
        });
        if (result.is_error()) {
          if (result.error() == ZX_ERR_IO_NOT_PRESENT && !IsControllerHalted()) {
            // Leave InputContext unmodified if hardware has not asserted HCHalted.
            restore_context_entries.cancel();
          }
          return fpromise::error(result.error());
        }
        auto completion = reinterpret_cast<CommandCompletionEvent*>(result.value());
        if (completion->CompletionCode() != CommandCompletionEvent::Success) {
          {
            // A concurrent disable of this endpoint may have finished first. The controller can
            // then reject this command, but the ring this call set out to disable is gone, so
            // the disable has succeeded. The slot context has been rewritten since (by that
            // disable, and by an enable if the ring's token changed), so don't roll it back.
            fbl::AutoLock _(&state->transaction_lock());
            if (state->IsDisconnecting()) {
              restore_context_entries.cancel();
              return fpromise::error(ZX_ERR_IO_NOT_PRESENT);
            }
            Endpoint* ep = state->TryGetEndpoint(index - 1);
            if (!ep || !ep->transfer_ring().active() || ep->transfer_ring().token() != ring_token) {
              restore_context_entries.cancel();
              return fpromise::ok();
            }
          }
          fdf::error("Failed to configure endpoint: CompletionCode() == {}",
                     completion->CompletionCode());
          return fpromise::error(ZX_ERR_BAD_STATE);
        }
        Endpoint::ScopedTransferCompletion completion_guard;
        fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> trbs;
        Endpoint* ep = nullptr;
        zx_status_t deinit_status;
        {
          fbl::AutoLock _(&state->transaction_lock());
          if (state->IsDisconnecting()) {
            restore_context_entries.cancel();
            return fpromise::error(ZX_ERR_IO_NOT_PRESENT);
          }
          restore_context_entries.cancel();
          ep = state->TryGetEndpoint(index - 1);
          if (!ep || !ep->transfer_ring().active() || ep->transfer_ring().token() != ring_token) {
            // A concurrent disable already tore down the ring this call set out to disable. If
            // the token changed, the endpoint has been enabled again since: leave its endpoint
            // context and its new ring alone.
            return fpromise::ok();
          }
          if (state->GetInputContext()) {
            const EndpointContext cleared_ep = {};
            WriteEndpointContext(*state->GetInputContext(), slot_size_bytes_, index, cleared_ep);
          }
          // Requests still on the ring would never complete once it is torn down.
          trbs = TakeCancelableTrbsLocked(*state, ep, completion_guard);
          deinit_status = ep->transfer_ring().Deinit();
        }
        CompleteCanceledTrbs(ep, trbs);
        // If we can't deinit the ring something is seriously wrong.
        if (deinit_status != ZX_OK) {
          return fpromise::error(ZX_ERR_BAD_STATE);
        }
        return fpromise::ok();
      })
      .box();
}

uint64_t UsbXhci::UsbHciGetCurrentFrame() {
  if (!running_) {
    return 0;
  }

  // Locking the logic below is important; without the lock, race conditions
  // were observed which led to "phantom" wraps being incorrectly counted.
  static fbl::Mutex lock;
  fbl::AutoLock _(&lock);

  uint32_t mfindex = MFINDEX::Get(runtime_offset_).ReadFrom(&mmio_.value()).INDEX();
  if (mfindex < last_mfindex_) {
    // Wrapped
    wrap_count_++;
  }

  last_mfindex_ = mfindex;
  uint64_t wrap_count = wrap_count_;
  // add IST + 1 to get next valid frame. spec 4.11.2.5
  // shift three to convert from 125us microframes to 1ms frames
  return (((wrap_count * (1 << 14)) + mfindex) >> 3) + ist_frames_ + 1;
}

zx_status_t UsbXhci::UsbHciConfigureHub(uint32_t device_id, usb_speed_t speed,
                                        const usb_hub_descriptor_t* desc, bool multi_tt) {
  if (!running_) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return RunSynchronously(kPrimaryInterrupter, ConfigureHubAsync(device_id, speed, desc, multi_tt));
}
// Downstream hub port enumeration (USB 2.0 Specification Sections 9.1.2 and 11.12,
// https://www.usb.org/document-library/usb-20-specification; Intel xHCI 1.2 Specification
// Sections 4.3 and 6.2.2,
// https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf)
// issues Enable Slot / Address Device commands and EP0 GET_DESCRIPTOR control transfers. Run via
// RunSynchronously() so enumeration aborts with ZX_ERR_IO_NOT_PRESENT instead of blocking
// indefinitely if the controller halts or stops.
zx_status_t UsbXhci::UsbHciHubDeviceAdded(uint32_t device_id, uint32_t port, usb_speed_t speed) {
  if (!running_) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return RunSynchronously(kPrimaryInterrupter, UsbHciHubDeviceAddedAsync(device_id, port, speed));
}

zx_status_t UsbXhci::UsbHciHubDeviceRemoved(uint32_t hub_id, uint32_t port) {
  if (!running_) {
    return ZX_OK;
  }
  if (!IsValidDeviceId(hub_id) || port == 0 || port > std::size(HubInfo{}.port_to_device)) {
    return ZX_ERR_INVALID_ARGS;
  }
  auto hub_state = GetDeviceState(hub_id);
  if (!hub_state) {
    return ZX_OK;
  }
  uint32_t device_id;
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    // In the case where the hub itself is unplugged,
    // we will likely have torn down the hub state
    // prior to teardown of devices connected to said hub.
    // If this is the case, just return OK.
    // Teardown of child devices will complete asynchronously
    if (hub_state->IsDisconnecting() || !hub_state->GetHubLocked()) {
      return ZX_OK;
    }
    auto device_id_opt =
        std::exchange(hub_state->GetHubLocked()->port_to_device[port - 1], std::nullopt);
    if (!device_id_opt) {
      return ZX_ERR_IO_NOT_PRESENT;
    }
    device_id = *device_id_opt;
  }
  // Per Intel xHCI 1.2 Specification Section 4.6.4 (Disable Slot), removing a downstream port must
  // only disable the child device slot, never the parent hub's own slot.
  if (!IsValidDeviceId(device_id) || device_id == hub_id) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  auto device_state = GetDeviceState(device_id);
  if (!device_state) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  // Disconnect the device and every device downstream of it if it is a hub. Disable the slots
  // before completing pending requests. Completing a request unpins its buffers, and the
  // controller may still be accessing them until the slot is disabled.
  // Hold removal state in a shared_ptr because RunSynchronously() may return early on
  // halt/teardown while the scheduled promise still resides on the interrupter executor.
  struct RemovalState {
    std::vector<fbl::RefPtr<DeviceState>> targets;
    std::vector<fbl::RefPtr<DeviceState>> removable_downstream;
    bool root_drained = false;
    zx_status_t root_error = ZX_OK;
  };
  auto removal = std::make_shared<RemovalState>();
  zx_status_t sync_status = RunSynchronously(
      kPrimaryInterrupter,
      fpromise::make_promise([this, device_state, removal] -> fpromise::promise<void, zx_status_t> {
        removal->targets = CollectDisconnectSubtree(device_state);
        std::vector<fpromise::promise<void, zx_status_t>> promises;
        promises.reserve(removal->targets.size());
        for (auto& t : removal->targets) {
          promises.push_back(DisableSlotCommand(*t, t));
        }
        return fpromise::join_promise_vector(std::move(promises))
            .then([this, removal](
                      fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>& results)
                      -> fpromise::result<void, zx_status_t> {
              removal->root_drained =
                  DrainDisabledSubtree(removal->targets, results, "UsbHciHubDeviceRemoved",
                                       &removal->removable_downstream, &removal->root_error);
              return fpromise::ok();
            });
      }).box());

  if (sync_status != ZX_OK) {
    return (!running_ || !IsBusConnected()) ? ZX_OK : sync_status;
  }

  if (!IsHaltedOrStopping()) {
    if (removal->root_drained && !removal->targets.empty()) {
      if (removal->targets[0]->slot_disabled_.Wait(zx::duration::infinite()) != ZX_OK) {
        Shutdown(ZX_ERR_BAD_STATE);
      }
    }
    for (auto& t : removal->removable_downstream) {
      if (t->slot_disabled_.Wait(zx::duration::infinite()) != ZX_OK) {
        Shutdown(ZX_ERR_BAD_STATE);
      }
    }
  }
  RunUntilIdle();
  if (!running_) {
    return ZX_OK;
  }
  fbl::RefPtr<DeviceState> root =
      (removal->root_drained && !removal->targets.empty()) ? removal->targets[0] : nullptr;
  struct RemoveOutcome {
    zx_status_t status = ZX_OK;
    libsync::Completion done;
  };
  std::shared_ptr<RemoveOutcome> outcome;
  std::shared_ptr<libsync::Completion> enqueued_signal;
  {
    fbl::AutoLock lock(&ddk_interaction_lock_);
    if (ddk_interaction_shutting_down_ || !ddk_interaction_dispatcher_.get()) {
      return ZX_OK;
    }
    if (IsOnDdkInteractionDispatcherLocked()) {
      lock.release();
      return RemoveSubtreeFromBusOnDdkDispatcher(root, removal->removable_downstream,
                                                 removal->root_error);
    }
    outcome = std::make_shared<RemoveOutcome>();
    const zx_status_t post_status =
        async::PostTask(ddk_interaction_dispatcher_.async_dispatcher(),
                        [this, root = std::move(root), removal = std::move(removal), outcome,
                         signal = fit::defer([outcome] { outcome->done.Signal(); })] mutable {
                          outcome->status = RemoveSubtreeFromBusOnDdkDispatcher(
                              root, removal->removable_downstream, removal->root_error);
                        });
    if (post_status != ZX_OK) {
      return ZX_OK;
    }
    enqueued_signal = std::move(hub_remove_enqueued_for_testing_);
  }
  if (enqueued_signal) {
    enqueued_signal->Signal();
  }
  outcome->done.Wait();
  return outcome->status;
}

zx_status_t UsbXhci::UsbHciHubDeviceReset(uint32_t device_id, uint32_t port) {
  return ZX_ERR_NOT_SUPPORTED;
}

zx_status_t UsbXhci::UsbHciResetEndpoint(uint32_t device_id, uint8_t ep_address) {
  return RunSynchronously(kPrimaryInterrupter, UsbHciResetEndpointAsync(device_id, ep_address));
}

fpromise::promise<void, zx_status_t> UsbXhci::UsbHciResetEndpointAsync(
    uint32_t device_id, uint8_t ep_address, const fbl::RefPtr<DeviceState>& expected_state) {
  if (!IsValidDeviceId(device_id) || !IsValidEndpointAddress(ep_address)) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  auto state = GetDeviceState(device_id);
  if (expected_state && state.get() != expected_state.get()) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }
  if (!state) {
    fdf::warn("{} expects that slot is in use. state should not be nullptr", __func__);
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }
  TransferRing* ring = nullptr;
  uint64_t ring_token = 0;
  TRBPromise reset_promise;
  {
    fbl::AutoLock _(&state->transaction_lock());
    if (!IsDeviceStateInstalled(device_id, state.get()) || state->IsDisconnecting() ||
        !state->GetSlot()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
    if (ep_address == 0) {
      ring = &state->GetEndpoint().transfer_ring();
    } else {
      Endpoint* ep = state->TryGetEndpoint(XhciEndpointIndex(ep_address) - 1);
      if (!ep) {
        return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
      }
      ring = &ep->transfer_ring();
    }
    if (!ring->active()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
    if (!ring->stalled()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
    }
    if (IsHaltedOrStopping()) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
    ring_token = ring->token();
    struct ResetEndpoint reset_command;
    reset_command.set_ENDPOINT(XhciEndpointIndex(ep_address) + 1);
    reset_command.set_SLOT(state->GetSlot());
    auto context = command_ring_.AllocateContext();
    if (!context) {
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
    }
    // Hold transaction_lock_ across SubmitCommand() (lock order:
    // transaction_lock_ -> command_ring_.mutex_) so commands cannot race
    // behind a concurrent DisableSlotCommand().
    reset_promise = SubmitCommand(reset_command, std::move(context));
  }
  return reset_promise
      .then(
          [this, device_id, ep_address, state, ring, ring_token](
              fpromise::result<TRB*, zx_status_t>& result) -> fpromise::promise<void, zx_status_t> {
            if (result.is_error()) {
              return fpromise::make_error_promise<zx_status_t>(result.error());
            }
            CommandCompletionEvent* evt = static_cast<CommandCompletionEvent*>(result.value());
            if (evt->CompletionCode() != CommandCompletionEvent::Success) {
              return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO);
            }

            TRBPromise dequeue_promise;
            {
              fbl::AutoLock _(&state->transaction_lock());
              if (IsHaltedOrStopping() || !IsDeviceStateInstalled(device_id, state.get()) ||
                  state->IsDisconnecting() || !state->GetSlot() || !ring->active() ||
                  ring->token() != ring_token) {
                return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
              }
              auto context = command_ring_.AllocateContext();
              if (!context) {
                return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
              }
              auto res = ring->PeekCommandRingControlRegister(CapLength());
              if (res.is_error()) {
                return fpromise::make_error_promise<zx_status_t>(res.error_value());
              }
              SetTRDequeuePointer cmd;
              cmd.set_ENDPOINT(XhciEndpointIndex(ep_address) + 1);
              cmd.set_SLOT(state->GetSlot());
              cmd.SetPtr(res.value());
              dequeue_promise = SubmitCommand(cmd, std::move(context));
            }
            return dequeue_promise.then([this, device_id, state, ring,
                                         ring_token](fpromise::result<TRB*, zx_status_t>& result)
                                            -> fpromise::result<void, zx_status_t> {
              if (result.is_error()) {
                return fpromise::error(result.error());
              }
              CommandCompletionEvent* evt = static_cast<CommandCompletionEvent*>(result.value());
              if (evt->CompletionCode() != CommandCompletionEvent::Success) {
                return fpromise::error(ZX_ERR_IO);
              }
              fbl::AutoLock l(&state->transaction_lock());
              if (!IsDeviceStateInstalled(device_id, state.get()) || state->IsDisconnecting() ||
                  !state->GetSlot() || !ring->active() || ring->token() != ring_token) {
                return fpromise::error(ZX_ERR_IO_NOT_PRESENT);
              }
              ring->set_stall(false);
              return fpromise::ok();
            });
          })
      .box();
}

// TODO(https://fxbug.dev/42109966): Either decide what these reset methods should do,
// or get rid of them.
zx_status_t UsbXhci::UsbHciResetDevice(uint32_t hub_address, uint32_t device_id) {
  return ZX_ERR_NOT_SUPPORTED;
}

size_t UsbXhci::UsbHciGetMaxTransferSize(uint32_t device_id, uint8_t ep_address) {
  if (!IsValidDeviceId(device_id) || !IsValidEndpointAddress(ep_address)) {
    return 0;
  }
  auto state = GetDeviceState(device_id);
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    return 0;
  }

  fbl::AutoLock _(&state->transaction_lock());
  if (state->IsDisconnecting()) {
    return 0;
  }
  return SIZE_MAX;
}

zx_status_t UsbXhci::UsbHciCancelAll(uint32_t device_id, uint8_t ep_address) {
  if (!running_) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return RunSynchronously(kPrimaryInterrupter, UsbHciCancelAllAsync(device_id, ep_address));
}

fpromise::promise<void, zx_status_t> UsbXhci::UsbHciCancelAllAsync(uint32_t device_id,
                                                                   uint8_t ep_address) {
  if (!IsValidDeviceId(device_id) || !IsValidEndpointAddress(ep_address)) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_INVALID_ARGS);
  }
  auto state = GetDeviceState(device_id);
  if (!state) {
    return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
  }

  auto drain_and_complete = [state, ep_address] {
    Endpoint::ScopedTransferCompletion completion_guard;
    fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> trbs;
    Endpoint* ep = nullptr;
    {
      fbl::AutoLock _(&state->transaction_lock());
      ep = GetEndpointForAddressLocked(*state, ep_address);
      trbs = TakeCancelableTrbsLocked(*state, ep, completion_guard);
    }
    CompleteCanceledTrbs(ep, trbs);
  };

  TRBPromise stop_promise;
  std::optional<uint64_t> initial_ring_token;
  {
    fbl::AutoLock state_lock(&state->transaction_lock());
    if (!IsDeviceStateInstalled(device_id, state.get()) || state->IsDisconnecting() ||
        !state->GetSlot()) {
      state_lock.release();
      if (IsControllerHalted()) {
        drain_and_complete();
      }
      return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
    }
    Endpoint* initial_ep = GetEndpointForAddressLocked(*state, ep_address);
    if (initial_ep && initial_ep->transfer_ring().active()) {
      initial_ring_token = initial_ep->transfer_ring().token();
    }
    if (IsHaltedOrStopping()) {
      stop_promise =
          fpromise::make_result_promise<TRB*, zx_status_t>(fpromise::error(ZX_ERR_IO_NOT_PRESENT))
              .box();
    } else {
      StopEndpoint stop;
      uint8_t index = static_cast<uint8_t>(XhciEndpointIndex(ep_address) + 1);
      stop.set_ENDPOINT(index);
      stop.set_SLOT(state->GetSlot());
      auto context = command_ring_.AllocateContext();
      if (!context) {
        return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
      }
      // See UsbHciResetEndpointAsync() for transaction_lock_ ->
      // command_ring_.mutex_ ordering.
      stop_promise = SubmitCommand(stop, std::move(context));
    }
  }
  return stop_promise
      .then(
          [this, device_id, ep_address, state, initial_ring_token, drain_and_complete](
              fpromise::result<TRB*, zx_status_t>& result) -> fpromise::promise<void, zx_status_t> {
            if (result.is_error()) {
              if (result.error() == ZX_ERR_IO_NOT_PRESENT && IsControllerHalted()) {
                drain_and_complete();
                return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
              }
              return fpromise::make_error_promise<zx_status_t>(result.error());
            }
            auto completion_event = static_cast<CommandCompletionEvent*>(result.value());
            auto completion_code = completion_event->CompletionCode();
            zx_status_t status =
                (completion_code == CommandCompletionEvent::Success) ? ZX_OK : ZX_ERR_IO;
            if (status != ZX_OK) {
              return fpromise::make_error_promise<zx_status_t>(status);
            }
            // We can now move everything off of the transfer ring starting at the dequeue pointer
            Endpoint::ScopedTransferCompletion completion_guard;
            fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> trbs;
            std::optional<zx::result<TransferRing::EnqueueSnapshot>> new_dequeue;
            Endpoint* ep = nullptr;
            {
              fbl::AutoLock _(&state->transaction_lock());
              ep = GetEndpointForAddressLocked(*state, ep_address);
              if (!IsDeviceStateInstalled(device_id, state.get()) || state->IsDisconnecting() ||
                  !state->GetSlot()) {
                if (initial_ring_token.has_value() && ep && ep->transfer_ring().active() &&
                    ep->transfer_ring().token() == *initial_ring_token) {
                  trbs = TakeCancelableTrbsLocked(*state, ep, completion_guard);
                }
              } else {
                if (!initial_ring_token.has_value() || !ep || !ep->transfer_ring().active() ||
                    ep->transfer_ring().token() != *initial_ring_token) {
                  return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
                }
                auto& transfer_ring = ep->transfer_ring();
                trbs = TakeCancelableTrbsLocked(*state, ep, completion_guard);
                if (!trbs.is_empty()) {
                  // Capture enqueue pointer, PCS, and dequeue generation under
                  // transaction_lock() and a single TransferRing::mutex_ lock
                  // before CompleteCanceledTrbs() without expanding the ring so
                  // re-entrant queues cannot move SetTRDequeuePointer past them
                  // (endpoint doorbell fencing is tracked separately).
                  // Draining above leaves last_pending_seq == 0; only crcr
                  // and dequeue_generation are used below.
                  // TODO(https://fxrev.dev/2011901): Snapshot before
                  // draining for CompleteCancelToSnapshot() and retire
                  // AdvanceDequeueIfUnchanged().
                  new_dequeue = transfer_ring.PeekEnqueueSnapshot(CapLength());
                }
              }
            }
            CompleteCanceledTrbs(ep, trbs);
            trbs.clear();
            completion_guard = {};

            if (!new_dequeue.has_value()) {
              return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
            }
            if (new_dequeue->is_error()) {
              return fpromise::make_error_promise<zx_status_t>(new_dequeue->error_value());
            }

            // Advance the hardware dequeue pointer and DCS past the drained TDs to
            // the enqueue snapshot captured above.
            TRBPromise dequeue_promise;
            {
              fbl::AutoLock _(&state->transaction_lock());
              if (IsHaltedOrStopping() || !IsDeviceStateInstalled(device_id, state.get()) ||
                  state->IsDisconnecting() || !state->GetSlot() || !ep->transfer_ring().active() ||
                  ep->transfer_ring().token() != *initial_ring_token) {
                return fpromise::make_error_promise<zx_status_t>(ZX_ERR_IO_NOT_PRESENT);
              }
              SetTRDequeuePointer cmd;
              cmd.set_ENDPOINT(XhciEndpointIndex(ep_address) + 1);
              cmd.set_SLOT(state->GetSlot());
              cmd.SetPtr(new_dequeue->value().crcr);
              auto context = command_ring_.AllocateContext();
              if (!context) {
                return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
              }
              dequeue_promise = SubmitCommand(cmd, std::move(context));
            }
            return dequeue_promise.then(
                [this, device_id, state, ep_address, expected_ring_token = *initial_ring_token,
                 target_phys = new_dequeue->value().crcr.PTR(),
                 expected_dequeue_generation = new_dequeue->value().dequeue_generation](
                    fpromise::result<TRB*, zx_status_t>& result)
                    -> fpromise::result<void, zx_status_t> {
                  if (result.is_error()) {
                    return fpromise::error(result.error());
                  }
                  auto completion_event = static_cast<CommandCompletionEvent*>(result.value());
                  auto completion_code = completion_event->CompletionCode();
                  bool command_success = completion_code == CommandCompletionEvent::Success;
                  zx_status_t status = command_success ? ZX_OK : ZX_ERR_IO;
                  if (status != ZX_OK) {
                    return fpromise::error(status);
                  }
                  {
                    fbl::AutoLock _(&state->transaction_lock());
                    Endpoint* ep = GetEndpointForAddressLocked(*state, ep_address);
                    if (!IsHaltedOrStopping() && IsDeviceStateInstalled(device_id, state.get()) &&
                        !state->IsDisconnecting() && state->GetSlot() && ep &&
                        ep->transfer_ring().active() &&
                        ep->transfer_ring().token() == expected_ring_token) {
                      ep->transfer_ring().AdvanceDequeueIfUnchanged(expected_dequeue_generation,
                                                                    target_phys);
                    }
                  }
                  return fpromise::ok();
                });
          })
      .box();
}

size_t UsbXhci::UsbHciGetRequestSize() { return Request::RequestSize(sizeof(usb_request_t)); }

void UsbXhci::RemoveControllerOnError(zx_status_t status) {
  if (status == ZX_OK) {
    return;
  }
  // If we're shutting down due to an error (not just regular unbind)
  // ensure that we remove the device.
  if (status == ZX_ERR_IO_NOT_PRESENT) {
    fdf::warn("xHCI surprise-removed or unplugged, shutting down: {}",
              zx_status_get_string(status));
  } else {
    fdf::error("Internal xhci error, shutting down with error: {}", zx_status_get_string(status));
  }
  if (controller_.is_valid()) {
    auto result = controller_->Remove();
    if (!result.ok()) {
      fdf::error("Failed to remove node {}", result.FormatDescription().c_str());
    }
    controller_ = {};
  }
}

void UsbXhci::ScheduleRemoveControllerOnError(zx_status_t status) {
  if (status == ZX_OK) {
    return;
  }
  async_dispatcher_t* driver_dispatcher = dispatcher();
  if (driver_dispatcher == nullptr) {
    fdf::warn("Failed to schedule controller node removal ({}): driver dispatcher unavailable",
              zx_status_get_string(status));
    return;
  }
  const fdf::UnownedDispatcher current_dispatcher = fdf::Dispatcher::GetCurrent();
  if (current_dispatcher->get() != nullptr &&
      current_dispatcher->async_dispatcher() == driver_dispatcher) {
    if (halt_poll_state_ != DeferredHaltPollState::kStopped) {
      RemoveControllerOnError(status);
    }
    return;
  }
  const zx_status_t post_status = async::PostTask(driver_dispatcher, [this, status] {
    if (halt_poll_state_ != DeferredHaltPollState::kStopped) {
      RemoveControllerOnError(status);
    }
  });
  if (post_status != ZX_OK) {
    fdf::warn("Failed to schedule controller node removal ({}): {}", zx_status_get_string(status),
              zx_status_get_string(post_status));
  }
}

void UsbXhci::Shutdown(zx_status_t status) {
  const bool was_running = running_.exchange(false);
  if (stopped_cleanly_.load(std::memory_order_acquire)) {
    return;
  }
  auto finish_shutdown = [this, was_running, status] {
    if (AssertControllerHaltedOrTerminate("Shutdown")) {
      if (DrainPendingOnce()) {
        for (auto& it : interrupters_) {
          it.ring().RunUntilIdle();
        }
      }
    }
    if (was_running) {
      ScheduleRemoveControllerOnError(status);
    }
  };
  if (CanBlockCurrentThread()) {
    WaitForControllerHalt("Shutdown");
    finish_shutdown();
    return;
  }
  InitiateControllerHalt();
  if (IsControllerHalted()) {
    finish_shutdown();
    return;
  }
  // Offload the bounded USBSTS.HCHalted poll, command/transfer-ring drain, and
  // controller_->Remove() onto the default driver dispatcher() via a delayed async::TaskClosure
  // poll loop (canceled in Stop()) so we never stall kPrimaryInterrupter, never deadlock behind an
  // in-flight bus.AddDevice() waiting on EP0 transfers on ddk_interaction_dispatcher_, and never
  // begin unbinding usb-bus / child class drivers before hardware halts and active transfer rings
  // are drained.
  if (async_dispatcher_t* driver_dispatcher = dispatcher(); driver_dispatcher != nullptr) {
    const zx_status_t post_status = async::PostTask(driver_dispatcher, [this, was_running, status] {
      StartDeferredShutdownOnDispatcher(was_running, status);
    });
    if (post_status == ZX_OK) {
      return;
    }
    fdf::warn("Failed to offload Shutdown halt poll (driver dispatcher unavailable: {})",
              zx_status_get_string(post_status));
  } else {
    fdf::warn("Failed to offload Shutdown halt poll (driver dispatcher unavailable)");
  }
  // Do not invoke finish_shutdown() while !IsControllerHalted(): hardware may still be within its
  // 16 ms halt window, and Stop() / ~UsbXhci() will perform the bounded wait before deciding
  // whether to self-terminate.
}

zx_status_t UsbXhci::InitQuirks() {
  fuchsia_hardware_pci::wire::DeviceInfo info;
  auto status = pci_.GetDeviceInfo(&info);
  if (status == ZX_ERR_PEER_CLOSED) {
    // Reset.
    pci_ = {};
  }
  if (status != ZX_OK) {
    return status;
  }
  if ((info.vendor_id == 0x1033) && (info.device_id == 0x194)) {
    qemu_quirk_ = true;
  }
  if ((info.vendor_id) == 0x8086 && (info.device_id == 0x8C31)) {
    // TODO(bbosak): Implement stub EHCI driver so we can properly
    // do the handoff in case the BIOS is managing a device on EHCI.
    // Quirk for some older Intel chipsets
    // Switch ports from EHCI to XHCI.
    uint32_t ports_available;
    pci_.ReadConfig32(0xdc, &ports_available);
    if (ports_available) {
      pci_.WriteConfig32(0xd8, ports_available);
    }
    // Route power and data lines for USB 2.0 ports
    pci_.ReadConfig32(0xd4, &ports_available);
    if (ports_available) {
      pci_.WriteConfig32(0xD0, ports_available);
    }
    // Handoff takes 5 seconds if we're contending with the EHCI controller.
    // (have to wait for enumeration to time out)
    sleep(5);
  }

  return ZX_OK;
}

zx_status_t UsbXhci::InitPci() {
  // Perform vendor-specific workarounds.
  auto status = InitQuirks();
  if (status != ZX_OK) {
    return status;
  }
  // PCIe interface supports cache snooping
  has_coherent_cache_ = true;
  // Initialize MMIO
  std::optional<fdf::MmioBuffer> buffer;
  status = pci_.MapMmio(0, ZX_CACHE_POLICY_UNCACHED_DEVICE, &buffer);
  if (status != ZX_OK) {
    return status;
  }
  mmio_ = std::move(*buffer);
  irq_count_ =
      std::min(kMaxInterrupters,
               static_cast<uint16_t>(HCSPARAMS1::Get().ReadFrom(&mmio_.value()).MaxIntrs()));

  // Make sure irq_count_ doesn't exceed supported max PCI IRQs.
  fuchsia_hardware_pci::wire::InterruptModes modes{};
  pci_.GetInterruptModes(&modes);
  uint32_t mode_irq_max = std::max(static_cast<uint16_t>(modes.msi_count), modes.msix_count);
  irq_count_ = std::min(irq_count_, static_cast<uint16_t>(mode_irq_max));
  status = pci_.ConfigureInterruptMode(irq_count_, /*out_mode=*/nullptr);
  if (status != ZX_OK) {
    return status;
  }
  fbl::AllocChecker ac;
  interrupters_ = fbl::MakeArray<Interrupter>(&ac, irq_count_);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  for (uint16_t i = 0; i < irq_count_; i++) {
    status = pci_.MapInterrupt(i, &interrupter(i).GetIrq());
    if (status != ZX_OK) {
      return status;
    }
  }
  status = pci_.SetBusMastering(true);
  if (status != ZX_OK) {
    return status;
  }
  return ZX_OK;
}

zx_status_t UsbXhci::InitMmio() {
  if (!pdev_.is_valid()) {
    return ZX_ERR_IO_INVALID;
  }
  zx::result mmio = pdev_.MapMmio(0);
  if (mmio.is_error()) {
    fdf::error("Failed to map mmio: {}", mmio);
    return mmio.status_value();
  }
  mmio_ = std::move(*mmio);
  irq_count_ = static_cast<uint16_t>(HCSPARAMS1::Get().ReadFrom(&mmio_.value()).MaxIntrs());
  if (zx::result<fdf::PDev::DeviceInfo> dev_info = pdev_.GetDeviceInfo(); dev_info.is_ok()) {
    irq_count_ =
        std::max<uint16_t>(1, std::min(irq_count_, static_cast<uint16_t>(dev_info->irq_count)));
  } else {
    irq_count_ = 1;
  }
  fbl::AllocChecker ac;
  interrupters_ = fbl::MakeArray<Interrupter>(&ac, irq_count_);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  for (uint16_t i = 0; i < irq_count_; i++) {
    zx::result interrupt = pdev_.GetInterrupt(i, 0);
    if (interrupt.is_error()) {
      fdf::error("Failed to get interrupt {}: {}", i, interrupt);
      return interrupt.status_value();
    }
    interrupter(i).GetIrq() = std::move(interrupt.value());
  }
  if (incoming_) {
    // Optional service: absent on PCI and PHY-less MMIO platforms.
    zx::result phy_client = incoming_->Connect<fuchsia_hardware_usb_phy::Service::Device>("xhci");
    if (phy_client.is_ok() && phy_client->is_valid()) {
      phy_.Bind(std::move(*phy_client));
    } else if (phy_client.is_error() && phy_client.error_value() != ZX_ERR_NOT_FOUND) {
      fdf::warn("xhci: Failed to connect to optional UsbPhy service: {}", phy_client);
    }
  }
  return ZX_OK;
}

void UsbXhci::ParseSupportedProtocol() {
  HCCPARAMS1 hcc = HCCPARAMS1::Get().ReadFrom(&mmio_.value());
  if (hcc.ReadFrom(&mmio_.value()).xECP()) {
    XECP current = XECP::Get(hcc).ReadFrom(&mmio_.value());
    while (true) {
      if (current.ID() == XECP::SupportedProtocol) {
        auto word0 = CapabilityRegWord0::Get(current).ReadFrom(&mmio_.value());
        auto word2 = CapabilityRegWord2::Get(current).ReadFrom(&mmio_.value());

        fdf::info(
            "xhci: Supported protocol info: Revision={}.{} USB{} port_offset={} port_count={}",
            word0.MAJOR_REVISION(), word0.MINOR_REVISION(), word0.MAJOR_REVISION(),
            word2.PortOffset(), word2.PortCount());
      }
      if (!current.NEXT()) {
        break;
      }
      current = current.Next().ReadFrom(&mmio_.value());
    }
  }
}

void UsbXhci::BiosHandoff() {
  HCCPARAMS1 hcc = HCCPARAMS1::Get().ReadFrom(&mmio_.value());
  if (hcc.ReadFrom(&mmio_.value()).xECP()) {
    XECP current = XECP::Get(hcc).ReadFrom(&mmio_.value());
    while (true) {
      if (current.ID() == XECP::UsbLegacySupport) {
        // Check is BIOS owns the host controller. If so, signal BIOS.
        if (current.reg_value() & kBiosOwned) {
          current.set_reg_value(current.reg_value() | kOSOwned).WriteTo(&mmio_.value());

          // Wait for control transfer.
          current = current.ReadFrom(&mmio_.value());
          while (current.reg_value() & kBiosOwned) {
            current = current.ReadFrom(&mmio_.value());
            usleep(10);
          };
        }
      }
      if (!current.NEXT()) {
        break;
      }
      current = current.Next().ReadFrom(&mmio_.value());
    }
  }
}

void UsbXhci::ResetController() {
  USBCMD::Get(cap_length_).ReadFrom(&mmio_.value()).set_ENABLE(0).WriteTo(&mmio_.value());
  while (!USBSTS::Get(cap_length_).ReadFrom(&mmio_.value()).HCHalted()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  while (USBSTS::Get(cap_length_).ReadFrom(&mmio_.value()).CNR()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  USBCMD::Get(cap_length_).ReadFrom(&mmio_.value()).set_RESET(1).WriteTo(&mmio_.value());
  while (USBCMD::Get(cap_length_).ReadFrom(&mmio_.value()).RESET()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  while (USBSTS::Get(cap_length_).ReadFrom(&mmio_.value()).CNR()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  // Intel xHCI 1.2 §4.2, §5.4.1 Table 5-20 (R/S, HCRST), §5.4.2 Table 5-21
  // (HCH, CNR): once HCRST and CNR clear while HCH == 1, notify the optional
  // UsbPhy so platform PHY drivers can restore host-mode state before
  // HciFinalize().
  NotifyPhyConnectStatus();
}

void UsbXhci::NotifyPhyConnectStatus() {
  if (!phy_.is_valid()) {
    return;
  }
  auto res = phy_->ConnectStatusChanged({{.connected = true, .wake_lease = {}}});
  if (res.is_ok()) {
    return;
  }
  if (res.error_value().is_framework_error() &&
      res.error_value().framework_error().is_peer_closed()) {
    // Expected on platforms without an offered UsbPhy service or if the PHY
    // disconnects during teardown. Clear the client so Stop() does not retain
    // a closed channel.
    fdf::debug("xhci: Optional UsbPhy channel closed after HCRST");
    phy_ = {};
    return;
  }
  fdf::warn("xhci: UsbPhy post-HCRST notification failed: {}",
            res.error_value().FormatDescription());
}

zx::result<> UsbXhci::Init(std::unique_ptr<dma_buffer::BufferFactory> buffer_factory) {
  auto cleanup_init = fit::defer([this] { CleanupFailedInit(); });
  buffer_factory_ = std::move(buffer_factory);

  // Initialize either the PCI or MMIO structures first
  zx_status_t status;
  if (pci_.is_valid()) {
    status = InitPci();
    if (status != ZX_ERR_PEER_CLOSED && status != ZX_OK) {
      fdf::error("PCI initialization failed with: {}", zx_status_get_string(status));
      return zx::error(status);
    }
  }
  // Because pci_.is_valid() may have changed in InitQuirks().
  if (!pci_.is_valid()) {
    status = InitMmio();
    if (status != ZX_OK) {
      fdf::error("MMIO initialization failed with: {}", zx_status_get_string(status));
      return zx::error(status);
    }
  }
  // Perform the BIOS handoff if necessary
  BiosHandoff();

  // Read Supported Protocol Capabilities if available.
  ParseSupportedProtocol();

  // At startup the device is in an unknown state
  // Reset the xHCI to place everything in its well-defined
  // initial state.
  uint8_t cap_length = CapLength::Get().ReadFrom(&mmio_.value()).Length();
  cap_length_ = cap_length;
  // Perform xHCI reset process
  ResetController();
  // Finish HCI initialization
  status = HciFinalize();
  if (status != ZX_OK) {
    fdf::error("xHCI initialization failed with {}", zx_status_get_string(status));
    return zx::error(status);
  }
  status = CreateNode();
  if (status != ZX_OK) {
    fdf::error("Failed to create node {}", zx_status_get_string(status));
    return zx::error(status);
  }
  cleanup_init.cancel();
  return zx::ok();
}

zx_status_t UsbXhci::HciFinalize() {
  hcc_ = HCCPARAMS1::Get().ReadFrom(&mmio_.value());
  HCSPARAMS1 hcsparams1 = HCSPARAMS1::Get().ReadFrom(&mmio_.value());

  // Initialize Inspect values
  HciVersion hci_version = HciVersion::Get().ReadFrom(&mmio_.value());
  inspect_.Init(inspector_->root(), hci_version.reg_value(), hcsparams1, hcc_);

  // Reset Warm Reset Change (WRC) bit if necessary (see Table 5-27, bit 19 in Section 5.4.8,
  // xHCI specification). This is done to acknowledge any warm reset done during bootup.
  for (uint16_t i = 0; i < hcsparams1.MaxPorts(); i++) {
    auto sc = PORTSC::Get(cap_length_, i + 1).ReadFrom(&mmio_.value());
    if (sc.WRC()) {
      sc.set_WRC(sc.WRC()).WriteTo(&mmio_.value());
    }
  }

  zx_status_t status;
  is_32bit_ = !hcc_.AC64();
  params_ = hcsparams1;
  CONFIG::Get(cap_length_)
      .ReadFrom(&mmio_.value())
      .set_MaxSlotsEn(hcsparams1.MaxSlots())
      .WriteTo(&mmio_.value());
  {
    zx::bti bti;
    if (pci_.is_valid()) {
      if (status = pci_.GetBti(0, &bti); status != ZX_OK) {
        fdf::error("pci_.GetBti(): {}", zx_status_get_string(status));
        return ZX_ERR_INTERNAL;
      }
    } else {
      zx::result result = pdev_.GetBti(0);
      if (result.is_error()) {
        fdf::error("Failed to get bti: {}", result);
        return result.status_value();
      }
      bti = std::move(result.value());
    }
    bti_ = std::move(bti);
  }
  // ResetController() has already halted and reset the hardware, so any DMA pages quarantined by
  // a previous driver instance (e.g. after a halt timeout) can now be safely reclaimed.
  if (status = bti_.release_quarantine(); status != ZX_OK) {
    fdf::error("Failed to release BTI quarantine: {}", zx_status_get_string(status));
    return status;
  }
  uint32_t page_size = USB_PAGESIZE::Get(cap_length_).ReadFrom(&mmio_.value()).PageSize() << 12;
  page_size_ = page_size;
  // TODO(bbosak): Correct this to use variable alignment when we get kernel
  // support for this.
  if (page_size != zx_system_get_page_size()) {
    fdf::error("xHC page size differs from platform page size");
    return ZX_ERR_INTERNAL;
  }
  uint32_t align_log2 = 0;

  status = buffer_factory_->CreatePaged(bti_, zx_system_get_page_size(),
                                        dma_buffer::CacheOptions::kDisabled, &dcbaa_buffer_);
  if (status != ZX_OK) {
    fdf::error("buffer_factory_->CreatePaged(): {}", zx_status_get_string(status));
    return ZX_ERR_INTERNAL;
  }
  if (is_32bit_ && (dcbaa_buffer_->phys()[0] >= UINT32_MAX)) {
    fdf::error("xHC using 32bit mode but dcbaa buffer address overflows 32bits");
    return ZX_ERR_INTERNAL;
  }
  uint64_t* dcbaa = static_cast<uint64_t*>(dcbaa_buffer_->virt());
  fbl::AllocChecker ac;
  HCSPARAMS2 hcsparams2 = HCSPARAMS2::Get().ReadFrom(&mmio_.value());
  auto ist = hcsparams2.IST();
  ist_frames_ = (ist & 0x8) ? /* frames */ (ist & 0x7)
                            : /* microframes */ RoundUp(ist & 0x7, kMicroframesPerFrame);
  RuntimeRegisterOffset offset = RuntimeRegisterOffset::Get().ReadFrom(&mmio_.value());
  runtime_offset_ = offset;
  // Per Intel xHCI 1.2 Section 5.3.4 (Table 5-11), Max Scratchpad Buffers is the 10-bit count
  // formed by (Max Scratchpad Bufs Hi << 5) | Max Scratchpad Bufs Lo. When positive, DCBAA[0]
  // points to a Scratchpad Buffer Array populated with all 0..max_scratchpad_buffers - 1
  // page-sized buffer addresses (Sections 4.20 and 6.6); when 0, DCBAA[0] shall be 0 (Section 6.1,
  // Table 6-1). See:
  // https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/extensible-host-controler-interface-usb-xhci.pdf
  uint32_t max_scratchpad_buffers =
      hcsparams2.MAX_SCRATCHPAD_BUFFERS_LOW() | (hcsparams2.MAX_SCRATCHPAD_BUFFERS_HIGH() << 5);
  if (max_scratchpad_buffers > 0) {
    scratchpad_buffers_ =
        fbl::MakeArray<std::unique_ptr<dma_buffer::ContiguousBuffer>>(&ac, max_scratchpad_buffers);
    if (!ac.check()) {
      fdf::error("fbl::MakeArray<std::unique_ptr<dma_buffer::ContiguousBuffer>> allocation fails");
      return ZX_ERR_NO_MEMORY;
    }
    if (fbl::round_up(max_scratchpad_buffers * sizeof(uint64_t), zx_system_get_page_size()) >
        zx_system_get_page_size()) {
      // We can't create multi-page contiguously physical uncached buffers.
      // This is presently not supported in the kernel.
      // TODO(b/409558323): The above comment is no longer true.
      fdf::error("physically-contiguous buffer exceeds system pagesize");
      return ZX_ERR_NOT_SUPPORTED;
    }
    status = buffer_factory_->CreatePaged(bti_, zx_system_get_page_size(),
                                          dma_buffer::CacheOptions::kDisabled,
                                          &scratchpad_buffer_array_);
    if (status != ZX_OK) {
      fdf::error("buffer_factory_->CreatePaged(scratchpad_buffer_array): {}",
                 zx_status_get_string(status));
      return ZX_ERR_INTERNAL;
    }
    if (is_32bit_ && (scratchpad_buffer_array_->phys()[0] >= UINT32_MAX)) {
      fdf::error("xHC using 32bit mode but scratchpad buffer[0] address overflows 32bits");
      return ZX_ERR_INTERNAL;
    }
    uint64_t* scratchpad_buffer_array = static_cast<uint64_t*>(scratchpad_buffer_array_->virt());
    for (size_t i = 0; i < max_scratchpad_buffers; i++) {
      status = buffer_factory_->CreateContiguous(
          bti_, page_size, align_log2, dma_buffer::CacheOptions::kEnabled, &scratchpad_buffers_[i]);
      if (status != ZX_OK) {
        fdf::error("buffer_factory_->CreateContiguous(buffer[{}]): {}", i,
                   zx_status_get_string(status));
        return ZX_ERR_INTERNAL;
      }
      if (is_32bit_ && (scratchpad_buffers_[i]->phys() >= UINT32_MAX)) {
        fdf::error("xHC using 32bit mode but scratchpad buffer[{}] address overflows 32bits", i);
        return ZX_ERR_INTERNAL;
      }
      scratchpad_buffer_array[i] = scratchpad_buffers_[i]->phys();
    }
    dcbaa[0] = scratchpad_buffer_array_->phys()[0];
  } else {
    dcbaa[0] = 0;
  }
  {
    fbl::AutoLock _(&device_state_lock_);
    dcbaa_ = dcbaa;
  }
  max_slots_ = hcsparams1.MaxSlots();
  slot_size_bytes_ = hcc_.CSZ() == 1 ? 64 : 32;
  auto device_states = fbl::MakeArray<fbl::RefPtr<DeviceState>>(&ac, max_slots_);
  if (!ac.check()) {
    fdf::error("fbl::MakeArray<DeviceState> allocation fails");
    return ZX_ERR_NO_MEMORY;
  }
  InitDeviceState(std::move(device_states));
  {
    fbl::AutoLock l(&port_state_mutex_);
    port_state_ = fbl::MakeArray<PortState>(&ac, hcsparams1.MaxPorts());
    if (!ac.check()) {
      fdf::error("fbl::MakeArray<PortState> allocation fails");
      return ZX_ERR_NO_MEMORY;
    }
  }
  DataMemoryBarrier();
  ZX_ASSERT(mmio_.has_value());
  Write64Reg(&mmio_.value(),
             DCBAAP::Get(cap_length_).FromValue(0).set_PTR(dcbaa_buffer_->phys()[0]));
  // Initialize command ring
  doorbell_offset_ = DoorbellOffset::Get().ReadFrom(&mmio_.value());
  // Interrupt moderation interval == 30 microseconds (optimal value derived from scheduler trace)
  // TODO: Change this based on P state (performance states) for power management
  for (uint16_t i = 0; i < irq_count_; i++) {
    status = interrupter(i).Init(i, page_size, &mmio_.value(), offset, 1 << hcsparams2.ERST_MAX(),
                                 doorbell_offset_, this, hcc_);
    if (status != ZX_OK) {
      fdf::error("interrupter({}).Init(): {}", i, zx_status_get_string(status));
      return ZX_ERR_INTERNAL;
    }
  }
  status =
      command_ring_.Init(page_size, &bti_, &interrupter(0).ring(), is_32bit_, &mmio_.value(), this);
  if (status != ZX_OK) {
    fdf::error("command_ring_.Init(): {}", zx_status_get_string(status));
    return ZX_ERR_INTERNAL;
  }
  ZX_ASSERT(mmio_.has_value());
  Write64Reg(&mmio_.value(), command_ring_.phys(cap_length_));

  // Initialize all interrupters.
  // TODO: For optimization, we could demand allocate interrupters and not start all interrupters
  // in the beginning.
  for (uint16_t i = 0; i < irq_count_; i++) {
    if (status = interrupter(i).Start(offset, mmio_.value().View(0)); status != ZX_OK) {
      fdf::error("interrupter({}).Start(): {}", i, zx_status_get_string(status));
      return ZX_ERR_INTERNAL;
    }
  }
  return ZX_OK;
}

zx_status_t UsbXhci::CreateNode() {
  {
    auto result = outgoing()->AddService<fuchsia_hardware_usb_hci::UsbHciService>(
        fuchsia_hardware_usb_hci::UsbHciService::InstanceHandler({
            .device =
                bindings_.CreateHandler(this, fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                        fidl::kIgnoreBindingClosure),
        }));
    if (result.is_error()) {
      fdf::error("Failed to add UsbHci service {}", result);
      return result.status_value();
    }
  }

  std::vector<fuchsia_driver_framework::NodeProperty2> props{banjo_server_.property()};
  compat::DeviceServer::BanjoConfig banjo_config;
  banjo_config.callbacks[ZX_PROTOCOL_USB_HCI] = banjo_server_.callback();
  {
    zx::result<> result =
        compat_server_.Initialize(incoming_, outgoing(), node_name_, kDeviceName,
                                  compat::ForwardMetadata::All(), std::move(banjo_config));
    if (result.is_error()) {
      fdf::error("Failed to init compat server {}", result);
      return result.error_value();
    }
  }
  auto offers = compat_server_.CreateOffers2();
  offers.push_back(fdf::MakeOffer2<fuchsia_hardware_usb_hci::UsbHciService>());
  auto result = AddChild(kDeviceName, props, offers);
  if (result.is_error()) {
    fdf::error("Failed to add child {}", result);
    return result.error_value();
  }
  controller_.Bind(std::move(*result));

  return ZX_OK;
}

void UsbXhci::ConnectToEndpoint(ConnectToEndpointRequest& request,
                                ConnectToEndpointCompleter::Sync& completer) {
  if (!IsValidDeviceId(request.device_id())) {
    completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    return;
  }
  if (!IsValidEndpointAddress(request.ep_addr()) || request.ep_addr() == 0) {
    completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    return;
  }
  auto state = GetDeviceState(request.device_id());
  if (!state) {
    fdf::error("{} expects that slot is in use. state should not be nullptr", __func__);
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  uint8_t index = XhciEndpointIndex(request.ep_addr());
  fbl::AutoLock _(&state->transaction_lock());
  if (state->IsDisconnecting()) {
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  auto& ep = state->GetEndpoint(index - 1);
  zx_status_t status = ep.Connect(dispatcher(), std::move(request.ep()), state);
  completer.Reply(zx::make_result(status));
}

void UsbXhci::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  const uint32_t device_id = request.device_id();
  if (!running_) {
    fdf::debug("Control(device_id={}): controller is not running", device_id);
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  if (!IsValidDeviceId(device_id)) {
    fdf::debug("Control(device_id={}): invalid device_id (max_slots={})", device_id, max_slots_);
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }

  const auto& setup = request.setup();
  const bool is_in = usb_request_is_in(setup.bm_request_type());
  const uint16_t length = setup.w_length();
  if (is_in) {
    if (!request.write().empty()) {
      fdf::debug("Control(device_id={}): IN transfer provided non-empty write payload ({} bytes)",
                 device_id, request.write().size());
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
    if (length > fuchsia_hardware_usb_hci::kMaxControlRequestLen) {
      fdf::debug("Control(device_id={}): IN transfer w_length {} exceeds max {}", device_id, length,
                 fuchsia_hardware_usb_hci::kMaxControlRequestLen);
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
  } else if (request.write().size() != length) {
    fdf::debug("Control(device_id={}): OUT transfer write size {} does not match w_length {}",
               device_id, request.write().size(), length);
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }

  std::optional<OwnedRequest> request_wrapper;
  zx_status_t status = OwnedRequest::Alloc(&request_wrapper, length, 0, UsbHciGetRequestSize());
  if (status != ZX_OK) {
    fdf::error("Control(device_id={}): failed to allocate USB request (length={}): {}", device_id,
               length, zx_status_get_string(status));
    completer.Reply(fit::as_error(status));
    return;
  }

  usb_request_t* req = request_wrapper->request();
  req->header.device_id = device_id;
  req->header.ep_address = 0;
  req->setup.bm_request_type = setup.bm_request_type();
  req->setup.b_request = setup.b_request();
  req->setup.w_value = setup.w_value();
  req->setup.w_index = setup.w_index();
  req->setup.w_length = length;

  if (!is_in && length > 0) {
    const size_t copied = request_wrapper->CopyTo(request.write().data(), length, 0);
    if (copied != length) {
      fdf::error("Control(device_id={}): failed to copy OUT payload (copied {} of {} bytes)",
                 device_id, copied, length);
      completer.Reply(fit::as_error(ZX_ERR_IO));
      return;
    }
  }

  struct ControlContext {
    ControlCompleter::Async completer;
    std::shared_ptr<const std::atomic<bool>> alive_token;
    uint32_t device_id;
    bool is_in;
    uint16_t length;
  };
  auto* ctx = new ControlContext{
      .completer = completer.ToAsync(),
      .alive_token = alive_token_,
      .device_id = device_id,
      .is_in = is_in,
      .length = length,
  };
  const usb_request_complete_callback_t complete_cb = {
      .callback = [](void* raw_ctx, usb_request_t* completed_req) {
        std::unique_ptr<ControlContext> ctx(static_cast<ControlContext*>(raw_ctx));
        OwnedRequest owned_req(completed_req, Request::RequestSize(sizeof(usb_request_t)));
        const zx_status_t status = owned_req.request()->response.status;
        if (status != ZX_OK) {
          // Skip global logging once UsbXhci is torn down: ~DriverBase2() may
          // have cleared the global logger before an outliving DeviceState runs
          // this callback.
          if (ctx->alive_token->load(std::memory_order_acquire)) {
            if (status == ZX_ERR_IO_REFUSED || status == ZX_ERR_CANCELED ||
                status == ZX_ERR_IO_NOT_PRESENT) {
              fdf::debug("Control(device_id={}): transfer completed with status: {}",
                         ctx->device_id, zx_status_get_string(status));
            } else {
              fdf::error("Control(device_id={}): transfer completed with error: {}", ctx->device_id,
                         zx_status_get_string(status));
            }
          }
          ctx->completer.Reply(fit::as_error(status));
          return;
        }
        std::vector<uint8_t> read_data;
        if (ctx->is_in && ctx->length > 0) {
          const size_t actual = std::min<size_t>(owned_req.request()->response.actual, ctx->length);
          if (actual > 0) {
            read_data.resize(actual);
            const size_t copied = owned_req.CopyFrom(read_data.data(), actual, 0);
            if (copied != actual) {
              fdf::error("Control(device_id={}): failed to copy IN payload (copied {} of {} bytes)",
                         ctx->device_id, copied, actual);
              ctx->completer.Reply(fit::as_error(ZX_ERR_IO));
              return;
            }
          }
        }
        ctx->completer.Reply(fit::ok(
            fuchsia_hardware_usb_hci::UsbHciControlResponse{{.read = std::move(read_data)}}));
      },
      .ctx = ctx,
  };

  UsbHciRequestQueue(request_wrapper->take(), &complete_cb);
}

void UsbXhci::CancelControl(CancelControlRequest& request,
                            CancelControlCompleter::Sync& completer) {
  const uint32_t device_id = request.device_id();
  if (!running_) {
    fdf::debug("CancelControl(device_id={}): controller is not running", device_id);
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  if (!IsValidDeviceId(device_id)) {
    fdf::debug("CancelControl(device_id={}): invalid device_id (max_slots={})", device_id,
               max_slots_);
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  if (kPrimaryInterrupter >= interrupters_.size()) {
    fdf::debug("CancelControl(device_id={}): primary interrupter unavailable", device_id);
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }

  // Wrap the async completer so that if the scheduled promise is ever abandoned during teardown
  // without running its continuation, the completer still replies cleanly instead of asserting.
  struct CancelControlContext {
    CancelControlContext(CancelControlCompleter::Async completer, uint32_t device_id)
        : completer(std::move(completer)), device_id(device_id) {}

    ~CancelControlContext() {
      if (completer.is_reply_needed()) {
        completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
      }
    }

    CancelControlCompleter::Async completer;
    uint32_t device_id;
  };

  auto ctx = std::make_shared<CancelControlContext>(completer.ToAsync(), device_id);

  // Schedule UsbHciCancelAllAsync(device_id, 0) asynchronously on the primary interrupter's
  // executor so we never block xhci's default driver dispatcher (which also handles Stop() and
  // other UsbHci calls). Return fpromise::ok() from the continuation so EventRing::ScheduleTask()
  // does not double-log or treat domain errors already returned to the FIDL caller as fatal.
  auto continuation = UsbHciCancelAllAsync(device_id, 0)
                          .then([ctx = std::move(ctx)](fpromise::result<void, zx_status_t>& result)
                                    -> fpromise::result<void, zx_status_t> {
                            if (result.is_error()) {
                              const zx_status_t status = result.error();
                              if (status == ZX_ERR_IO_NOT_PRESENT) {
                                fdf::debug("CancelControl(device_id={}): {}", ctx->device_id,
                                           zx_status_get_string(status));
                              } else {
                                fdf::warn("CancelControl(device_id={}): failed: {}", ctx->device_id,
                                          zx_status_get_string(status));
                              }
                              ctx->completer.Reply(fit::as_error(status));
                            } else {
                              ctx->completer.Reply(fit::ok());
                            }
                            return fpromise::ok();
                          });

  ScheduleTask(kPrimaryInterrupter, continuation.box());
  RunUntilIdle(kPrimaryInterrupter);
}

zx::result<TRBPromise> UsbXhci::TrySubmitCommand(const TRB& command,
                                                 std::unique_ptr<TRBContext> trb_context) {
  if (IsHaltedOrStopping()) {
    return zx::error(ZX_ERR_IO_NOT_PRESENT);
  }
  if (!trb_context) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  fpromise::bridge<TRB*, zx_status_t> bridge;
  trb_context->completer = std::move(bridge.completer);
  zx_status_t status = command_ring_.AddTRB(command, std::move(trb_context));
  if (status != ZX_OK) {
    return zx::error(status);
  }
  // Ring the doorbell
  DOORBELL::Get(doorbell_offset_, 0).FromValue(0).WriteTo(&mmio_.value());
  return zx::ok(bridge.consumer.promise().box());
}

TRBPromise UsbXhci::SubmitCommand(const TRB& command, std::unique_ptr<TRBContext> trb_context) {
  zx::result<TRBPromise> result = TrySubmitCommand(command, std::move(trb_context));
  if (result.is_error()) {
    return fpromise::make_result_promise(
               fpromise::result<TRB*, zx_status_t>(fpromise::error(result.error_value())))
        .box();
  }
  return std::move(result.value());
}

// Initialize xHCI Inspect node and values.
void Inspect::Init(inspect::Node& parent, uint16_t hci_version_in, HCSPARAMS1& hcs1,
                   HCCPARAMS1& hcc1) {
  root = parent.CreateChild("usb-xhci");

  hci_version = root.CreateUint("hci_version", hci_version_in);
  max_device_slots = root.CreateUint("max_device_slots", hcs1.MaxSlots());
  max_interrupters = root.CreateUint("max_interrupters", hcs1.MaxIntrs());
  max_ports = root.CreateUint("max_ports", hcs1.MaxPorts());
  has_64_bit_addressing = root.CreateBool("has_64_bit_addressing", hcc1.AC64());
  context_size_bytes = root.CreateUint("context_size_bytes", hcc1.CSZ() == 1 ? 64 : 32);
}

zx::result<> UsbXhci::Start(fdf::DriverContext context) {
  node_name_ = std::string(context.node_name().value_or(""));
  inspector_ = context.CreateInspector(this);
  config_ = context.take_config<xhci_config::Config>();
  incoming_ = context.take_incoming();

  zx::result pdev_result =
      incoming_->Connect<fuchsia_hardware_platform_device::Service::Device>("pdev");
  if (pdev_result.is_ok() && pdev_result->is_valid()) {
    pdev_ = fdf::PDev{std::move(*pdev_result)};
  } else {
    // A device doesn't have to have a PDEV. It might use PCI instead.
    if (pdev_result.error_value() != ZX_ERR_NOT_FOUND) {
      fdf::error("UsbXhci::Init: could not get platform device protocol: {}", pdev_result);
      return zx::error(ZX_ERR_NOT_SUPPORTED);
    }
  }
  zx::result pci_result = incoming_->Connect<fuchsia_hardware_pci::Service::Device>("pci");
  if (pci_result.is_ok()) {
    pci_ = fdf::Pci(std::move(*pci_result));
  }

  if (!(pci_.is_valid() || pdev_.is_valid())) {
    return zx::error(ZX_ERR_IO_INVALID);
  }

  // Run PostCallback tasks on a dedicated synchronized dispatcher with kAllowSyncCalls because
  // bus_.AddDevice() synchronously initializes the new UsbDevice and binds child interface drivers,
  // which in turn make synchronous FIDL calls (e.g. UsbHci::ConnectToEndpoint) serviced on this
  // driver's default dispatcher(). Running PostCallback on dispatcher() would deadlock when
  // usb-bus and xhci are colocated.
  auto ddk_dispatcher_result = fdf::SynchronizedDispatcher::Create(
      fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "xhci-ddk-interaction",
      [this](fdf_dispatcher_t*) { ddk_interaction_shutdown_.Signal(); });
  if (ddk_dispatcher_result.is_error()) {
    fdf::error("Failed to create xhci-ddk-interaction dispatcher: {}", ddk_dispatcher_result);
    return ddk_dispatcher_result.take_error();
  }
  {
    fbl::AutoLock _(&ddk_interaction_lock_);
    ddk_interaction_started_ = true;
    ddk_interaction_shutting_down_ = false;
    ddk_interaction_dispatcher_ = std::move(*ddk_dispatcher_result);
  }

#ifndef TEST_SKIP_INIT
  zx::result<> result = Init(dma_buffer::CreateBufferFactory());
  if (result.is_error()) {
    fdf::error("Init failed {}", result);
    return result.take_error();
  }
#endif
  return zx::ok();
}

}  // namespace usb_xhci

FUCHSIA_DRIVER_EXPORT2(usb_xhci::UsbXhci);
