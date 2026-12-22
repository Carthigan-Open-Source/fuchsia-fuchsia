// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.policy/cpp/common_types_format.h>
#include <fidl/fuchsia.hardware.usb.policy/cpp/fidl.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <lib/trace/event.h>
#include <zircon/errors.h>
#include <zircon/status.h>

#include <algorithm>
#include <cstring>
#include <mutex>
#include <optional>

#include <fbl/algorithm.h>
#include <usb/descriptors.h>

#include "src/devices/usb/drivers/dwc3/dwc3-regs.h"
#include "src/devices/usb/drivers/dwc3/dwc3.h"

namespace dwc3 {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fpolicy = fuchsia_hardware_usb_policy;

namespace {

bool IsTestModeRequest(const fdescriptor::wire::UsbSetup& setup) {
  return setup.bm_request_type == kStandardDeviceOut &&
         (setup.b_request == fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature) ||
          setup.b_request == fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature)) &&
         setup.w_value == fidl::ToUnderlying(fdescriptor::FeatureSelector::kDeviceTestMode);
}

}  // namespace

zx_status_t Dwc3::Ep0Init() {
  TRACE_DURATION("dwc3", "Dwc3::Ep0Init");
  // Always use a cached TRB FIFO for EP0.
  if (zx::result result = ep0_.shared_fifo.Init(bti_, CachedFifoMode()); result.is_error()) {
    return result.error_value();
  }
  ep0_.out.queued_trbs = 0;
  ep0_.in.queued_trbs = 0;

  const std::array eps{&ep0_.out, &ep0_.in};
  for (Endpoint* ep : eps) {
    ep->max_packet_size = kEp0MaxPacketSize;
    ep->type = fdescriptor::EndpointType::kControl;
    ep->interval = 0;
  }
  ep0_.out.usb_endpoint_address = 0x00;
  ep0_.in.usb_endpoint_address = 0x80;

  return ZX_OK;
}

zx_status_t Dwc3::Ep0ReadBuffer(size_t length, void* dest) {
  if (!ep0_.buffer) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (io_coherent_dma_) {
    if (length == 0) {
      return ZX_OK;
    }
    if (!ep0_.buffer->virt() || !dest) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (length > ep0_.buffer->size()) {
      return ZX_ERR_OUT_OF_RANGE;
    }
    // Callers have already ordered DMA completion before this read via TrbFifo::ReadOne()'s
    // ReadDataMemoryBarrier().
    std::memcpy(dest, ep0_.buffer->virt(), length);
    // Order the ep0_.buffer loads above before any subsequent DEPCMD MMIO write hands
    // ep0_.buffer back to DWC3 DMA.
    ReadDataSynchronizationBarrier();
    return ZX_OK;
  }
  return ep0_.buffer->Read(0, length, dest).status_value();
}

zx_status_t Dwc3::Ep0WriteBuffer(const void* src, size_t length) {
  if (!ep0_.buffer) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (io_coherent_dma_) {
    if (length == 0) {
      return ZX_OK;
    }
    if (!ep0_.buffer->virt() || !src) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (length > ep0_.buffer->size()) {
      return ZX_ERR_OUT_OF_RANGE;
    }
    // EpStartSingleTransfer() orders these ep0_.buffer payload writes before TRB_HWO
    // (WriteDataMemoryBarrier) and DEPCMD (WriteDataSynchronizationBarrier).
    std::memcpy(ep0_.buffer->virt(), src, length);
    return ZX_OK;
  }
  return ep0_.buffer->Write(src, 0, length).status_value();
}

zx_status_t Dwc3::Ep0Start() {
  TRACE_DURATION("dwc3", "Dwc3::Ep0Start");
  if (zx_status_t status = CmdStartNewConfig(ep0_.out, 0); status != ZX_OK) {
    fdf::error("CmdStartNewConfig failed: {}", zx_status_get_string(status));
    ResetEndpoints();
    return status;
  }
  if (zx_status_t status = EpSetConfig(ep0_.out, true); status != ZX_OK) {
    fdf::error("EpSetConfig(ep0_.out) failed: {}", zx_status_get_string(status));
    ResetEndpoints();
    return status;
  }
  if (zx_status_t status = EpSetConfig(ep0_.in, true); status != ZX_OK) {
    fdf::error("EpSetConfig(ep0_.in) failed: {}", zx_status_get_string(status));
    ResetEndpoints();
    return status;
  }

  if (zx_status_t status = Ep0QueueSetup(); status != ZX_OK) {
    fdf::error("Ep0QueueSetup failed: {}", zx_status_get_string(status));
    ResetEndpoints();
    return status;
  }
  return ZX_OK;
}

zx_status_t Dwc3::Ep0QueueSetup() {
  TRACE_DURATION("dwc3", "Dwc3::Ep0QueueSetup");
  ep0_.setup_generation++;
  ep0_.control_in_flight = false;
  // EP0 multiplexes `ep0_.out` and `ep0_.in` onto `ep0_.shared_fifo`, passing single-TRB physical
  // addresses to `DEPSTRTXFER`. If a prior `DEPSTRTXFER` is still in flight (`kStartingSingle`), we
  // do not yet have its `rsrc_id` to end it; `Ep0CancelTransfers()` records `stale_starts_to_end++`
  // without retiring the live TRB, and we defer starting the new `TRB_TRBCTL_SETUP` until
  // `HandleEpTransferStartedEvent` receives `DEPEVT_XFER_STARTED(rsrc_id)`, ends it, and re-invokes
  // `Ep0QueueSetup()`.
  Ep0CancelTransfers();
  ep0_.test_mode = 0;
  ep0_.state = Ep0::State::Setup;
  if (ep0_.out.stale_starts_to_end > 0 || ep0_.in.stale_starts_to_end > 0) {
    // Deferred arming: HandleEpTransferStartedEvent() will re-invoke Ep0QueueSetup() once all
    // stale starts have drained.
    return ZX_OK;
  }
  if (!io_coherent_dma_) {
    if (auto status = ep0_.buffer->CacheFlushInvalidate(0, sizeof(fdescriptor::wire::UsbSetup));
        status.is_error()) {
      fdf::error("CacheFlushInvalidate failed: {}", status);
      ep0_.state = Ep0::State::None;
      return status.status_value();
    }
  }
  if (zx_status_t status =
          EpStartSingleTransfer(ep0_.out, ep0_.shared_fifo, TRB_TRBCTL_SETUP, ep0_.buffer->phys(),
                                sizeof(fdescriptor::wire::UsbSetup));
      status != ZX_OK) {
    fdf::error("Ep0QueueSetup: EpStartSingleTransfer failed: {}", zx_status_get_string(status));
    if (status != ZX_ERR_TIMED_OUT) {
      ep0_.state = Ep0::State::None;
    }
    return status;
  }
  return ZX_OK;
}

zx_status_t Dwc3::Ep0StartEndpoints() {
  TRACE_DURATION("dwc3", "Dwc3::Ep0StartEndpoints");
  fdf::debug("Dwc3::Ep0StartEndpoints");

  ep0_.in.type = fdescriptor::EndpointType::kControl;
  ep0_.in.interval = 0;
  if (zx_status_t status = CmdEpSetConfig(ep0_.in, true); status != ZX_OK) {
    fdf::error("Ep0StartEndpoints: CmdEpSetConfig(ep0_.in) failed: {}",
               zx_status_get_string(status));
    return status;
  }

  // The hard-coded value of '2' here is required by specification, see 'Start
  // New Configuration (DEPSTARTCFG)' in the programming guide. We call this
  // function upon receiving a SetConfiguration call, prior to setting up
  // endpoints > 1.
  if (zx_status_t status = CmdStartNewConfig(ep0_.out, 2); status != ZX_OK) {
    fdf::error("Ep0StartEndpoints: CmdStartNewConfig(2) failed: {}", zx_status_get_string(status));
    return status;
  }
  return ZX_OK;
}

void Dwc3::HandleEp0TransferCompleteEvent(uint8_t ep_num) {
  TRACE_DURATION("dwc3", "Dwc3::HandleEp0TransferCompleteEvent", "ep_num", ep_num);
  ZX_ASSERT(is_ep0_num(ep_num));
  auto& ep = (ep_num == kEp0Out) ? ep0_.out : ep0_.in;
  auto& other_ep = (ep_num == kEp0Out) ? ep0_.in : ep0_.out;
  ep.transfer_state = Endpoint::TransferState::kIdle;
  ep.rsrc_id = Endpoint::kInvalidResourceId;
  if (ep0_.out.stale_starts_to_end > 0 || ep0_.in.stale_starts_to_end > 0) {
    const size_t live_trbs = (ep.queued_trbs > 0) ? 1 : 0;
    const size_t stale_trbs = (ep.queued_trbs - live_trbs) + other_ep.queued_trbs;
    ep0_.shared_fifo.SkipTrbs(stale_trbs);
    ep.queued_trbs = live_trbs;
    other_ep.queued_trbs = 0;
    ep0_.out.stale_starts_to_end = 0;
    ep0_.in.stale_starts_to_end = 0;
  }

  if (ep0_.state == Ep0::State::DataOut && ep_num != kEp0Out) {
    // This indicates a disagreement between the host and controller about the directionality of
    // the data exchange. In this case, the setup packet indicated a control-write (OUT-type
    // transfer), which would involve a DataOut packet. The controller actually received an
    // unexpected DataIn packet from the host. To recover, gracefully stall and reset the
    // transfer.
    fdf::warn(
        "host/target data direction disagreement, expected data-out, got data-in "
        "(cur_setup: req_type=0x{:02x}, req=0x{:02x}, val=0x{:04x}, idx=0x{:04x}, len={})",
        ep0_.cur_setup.bm_request_type, ep0_.cur_setup.b_request, ep0_.cur_setup.w_value,
        ep0_.cur_setup.w_index, ep0_.cur_setup.w_length);
    Ep0EndAndStall();
    Ep0QueueSetup();
    return;
  }
  if (ep0_.state == Ep0::State::DataIn && ep_num != kEp0In) {
    // See above, but reverse the directionality for a control-read.
    fdf::warn(
        "host/target data direction disagreement, expected data-in, got data-out "
        "(cur_setup: req_type=0x{:02x}, req=0x{:02x}, val=0x{:04x}, idx=0x{:04x}, len={})",
        ep0_.cur_setup.bm_request_type, ep0_.cur_setup.b_request, ep0_.cur_setup.w_value,
        ep0_.cur_setup.w_index, ep0_.cur_setup.w_length);
    Ep0EndAndStall();
    Ep0QueueSetup();
    return;
  }
  if (ep0_.state == Ep0::State::WaitZlpIn && ep_num != kEp0In) {
    fdf::warn(
        "host/target data direction disagreement in WaitZlpIn: expected EP0 IN ({}), got {}, request=0x{:02x}",
        kEp0In, ep_num, ep0_.cur_setup.b_request);
    Ep0EndAndStall();
    Ep0QueueSetup();
    return;
  }

  auto pop_trb = [&]() -> std::optional<dwc3_trb_t> {
    if (ep.queued_trbs == 0) {
      return std::nullopt;
    }
    auto res = ep0_.shared_fifo.ReadOne();
    if (res.is_error()) {
      fdf::error("ReadOne failed: {}", res.status_string());
      return std::nullopt;
    }
    ep.queued_trbs--;
    ep0_.shared_fifo.AdvanceRead();
    return *res;
  };

  auto trb = pop_trb();
  if (trb.has_value() && TRB_TRBSTS(trb->status) == TRB_TRBSTS_SETUP_PENDING) {
    ep0_.out.stalled = false;
    Ep0QueueSetup();
    return;
  }

  switch (ep0_.state) {
    case Ep0::State::Setup: {
      if (!trb.has_value()) {
        return;
      }
      // Control Endpoint stall is cleared upon receiving SETUP.
      ep0_.out.stalled = false;

      if (zx_status_t status = Ep0ReadBuffer(sizeof(ep0_.cur_setup), &ep0_.cur_setup);
          status != ZX_OK) {
        fdf::error("Ep0ReadBuffer(setup) failed: {}", zx_status_get_string(status));
        Ep0EndAndStall();
        Ep0QueueSetup();
        break;
      }

      fdf::debug("got setup: type: 0x{:02x} req: {} value: {} index: {} length: {}",
                 ep0_.cur_setup.bm_request_type, ep0_.cur_setup.b_request, ep0_.cur_setup.w_value,
                 ep0_.cur_setup.w_index, ep0_.cur_setup.w_length);

      const bool is_two_stage = ep0_.cur_setup.w_length == 0;
      const bool is_out = usb_request_is_out(ep0_.cur_setup.bm_request_type);

      if (is_two_stage || IsTestModeRequest(ep0_.cur_setup)) {
        ep0_.state = Ep0::State::TwoStage;
        HandleEp0Setup(0);
        break;
      }

      // For out-type three-stage transfers, data is first read from the host and then passed up
      // through the stack. For all in-type transfers, the stack generates in-data, and then
      // transfers it to the host.
      if (is_out) {
        // The DWC3 controller requires OUT TRB lengths to be multiples of the endpoint's max
        // packet size, and only retires an unchained OUT TRB when a short packet arrives or
        // TRB_BUFSIZ reaches zero. Round w_length up to ep0_.out.max_packet_size so MPS-aligned
        // transfers reach TRB_BUFSIZ == 0 while unaligned transfers remain MPS-aligned and retire
        // on the final short packet.
        ZX_DEBUG_ASSERT(ep0_.out.max_packet_size > 0);
        ep0_.cur_transfer_len =
            fbl::round_up<size_t>(ep0_.cur_setup.w_length, ep0_.out.max_packet_size);
        ZX_DEBUG_ASSERT(ep0_.cur_transfer_len <= ep0_.buffer->size());
        if (zx_status_t status =
                EpStartSingleTransfer(ep0_.out, ep0_.shared_fifo, TRB_TRBCTL_CONTROL_DATA,
                                      ep0_.buffer->phys(), ep0_.cur_transfer_len);
            status != ZX_OK) {
          fdf::error("EP0 DataOut start failed: {}", zx_status_get_string(status));
          if (status != ZX_ERR_TIMED_OUT) {
            Ep0EndAndStall();
            static_cast<void>(Ep0QueueSetup());
            break;
          }
        }
        ep0_.state = Ep0::State::DataOut;
      } else {
        ep0_.state = Ep0::State::DataIn;
        HandleEp0Setup(std::min<size_t>(ep0_.cur_setup.w_length, ep0_.buffer->size()));
      }
      break;
    }
    case Ep0::State::DataOut: {
      if (!trb.has_value()) {
        return;
      }

      const size_t expected = ep0_.cur_transfer_len;
      const size_t remaining = TRB_BUFSIZ(trb->status);
      zx_off_t received = 0;
      if (remaining > expected) {
        fdf::error(
            "Underflow detected on Ep0 OUT: expected {}, remaining {}. Clamping received to 0",
            expected, remaining);
      } else {
        received = expected - remaining;
      }
      if (received > ep0_.cur_setup.w_length) {
        fdf::error(
            "DataOut overflow: received {}, w_length {} "
            "(cur_setup: req_type=0x{:02x}, req=0x{:02x}, val=0x{:04x}, idx=0x{:04x})",
            received, ep0_.cur_setup.w_length, ep0_.cur_setup.bm_request_type,
            ep0_.cur_setup.b_request, ep0_.cur_setup.w_value, ep0_.cur_setup.w_index);
        metrics_.RecordEvent(std::format(
            "ep0: Stalled DataOut overflow "
            "[type=0x{:02x} req=0x{:02x} val=0x{:04x} idx=0x{:04x} len={} received={}]",
            ep0_.cur_setup.bm_request_type, ep0_.cur_setup.b_request, ep0_.cur_setup.w_value,
            ep0_.cur_setup.w_index, ep0_.cur_setup.w_length, received));
        Ep0EndAndStall();
        Ep0QueueSetup();
        break;
      }
      ep0_.out.total_transfers++;
      ep0_.out.total_bytes += received;
      ep0_.state = Ep0::State::WaitNrdyIn;
      if (!io_coherent_dma_) {
        if (auto status = ep0_.buffer->CacheFlushInvalidate(0, ep0_.buffer->size());
            status.is_error()) {
          fdf::error("CacheFlushInvalidate failed: {}", status);
          Ep0EndAndStall();
          Ep0QueueSetup();
          break;
        }
      }
      HandleEp0Setup(received);
      break;
    }
    case Ep0::State::DataIn: {
      if (!trb.has_value()) {
        return;
      }
      const size_t expected = ep0_.cur_transfer_len;
      const size_t remaining = TRB_BUFSIZ(trb->status);
      zx_off_t transferred = 0;
      if (remaining > expected) {
        fdf::error(
            "Underflow detected on Ep0 IN: expected {}, remaining {}. Clamping transferred to 0",
            expected, remaining);
      } else {
        transferred = expected - remaining;
      }
      ep0_.in.total_transfers++;
      ep0_.in.total_bytes += transferred;

      if (transferred < ep0_.cur_setup.w_length && (transferred % ep0_.in.max_packet_size) == 0 &&
          transferred > 0) {
        ep0_.cur_transfer_len = 0;
        if (zx_status_t status =
                EpStartSingleTransfer(ep0_.in, ep0_.shared_fifo, TRB_TRBCTL_CONTROL_DATA, 0, 0);
            status != ZX_OK) {
          fdf::error("EP0 WaitZlpIn start failed: {}", zx_status_get_string(status));
          if (status != ZX_ERR_TIMED_OUT) {
            Ep0EndAndStall();
            static_cast<void>(Ep0QueueSetup());
            break;
          }
        }
        ep0_.state = Ep0::State::WaitZlpIn;
        break;
      }

      ep0_.state = Ep0::State::WaitNrdyOut;
      break;
    }
    case Ep0::State::WaitZlpIn: {
      if (!trb.has_value()) {
        return;
      }
      ep0_.in.total_transfers++;
      ep0_.state = Ep0::State::WaitNrdyOut;
      break;
    }
    case Ep0::State::Status: {
      if (!trb.has_value()) {
        return;
      }
      // Apply the latched test mode selector to DCTL.TSTCTL only after the Status stage has
      // completed, masking ULSTCHNGREQ to avoid triggering an unintended link state change.
      if (ep0_.test_mode != 0) {
        auto* mmio = get_mmio();
        DCTL::Get().ReadFrom(mmio).set_ULSTCHNGREQ(0).set_TSTCTL(ep0_.test_mode).WriteTo(mmio);
        ep0_.test_mode = 0;
      }
      Ep0QueueSetup();
      break;
    }
    default:
      fdf::error("unexpected XferComplete state={}", ep0_.state);
      break;
  }
}

void Dwc3::HandleEp0TransferNotReadyEvent(uint8_t ep_num, uint32_t stage) {
  TRACE_DURATION("dwc3", "Dwc3::HandleEp0TransferNotReadyEvent", "ep_num", ep_num, "stage", stage);
  fdf::debug("Dwc3::HandleEp0TransferNotReadyEvent state {} stage {}", ep0_.state, stage);

  ZX_ASSERT(is_ep0_num(ep_num));

  switch (ep0_.state) {
    case Ep0::State::None:
      if ((stage == DEPEVT_XFER_NOT_READY_STAGE_DATA) ||
          (stage == DEPEVT_XFER_NOT_READY_STAGE_STATUS)) {
        Ep0EndAndStall();
        Ep0QueueSetup();
      }
      break;
    case Ep0::State::Setup:
      if ((stage == DEPEVT_XFER_NOT_READY_STAGE_DATA) ||
          (stage == DEPEVT_XFER_NOT_READY_STAGE_STATUS)) {
        // Stall if we receive XferNotReady(Data/Status) while waiting for setup to complete. Do not
        // call Ep0EndAndStall() or Ep0QueueSetup() here because a Setup TRB is already active on
        // ep0_.out in State::Setup.
        EpSetStall(ep0_.out, true);
      }
      break;
    case Ep0::State::TwoStage:
    case Ep0::State::WaitNrdyIn:
    case Ep0::State::WaitFidl:
    case Ep0::State::WaitHost:
      if (stage == DEPEVT_XFER_NOT_READY_STAGE_DATA ||
          (stage == DEPEVT_XFER_NOT_READY_STAGE_STATUS && ep_num != kEp0In)) {
        Ep0EndAndStall();
        Ep0QueueSetup();
      } else if (stage == DEPEVT_XFER_NOT_READY_STAGE_STATUS) {
        if (ep0_.state == Ep0::State::WaitHost) {
          Ep0StartStatusIn();
        } else {
          ep0_.state = Ep0::State::WaitFidl;
        }
      } else {
        fdf::error(
            "unexpected XferNotReady stage {} on ep{} in state {} "
            "(cur_setup: req_type=0x{:02x}, req=0x{:02x}, val=0x{:04x}, idx=0x{:04x}, len={})",
            stage, ep_num, ep0_.state, ep0_.cur_setup.bm_request_type, ep0_.cur_setup.b_request,
            ep0_.cur_setup.w_value, ep0_.cur_setup.w_index, ep0_.cur_setup.w_length);
      }
      break;
    case Ep0::State::DataOut:
      if ((ep_num == kEp0In) && (stage == DEPEVT_XFER_NOT_READY_STAGE_DATA)) {
        // End transfer and stall if we receive XferNotReady(Data) in the opposite direction.
        Ep0EndAndStall();
        Ep0QueueSetup();
      }
      break;
    case Ep0::State::DataIn:
      if ((ep_num == kEp0Out) && (stage == DEPEVT_XFER_NOT_READY_STAGE_DATA)) {
        // End transfer and stall if we receive XferNotReady(Data) in the opposite direction.
        Ep0EndAndStall();
        Ep0QueueSetup();
      }
      break;
    case Ep0::State::WaitNrdyOut:
      if (ep_num == kEp0Out) {
        if (zx_status_t status =
                EpStartSingleTransfer(ep0_.out, ep0_.shared_fifo, TRB_TRBCTL_STATUS_3, 0, 0);
            status != ZX_OK) {
          fdf::error("EP0 StatusOut start failed: {}", zx_status_get_string(status));
          if (status != ZX_ERR_TIMED_OUT) {
            Ep0EndAndStall();
            static_cast<void>(Ep0QueueSetup());
            break;
          }
        }
        ep0_.state = Ep0::State::Status;
      }
      break;
    case Ep0::State::WaitZlpIn:
      if ((ep_num == kEp0Out) && (stage == DEPEVT_XFER_NOT_READY_STAGE_DATA)) {
        // End transfer and stall if we receive XferNotReady(Data) in the opposite direction.
        Ep0EndAndStall();
        Ep0QueueSetup();
      }
      break;
    case Ep0::State::Status:
    default:
      fdf::error("ready unhandled state {}", ep0_.state);
      break;
  }
}

void Dwc3::Ep0CancelTransfers() {
  for (Endpoint* ep : {&ep0_.out, &ep0_.in}) {
    if (is_active()) {
      if (ep->transfer_state == Endpoint::TransferState::kStartingSingle) {
        ep->stale_starts_to_end++;
      } else if (ep->TransferStateIsActive() && ep->rsrc_id != Endpoint::kInvalidResourceId) {
        CmdEpEndTransfer(*ep, /*cmd_ioc=*/false);
      }
    }
    ep->transfer_state = Endpoint::TransferState::kIdle;
    ep->rsrc_id = Endpoint::kInvalidResourceId;
  }
  // While a DEPSTRTXFER is still in flight on either EP0 direction (stale_starts_to_end > 0), the
  // controller may still be fetching the TRB at the head of ep0_.shared_fifo: leave it alone until
  // all stale starts have been ended (HandleEpTransferStartedEvent) or the event ring is stopped
  // (StopEvents()).
  if (ep0_.out.stale_starts_to_end == 0 && ep0_.in.stale_starts_to_end == 0) {
    for (Endpoint* ep : {&ep0_.out, &ep0_.in}) {
      ep0_.shared_fifo.SkipTrbs(ep->queued_trbs);
      ep->queued_trbs = 0;
    }
    ZX_ASSERT_MSG(ep0_.shared_fifo.IsEmpty(),
                  "EP0 shared FIFO leaked %zu active TRBs after Ep0CancelTransfers",
                  ep0_.shared_fifo.GetActiveCount());
  }
}

void Dwc3::Ep0EndAndStall() {
  Ep0CancelTransfers();
  // DWC3 requires EP0 protocol stalls to be issued on physical EP0 (ep0_.out).
  EpSetStall(ep0_.out, true);
}

bool Dwc3::Ep0StartStatusIn() {
  if (ep0_.control_in_flight) {
    const std::string detail = std::format(
        "Control([type=0x{:02x} req=0x{:02x} val=0x{:04x} idx=0x{:04x} len={}]) "
        "still in flight (ep=1, state={})",
        ep0_.cur_setup.bm_request_type, ep0_.cur_setup.b_request, ep0_.cur_setup.w_value,
        ep0_.cur_setup.w_index, ep0_.cur_setup.w_length, ep0_.state);
    fdf::error("Refusing EP0 IN status stage while {}", detail);
    metrics_.RecordEvent(std::format("ep0: Aborted status stage with {}", detail));
    Ep0EndAndStall();
    static_cast<void>(Ep0QueueSetup());
    return false;
  }
  const uint32_t trb_control =
      (ep0_.cur_setup.w_length == 0) ? TRB_TRBCTL_STATUS_2 : TRB_TRBCTL_STATUS_3;
  if (zx_status_t status = EpStartSingleTransfer(ep0_.in, ep0_.shared_fifo, trb_control, 0, 0);
      status != ZX_OK) {
    fdf::error("EP0 StatusIn start failed: {}", zx_status_get_string(status));
    if (status != ZX_ERR_TIMED_OUT) {
      Ep0EndAndStall();
      static_cast<void>(Ep0QueueSetup());
      return false;
    }
  }
  ep0_.state = Ep0::State::Status;
  return true;
}

void Dwc3::HandleEp0Setup(size_t length) {
  TRACE_DURATION("dwc3", "Dwc3::HandleEp0Setup", "length", length);
  // Copy the setup packet to ensure it is correctly captured in the Then closure.
  fdescriptor::wire::UsbSetup setup = ep0_.cur_setup;

  auto fail = [this]() {
    Ep0EndAndStall();
    Ep0QueueSetup();
  };

  if (setup.bm_request_type == kStandardDeviceOut) {
    // handle some special setup requests in this driver
    switch (setup.b_request) {
      case fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress):
        if (setup.w_value > 127 || setup.w_index != 0 || setup.w_length != 0) {
          fail();
          return;
        }
        SetDeviceAddress(setup.w_value);
        ep0_.state = Ep0::State::WaitHost;
        return;
      case fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration): {
        if (setup.w_length != 0) {
          fail();
          return;
        }
        ResetConfiguration();
        const uint64_t setup_gen = ep0_.setup_generation;
        WaitForAllUserEndpointsIdle([this, setup, length, setup_gen](bool idle) {
          if (!idle || !power_on_ || ep0_.setup_generation != setup_gen ||
              (ep0_.state != Ep0::State::TwoStage && ep0_.state != Ep0::State::WaitFidl)) {
            return;
          }
          if (zx_status_t status = Ep0StartEndpoints(); status != ZX_OK) {
            if (status != ZX_ERR_TIMED_OUT) {
              Ep0EndAndStall();
              static_cast<void>(Ep0QueueSetup());
            }
            return;
          }
          DoControlCall(setup, length);
        });
        return;
      }
      case fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature):
        if (setup.w_value == fidl::ToUnderlying(fdescriptor::FeatureSelector::kDeviceTestMode)) {
          const uint8_t test_selector = static_cast<uint8_t>(setup.w_index >> 8);
          if (ep0_.cur_speed != fdescriptor::wire::UsbSpeed::kHigh || (setup.w_index & 0xff) != 0 ||
              setup.w_length != 0 ||
              test_selector < fidl::ToUnderlying(fdescriptor::TestModeSelector::kTestJ) ||
              test_selector > fidl::ToUnderlying(fdescriptor::TestModeSelector::kTestForceEnable)) {
            fail();
            return;
          }
          ep0_.test_mode = test_selector;
          ep0_.state = Ep0::State::WaitHost;
          return;
        }
        break;
      case fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature):
        if (setup.w_value == fidl::ToUnderlying(fdescriptor::FeatureSelector::kDeviceTestMode)) {
          // The Test_Mode feature cannot be cleared by the ClearFeature() request.
          fail();
          return;
        }
        break;
      default:
        // fall through to the common DoControlCall
        break;
    }
  }

  DoControlCall(setup, length);
}

void Dwc3::DoControlCall(fdescriptor::wire::UsbSetup setup, size_t length) {
  auto fail = [this]() {
    Ep0EndAndStall();
    Ep0QueueSetup();
  };
  if (!dci_intf_.is_valid()) {
    fail();
    return;
  }

  const bool is_out = usb_request_is_out(setup.bm_request_type);

  // We can't fit this in FIDL so we can't dispatch. Log loudly and fail.
  static_assert(fuchsia_hardware_usb_dci::kMaxControlRequestLen <= kEp0BufferSize);
  if (is_out && length > fuchsia_hardware_usb_dci::kMaxControlRequestLen) {
    fdf::error(
        "control data request too large ({}) bm_request_type=0x{:02X}, "
        "b_request=0x{:02X}, w_value=0x{:04X}, w_index=0x{:04X}, w_length={}",
        length, setup.bm_request_type, setup.b_request, setup.w_value, setup.w_index,
        setup.w_length);
    fail();
    return;
  }

  fidl::Arena arena;
  fidl::VectorView<uint8_t> out_payload;
  if (is_out && length > 0) {
    out_payload = fidl::VectorView<uint8_t>(arena, length);
    if (zx_status_t status = Ep0ReadBuffer(length, out_payload.data()); status != ZX_OK) {
      fdf::error("ep0 buffer Read failed: {}", zx_status_get_string(status));
      fail();
      return;
    }
  }

  const uint64_t setup_gen = ep0_.setup_generation;
  ep0_.control_in_flight = true;
  dci_intf_.buffer(arena)
      ->Control(setup, out_payload)
      .Then([this, is_out, fail, length, setup,
             setup_gen](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::Control>&
                            result) {
        // Check setup_generation first so stale replies during a disconnect drain, controller
        // stop, or power-off log at debug without touching hardware.
        if (ep0_.setup_generation != setup_gen) {
          const char* status_str = "ZX_OK";
          if (!result.ok()) {
            status_str = result.status_string();
          } else if (result->is_error()) {
            status_str = zx_status_get_string(result->error_value());
          }
          fdf::debug(
              "Ignoring stale Control([type=0x{:02x} req=0x{:02x} val=0x{:04x} idx=0x{:04x} "
              "len={}]) completion: gen {} != current {} (status={})",
              setup.bm_request_type, setup.b_request, setup.w_value, setup.w_index, setup.w_length,
              setup_gen, ep0_.setup_generation, status_str);
          return;
        }
        ep0_.control_in_flight = false;

        if (!is_active() || stopping_) {
          // Return if the core powered off, stopped, or started draining a disconnect between the
          // setup event and the reply from the child.
          return;
        }

        if (!result.ok()) {
          fdf::error("(framework) Control() length = {}: {}", length, result.FormatDescription());
          metrics_.RecordEvent(
              std::format("ep0: Stalled setup request "
                          "[type=0x{:02x} req=0x{:02x} val=0x{:04x} idx=0x{:04x} len={}] "
                          "(framework error: {})",
                          setup.bm_request_type, setup.b_request, setup.w_value, setup.w_index,
                          setup.w_length, result.status_string()));
          fail();
          return;
        }
        if (result->is_error()) {
          if (result->error_value() != ZX_ERR_NOT_SUPPORTED) {
            fdf::error(
                "Control([type=0x{:02x} req=0x{:02x} val=0x{:04x} idx=0x{:04x} len={}]) request failed: {}",
                setup.bm_request_type, setup.b_request, setup.w_value, setup.w_index,
                setup.w_length, zx_status_get_string(result->error_value()));
          } else {
            fdf::debug("Control request failed: {}", zx_status_get_string(result->error_value()));
          }
          metrics_.RecordEvent(
              std::format("ep0: Stalled setup request "
                          "[type=0x{:02x} req=0x{:02x} val=0x{:04x} idx=0x{:04x} len={}] "
                          "(error: {})",
                          setup.bm_request_type, setup.b_request, setup.w_value, setup.w_index,
                          setup.w_length, zx_status_get_string(result->error_value())));
          fail();
          return;
        }

        switch (ep0_.state) {
          case Ep0::State::TwoStage:
          case Ep0::State::WaitNrdyIn:
            ep0_.state = Ep0::State::WaitHost;
            break;
          case Ep0::State::WaitFidl:
            if (!Ep0StartStatusIn()) {
              return;
            }
            break;
          case Ep0::State::WaitHost:
            // Nonsensical case that should never happen. See state commentary.
            fdf::error("Invalid Ep0 state");
            fail();
            break;
          default:
            if (!is_out) {
              // A lightweight byte-span is used to make it easier to process the read data.
              cpp20::span<uint8_t> read_data{result.value()->read.get()};
              // Do not exceed the host's requested w_length or the EP0 buffer size.
              if (read_data.size_bytes() > length) {
                fdf::error(
                    "DataIn overflow: response size {}, allowed {} "
                    "(setup: req_type=0x{:02x}, req=0x{:02x}, val=0x{:04x}, idx=0x{:04x}, len={})",
                    read_data.size_bytes(), length, setup.bm_request_type, setup.b_request,
                    setup.w_value, setup.w_index, setup.w_length);
                metrics_.RecordEvent(std::format(
                    "ep0: Stalled DataIn overflow "
                    "[type=0x{:02x} req=0x{:02x} val=0x{:04x} idx=0x{:04x} len={} allowed={} "
                    "response={}]",
                    setup.bm_request_type, setup.b_request, setup.w_value, setup.w_index,
                    setup.w_length, length, read_data.size_bytes()));
                fail();
                return;
              }

              if (!read_data.empty()) {
                if (zx_status_t status = Ep0WriteBuffer(read_data.data(), read_data.size_bytes());
                    status != ZX_OK) {
                  fdf::error("Write failed: {}", zx_status_get_string(status));
                  fail();
                  return;
                }
              }

              fdf::debug("HandleSetup success: actual {}", read_data.size_bytes());
              // queue a write for the data phase
              ep0_.cur_transfer_len = read_data.size_bytes();
              if (zx_status_t status =
                      EpStartSingleTransfer(ep0_.in, ep0_.shared_fifo, TRB_TRBCTL_CONTROL_DATA,
                                            ep0_.buffer->phys(), read_data.size_bytes());
                  status != ZX_OK) {
                fdf::error("EP0 DataIn start failed: {}", zx_status_get_string(status));
                if (status != ZX_ERR_TIMED_OUT) {
                  fail();
                  return;
                }
              }
            }
        }

        if (setup.bm_request_type == kStandardDeviceOut &&
            setup.b_request == fdescriptor::StandardRequest::kSetConfiguration) {
          SetDeviceState(setup.w_value == 0 ? fpolicy::DeviceState::kAddress
                                            : fpolicy::DeviceState::kConfigured);
        }
      });
}

}  // namespace dwc3
