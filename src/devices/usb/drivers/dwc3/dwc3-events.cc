// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <lib/trace/event.h>

#include <vector>

#include "src/devices/usb/drivers/dwc3/dwc3-metrics.h"
#include "src/devices/usb/drivers/dwc3/dwc3-regs.h"
#include "src/devices/usb/drivers/dwc3/dwc3-types.h"
#include "src/devices/usb/drivers/dwc3/dwc3.h"

namespace dwc3 {

namespace {
const char* LinkStateToString(uint32_t info) {
  switch (info) {
    case DSTS::USBLNKST_U0 | DEVT_LINK_STATE_CHANGE_SS:
      return "U0 (SS Active)";
    case DSTS::USBLNKST_U1 | DEVT_LINK_STATE_CHANGE_SS:
      return "U1 (SS)";
    case DSTS::USBLNKST_U2 | DEVT_LINK_STATE_CHANGE_SS:
      return "U2 (SS)";
    case DSTS::USBLNKST_U3 | DEVT_LINK_STATE_CHANGE_SS:
      return "U3 (SS Suspend)";
    case DSTS::USBLNKST_ESS_DIS | DEVT_LINK_STATE_CHANGE_SS:
      return "SS Disabled";
    case DSTS::USBLNKST_RX_DET | DEVT_LINK_STATE_CHANGE_SS:
      return "Rx.Detect (SS)";
    case DSTS::USBLNKST_ESS_INACT | DEVT_LINK_STATE_CHANGE_SS:
      return "SS Inactive";
    case DSTS::USBLNKST_POLL | DEVT_LINK_STATE_CHANGE_SS:
      return "Polling (SS)";
    case DSTS::USBLNKST_RECOV | DEVT_LINK_STATE_CHANGE_SS:
      return "Recovery (SS)";
    case DSTS::USBLNKST_HRESET | DEVT_LINK_STATE_CHANGE_SS:
      return "Hot Reset (SS)";
    case DSTS::USBLNKST_CMPLY | DEVT_LINK_STATE_CHANGE_SS:
      return "Compliance Mode (SS)";
    case DSTS::USBLNKST_LPBK | DEVT_LINK_STATE_CHANGE_SS:
      return "Loopback (SS)";
    case DSTS::USBLNKST_RESUME_RESET | DEVT_LINK_STATE_CHANGE_SS:
      return "Resume/Reset (SS)";
    case DSTS::USBLNKST_ON:
      return "ON (USB 2.0)";
    case DSTS::USBLNKST_SLEEP:
      return "Sleep (USB 2.0)";
    case DSTS::USBLNKST_SUSPEND:
      return "Suspend (USB 2.0)";
    case DSTS::USBLNKST_DISCONNECTED:
      return "Disconnected (USB 2.0)";
    case DSTS::USBLNKST_EARLY_SUSPEND:
      return "Early Suspend (USB 2.0)";
    case DSTS::USBLNKST_RESET:
      return "Reset (USB 2.0)";
    case DSTS::USBLNKST_RESUME:
      return "Resume (USB 2.0)";
    default:
      return "unknown";
  }
}
}  // namespace

void Dwc3::HandleEpEvent(uint32_t event) {
  TRACE_DURATION("dwc3", "HandleEpEvent", "event", event);
  const uint32_t type = DEPEVT_TYPE(event);
  const uint8_t ep_num = DEPEVT_PHYS_EP(event);
  const uint32_t status = DEPEVT_STATUS(event);

  switch (type) {
    case DEPEVT_XFER_COMPLETE:
      fdf::debug("ep[{}] DEPEVT_XFER_COMPLETE", ep_num);
      HandleEpTransferCompleteEvent(ep_num);
      break;
    case DEPEVT_XFER_IN_PROGRESS: {
      const uint16_t param = DEPEVT_PARAMS(event);
      fdf::debug("ep[{}] DEPEVT_XFER_IN_PROGRESS: status {} param {:X}", ep_num, status, param);
      HandleEpTransferInProgressEvent(ep_num);
    } break;
    case DEPEVT_XFER_NOT_READY:
      fdf::debug("ep[{}] DEPEVT_XFER_NOT_READY reason {:s}", ep_num,
                 (event & DEPEVT_XFER_NOT_READY_REASON) ? "XferActive" : "XferNotActive");
      if (ep_num == 0 && (event & DEPEVT_XFER_NOT_READY_REASON)) {
        // The host has abandoned the transfer. Always stall EP0 OUT, and if not already in
        // State::Setup, end any active Data/Status transfer and reset back to State::Setup.
        if (ep0_.state == Ep0::State::Setup) {
          EpSetStall(ep0_.out, true);
        } else {
          Ep0EndAndStall();
          Ep0QueueSetup();
        }
        break;
      }
      HandleEpTransferNotReadyEvent(ep_num, DEPEVT_XFER_NOT_READY_STAGE(event));
      break;
    case DEPEVT_STREAM_EVT:
      fdf::debug("ep[{}] DEPEVT_STREAM_EVT ep_num: status %u", ep_num, status);
      break;
    case DEPEVT_CMD_CMPLT: {
      uint32_t cmd_type = DEPEVT_CMD_CMPLT_CMD_TYPE(event);
      uint32_t rsrc_id = DEPEVT_CMD_CMPLT_RSRC_ID(event);
      fdf::debug("ep[{}] DEPEVT_CMD_COMPLETE: type {} rsrc_id {} status {}", ep_num, cmd_type,
                 rsrc_id, status);
      if (status != 0) {
        // WaitForCmdAct() already incremented command_failures (either via CMDSTATUS != 0 or on
        // ZX_ERR_TIMED_OUT). Do not double-count, and for DEPSTRTXFER roll back only completions
        // whose WaitForCmdAct() timed out rather than commands already rolled back synchronously.
        metrics_.RecordEvent(
            std::format("ep[{}] command {} failed with status {}", ep_num, cmd_type, status));
        if (cmd_type == DEPCMD::DEPSTRTXFER) {
          HandleEpTransferStartFailedEvent(ep_num, status);
        }
        break;
      }
      switch (cmd_type) {
        case DEPCMD::DEPSTRTXFER:
          HandleEpTransferStartedEvent(ep_num, rsrc_id);
          break;
        case DEPCMD::DEPENDXFER:
          HandleEpTransferEndedEvent(ep_num);
          break;
        default:
          break;
      }
      break;
    }
    default:
      fdf::error("dwc3_handle_ep_event: unknown event type {}", type);
      break;
  }
}

void Dwc3::HandleEvent(uint32_t event) {
  TRACE_DURATION("dwc3", "HandleEvent", "event", event);
  if (!(event & DEPEVT_NON_EP)) {
    HandleEpEvent(event);
    return;
  }

  uint32_t type = DEVT_TYPE(event);
  uint32_t info = DEVT_INFO(event);

  metrics_.IncrementEventCount(type);

  switch (type) {
    case DEVT_DISCONNECT:
      fdf::debug("DEVT_DISCONNECT");
      metrics_.RecordEvent("USB Physical Disconnection");
      HandleDisconnectedEvent();
      break;
    case DEVT_USB_RESET:
      fdf::debug("DEVT_USB_RESET");
      metrics_.RecordEvent("USB Reset received from Host");
      HandleResetEvent();
      break;
    case DEVT_CONNECTION_DONE:
      fdf::debug("DEVT_CONNECTION_DONE");
      HandleConnectionDoneEvent();
      break;
    case DEVT_LINK_STATE_CHANGE: {
      const char* state_str = LinkStateToString(info);
      fdf::debug("DEVT_LINK_STATE_CHANGE: {}", state_str);
      metrics_.RecordEvent(std::format("Link State Change: {}", state_str));
      break;
    }
    case DEVT_REMOTE_WAKEUP:
      fdf::debug("DEVT_REMOTE_WAKEUP");
      if (device_state_ == fuchsia_hardware_usb_policy::DeviceState::kSuspended) {
        SetDeviceState(pre_suspend_state_);
      }
      break;
    case DEVT_HIBERNATE_REQUEST:
      fdf::debug("DEVT_HIBERNATE_REQUEST");
      break;
    case DEVT_SUSPEND_ENTRY: {
      fdf::debug("DEVT_SUSPEND_ENTRY");
      const uint32_t link_state = DEVT_LINK_STATE_CHANGE_STATE(info);
      if (link_state == DSTS::USBLNKST_U3 &&
          device_state_ != fuchsia_hardware_usb_policy::DeviceState::kNotAttached &&
          device_state_ != fuchsia_hardware_usb_policy::DeviceState::kAttached &&
          device_state_ != fuchsia_hardware_usb_policy::DeviceState::kSuspended) {
        SetDeviceState(fuchsia_hardware_usb_policy::DeviceState::kSuspended);
      }
      break;
    }
    case DEVT_SOF:
      fdf::debug("DEVT_SOF");
      break;
    case DEVT_ERRATIC_ERROR:
      fdf::error("DEVT_ERRATIC_ERROR");
      metrics_.RecordEvent("USB Erratic Error");
      break;
    case DEVT_COMMAND_COMPLETE:
      fdf::debug("DEVT_COMMAND_COMPLETE");
      break;
    case DEVT_EVENT_BUF_OVERFLOW:
      fdf::error("DEVT_EVENT_BUF_OVERFLOW");
      metrics_.RecordEvent("Event Buffer Overflow");
      break;
    case DEVT_VENDOR_TEST_LMP:
      fdf::debug("DEVT_VENDOR_TEST_LMP");
      break;
    case DEVT_STOPPED_DISCONNECT:
      fdf::debug("DEVT_STOPPED_DISCONNECT");
      break;
    case DEVT_L1_RESUME_DETECT:
      fdf::debug("DEVT_L1_RESUME_DETECT");
      break;
    case DEVT_LDM_RESPONSE:
      fdf::debug("DEVT_LDM_RESPONSE");
      break;
    default:
      fdf::error("dwc3_handle_event: unknown event type {}", type);
      break;
  }
}

void Dwc3::HandleIrq(async_dispatcher_t* dispatcher, async::IrqBase* irq, zx_status_t status,
                     const zx_packet_interrupt_t* interrupt) {
  TRACE_DURATION("dwc3", "Dwc3::HandleIrq", "status", status);

  // Not a hardware interrupt (e.g. the wait was canceled during shutdown): don't touch MMIO, ack,
  // or count it.
  if (status != ZX_OK) {
    if (status != ZX_ERR_CANCELED) {
      fdf::error("dwc3: irq wait failed: {}", zx_status_get_string(status));
    }
    return;
  }

  metrics_.IncrementIrqCount();

  if (!controller_started_ || !power_on_ || disconnect_in_flight_) {
    metrics_.IncrementUnhandledIrqCount();
    // Ack but otherwise ignore interrupts that arrive while client has stopped us, while a
    // disconnect drain is in flight, or while the core is powered down. If the core is still
    // powered on, ensure event interrupts are masked to prevent level-triggered interrupts from
    // continuously re-triggering. If power_on_ is false, MMIO cannot be safely accessed because
    // the core's power domain/clocks may be disabled.
    if (power_on_) {
      auto* mmio = get_mmio();
      GEVNTSIZ::Get(0).ReadFrom(mmio).set_EVNTINTRPTMASK(1).WriteTo(mmio);
    }
    if (irq_.is_valid()) {
      irq_.ack();
    }
    return;
  }

  auto* mmio = get_mmio();

  uint32_t event_bytes = GEVNTCOUNT::Get(0).ReadFrom(mmio).EVNTCOUNT();
  if (event_bytes < sizeof(uint32_t) || event_fifo_.TotalSlots() == 0) {
    metrics_.IncrementUnhandledIrqCount();
    if (irq_.is_valid()) {
      irq_.ack();
    }
    return;
  }

  // Mask event interrupts while draining the event ring per the Synopsys DWC3 Databook.
  GEVNTSIZ::Get(0).ReadFrom(mmio).set_EVNTINTRPTMASK(1).WriteTo(mmio);

  uint32_t total_processed = 0;
  while (is_active() && event_bytes >= sizeof(uint32_t)) {
    const uint32_t event_count = std::min<uint32_t>(
        event_bytes / sizeof(uint32_t), static_cast<uint32_t>(event_fifo_.TotalSlots()));
    const uint32_t ack_bytes = event_count * sizeof(uint32_t);
    total_processed += event_count;
    std::vector<uint32_t> events = event_fifo_.Read(event_count);
    event_fifo_.Advance(event_count);
    // Order the event_fifo_.Read() DMA buffer loads before the GEVNTCOUNT MMIO write below that
    // releases these ring slots back to the DWC3 DMA engine.
    ReadDataSynchronizationBarrier();

    // Acknowledge the consumed bytes in GEVNTCOUNT with EVNT_HANDLER_BUSY=0 immediately after
    // copying them out of the ring so the controller can reuse those ring slots during event
    // dispatch without overflowing the event buffer, while keeping the hardware busy latch set.
    GEVNTCOUNT::Get(0).FromValue(0).set_EVNT_HANDLER_BUSY(0).set_EVNTCOUNT(ack_bytes).WriteTo(mmio);

    for (uint32_t event : events) {
      if (!is_active()) {
        break;
      }
      HandleEvent(event);
    }

    event_bytes = is_active() ? GEVNTCOUNT::Get(0).ReadFrom(mmio).EVNTCOUNT() : 0;
  }
  metrics_.UpdateMaxEventBatch(total_processed);

  // Flush any pending completions to the endpoints' fidl channels all at once
  // per IRQ.
  for (auto& uep : user_endpoints_) {
    if (uep.server.has_value()) {
      uep.server->SendCompletions();
    }
  }

  if (is_active()) {
    GEVNTSIZ::Get(0).ReadFrom(mmio).set_EVNTINTRPTMASK(0).WriteTo(mmio);
    if (interrupt_moderation_ != 0) {
      // Clear the write-1-to-clear EVNT_HANDLER_BUSY hardware latch and reload DEVIMOD(0) so the
      // hardware interrupt-moderation down-counter (IMODC) cannot wedge if new events arrived while
      // draining the ring.
      GEVNTCOUNT::Get(0).FromValue(0).set_EVNT_HANDLER_BUSY(1).set_EVNTCOUNT(0).WriteTo(mmio);
      DEVIMOD::Get(0).FromValue(0).set_IMODI(interrupt_moderation_).WriteTo(mmio);
    }
  }

  // Acknowledge the interrupt after clearing pending events to avoid immediately
  // re-triggering on level-triggered interrupt lines while events are being processed.
  if (irq_.is_valid()) {
    irq_.ack();
  }
}

zx_status_t Dwc3::StartEvents() {
  TRACE_DURATION("dwc3", "Dwc3::StartEvents");
  // StartEvents() is private and only called by StartPeripheralMode() before setting
  // peripheral_started_ = true; it must not re-run while DCTL.RUN_STOP is already asserted.
  ZX_DEBUG_ASSERT(!peripheral_started_);
  ep0_.out.stale_starts_to_end = 0;
  ep0_.in.stale_starts_to_end = 0;
  ep0_.out.sync_failed_start_events = 0;
  ep0_.in.sync_failed_start_events = 0;
  if (ep0_.shared_fifo.TotalSlots() > 0) {
    ep0_.shared_fifo.SkipTrbs(ep0_.out.queued_trbs + ep0_.in.queued_trbs);
    ep0_.out.queued_trbs = 0;
    ep0_.in.queued_trbs = 0;
  }
  for (UserEndpoint& uep : user_endpoints_) {
    uep.ep.stale_starts_to_end = 0;
    uep.ep.stale_cancels_to_ignore = 0;
    uep.ep.sync_failed_start_events = 0;
  }
  zx::result result = event_fifo_.Init(bti_, CachedFifoMode());
  if (result.is_error()) {
    fdf::error("Failed to init event fifo {}", result);
    return result.status_value();
  }

  auto* mmio = get_mmio();

  // Keep event interrupts masked while programming the event buffer address, count, and enabled
  // device events.
  zx_paddr_t paddr = event_fifo_.GetPhys();
  ZX_ASSERT(paddr != 0);

  GEVNTSIZ::Get(0).FromValue(0).set_EVENTSIZ(kBufferSize).set_EVNTINTRPTMASK(1).WriteTo(mmio);
  GEVNTADR::Get(0).FromValue(0).set_EVNTADR(paddr).WriteTo(mmio);
  GEVNTCOUNT::Get(0)
      .FromValue(0)
      .set_EVNTCOUNT(0)
      .set_EVNT_HANDLER_BUSY(interrupt_moderation_ != 0 ? 1 : 0)
      .WriteTo(mmio);

  // enable events
  DEVTEN::Get()
      .FromValue(0)
      .set_EVNTOVERFLOWEN(1)
      .set_ERRTICERREVTEN(1)
      .set_L1SUSPEN(1)
      .set_U3L2L1SuspEn(1)
      .set_WKUPEVTEN(1)
      .set_CONNECTDONEEVTEN(1)
      .set_USBRSTEVTEN(1)
      .set_DISSCONNEVTEN(1)
      .WriteTo(mmio);

  GEVNTSIZ::Get(0).FromValue(0).set_EVENTSIZ(kBufferSize).set_EVNTINTRPTMASK(0).WriteTo(mmio);
  return ZX_OK;
}

void Dwc3::StopEvents() {
  if (!power_on_) {
    return;
  }

  auto* mmio = get_mmio();

  // Mask the event interrupt to prevent further interrupts.
  GEVNTSIZ::Get(0).ReadFrom(mmio).set_EVNTINTRPTMASK(1).WriteTo(mmio);

  // Clear GEVNTCOUNT to release any pending level-triggered interrupts, ending any
  // in-flight DEPSTRTXFER resources that completed before the event ring was stopped.
  const auto find_endpoint = [this](uint8_t ep_num) -> Endpoint* {
    if (ep_num == kEp0Out) {
      return &ep0_.out;
    }
    if (ep_num == kEp0In) {
      return &ep0_.in;
    }
    UserEndpoint* uep = get_user_endpoint(ep_num);
    return (uep != nullptr) ? &uep->ep : nullptr;
  };

  std::vector<uint32_t> pending_events;
  uint32_t event_bytes;
  while ((event_bytes = GEVNTCOUNT::Get(0).ReadFrom(mmio).EVNTCOUNT()) >= sizeof(uint32_t)) {
    const uint32_t max_slots = static_cast<uint32_t>(event_fifo_.TotalSlots());
    const uint32_t event_count = max_slots > 0
                                     ? std::min<uint32_t>(event_bytes / sizeof(uint32_t), max_slots)
                                     : static_cast<uint32_t>(event_bytes / sizeof(uint32_t));
    const uint32_t ack_bytes = event_count * sizeof(uint32_t);
    if (max_slots > 0) {
      const std::vector<uint32_t> batch = event_fifo_.Read(event_count);
      pending_events.insert(pending_events.end(), batch.begin(), batch.end());
      event_fifo_.Advance(event_count);
      // Order the event_fifo_.Read() DMA buffer loads before the GEVNTCOUNT MMIO write below that
      // releases these ring slots back to the DWC3 DMA engine.
      ReadDataSynchronizationBarrier();
    }
    GEVNTCOUNT::Get(0).FromValue(0).set_EVNT_HANDLER_BUSY(0).set_EVNTCOUNT(ack_bytes).WriteTo(mmio);
  }

  for (auto it = pending_events.rbegin(); it != pending_events.rend(); ++it) {
    const uint32_t event = *it;
    if (!(event & DEPEVT_NON_EP) && DEPEVT_TYPE(event) == DEPEVT_CMD_CMPLT &&
        DEPEVT_CMD_CMPLT_CMD_TYPE(event) == DEPCMD::DEPSTRTXFER && DEPEVT_STATUS(event) == 0) {
      if (Endpoint* ep = find_endpoint(DEPEVT_PHYS_EP(event));
          ep != nullptr && ep->stale_starts_to_end > 0) {
        --ep->stale_starts_to_end;
        CmdEpEndTransfer(*ep, DEPEVT_CMD_CMPLT_RSRC_ID(event), /*cmd_ioc=*/false);
        if (ep->stale_starts_to_end == 0 && ep->stale_cancels_to_ignore == 0 && !ep->enabled) {
          ep->ClearStallState();
          EpEnable(*ep, false);
        }
      }
    }
  }

  if (ep0_.out.queued_trbs > 0 || ep0_.in.queued_trbs > 0) {
    ep0_.shared_fifo.SkipTrbs(ep0_.out.queued_trbs + ep0_.in.queued_trbs);
    ep0_.out.queued_trbs = 0;
    ep0_.in.queued_trbs = 0;
  }
  for (Endpoint* ep : {&ep0_.out, &ep0_.in}) {
    const bool had_stale = ep->stale_starts_to_end > 0;
    ep->stale_starts_to_end = 0;
    ep->sync_failed_start_events = 0;
    ep->ClearStallState();
    if (had_stale && !ep->enabled) {
      EpEnable(*ep, false);
    }
  }
  for (UserEndpoint& uep : user_endpoints_) {
    const bool had_stale = uep.ep.stale_starts_to_end > 0 || uep.ep.stale_cancels_to_ignore > 0;
    if (had_stale) {
      uep.ep.dma_quiesce_uncertain = true;
    }
    uep.ep.stale_starts_to_end = 0;
    uep.ep.stale_cancels_to_ignore = 0;
    uep.ep.sync_failed_start_events = 0;
    uep.ep.ClearStallState();
    if (had_stale && !uep.ep.enabled) {
      EpEnable(uep.ep, false);
    }
    NotifyEndpointIdle(uep);
  }
}

}  // namespace dwc3
