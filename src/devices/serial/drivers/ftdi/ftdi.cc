// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ftdi.h"

#include <fidl/fuchsia.hardware.serial/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/zx/time.h>
#include <zircon/assert.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <array>
#include <cstring>
#include <span>

#include <fbl/auto_lock.h>
#include <usb/descriptors.h>
#include <usb/interface-list.h>

#include "ftdi-i2c.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;

namespace ftdi_serial {

namespace {

bool IsTerminalStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_PEER_CLOSED ||
         status == ZX_ERR_CANCELED;
}

bool IsPermanentTransferError(zx_status_t status) {
  return status == ZX_ERR_INVALID_ARGS || status == ZX_ERR_NOT_SUPPORTED ||
         status == ZX_ERR_BAD_STATE || status == ZX_ERR_INTERNAL;
}

std::optional<uint64_t> ExtractSingleVmoId(const usb::FidlRequest& request) {
  const auto& data = request->data();
  if (!data.has_value() || data->size() != 1) {
    return std::nullopt;
  }
  return data->at(0).vmo_id();
}

void MoveRequests(std::vector<usb::FidlRequest>& from, std::vector<usb::FidlRequest>& to) {
  for (auto& req : from) {
    to.push_back(std::move(req));
  }
  from.clear();
}

struct ValidatedVmoBuffer {
  usb::MappedVmo mapped;
  uint64_t vmo_id = 0;
};

zx::result<ValidatedVmoBuffer> ValidateAndMapSingleVmoBuffer(const usb::FidlRequest& request,
                                                             usb::EndpointClient<FtdiDevice>& ep) {
  const std::optional<uint64_t> vmo_id = ExtractSingleVmoId(request);
  if (!vmo_id.has_value()) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  zx::result<usb::MappedVmo> mapped = ep.GetMapped()(*vmo_id);
  if (mapped.is_error()) {
    return mapped.take_error();
  }
  return zx::ok(ValidatedVmoBuffer{
      .mapped = *mapped,
      .vmo_id = *vmo_id,
  });
}

struct MappedInBuffer {
  std::span<const uint8_t> data;
  size_t region_offset = 0;
};

zx::result<MappedInBuffer> MapAndInvalidateInBuffer(const usb::FidlRequest& request,
                                                    usb::MappedVmo mapped, size_t transfer_size) {
  const auto& data_regions = request->data();
  if (!data_regions.has_value() || data_regions->size() != 1) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  const size_t reg_offset = data_regions->at(0).offset().value_or(0);
  if (transfer_size > kUsbBufSize || reg_offset > mapped.size ||
      transfer_size > mapped.size - reg_offset) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  const auto* ptr =
      reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(mapped.addr) + reg_offset);
  if (transfer_size > 0) {
    const zx_status_t status =
        zx_cache_flush(ptr, transfer_size, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return zx::ok(MappedInBuffer{
      .data = std::span<const uint8_t>(ptr, transfer_size),
      .region_offset = reg_offset,
  });
}

}  // namespace

FtdiDevice::FtdiDevice() : fdf::DriverBase2(kDriverName) {}

FtdiDevice::~FtdiDevice() = default;

zx::result<> FtdiDevice::PrepareInRequest(usb::FidlRequest& request, usb::MappedVmo mapped) {
  auto& data_regions = request->data();
  if (!data_regions.has_value() || data_regions->size() != 1) {
    fdf::error("ftdi: invalid IN request buffer geometry");
    return zx::error(ZX_ERR_INTERNAL);
  }
  if (mapped.size < kUsbBufSize) {
    fdf::error("ftdi: IN request buffer size {} < {}", mapped.size, kUsbBufSize);
    return zx::error(ZX_ERR_INTERNAL);
  }
  data_regions->at(0).offset(0).size(kUsbBufSize);
  const zx_status_t status = zx_cache_flush(reinterpret_cast<void*>(mapped.addr), kUsbBufSize,
                                            ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  if (status != ZX_OK) {
    fdf::error("ftdi: IN request cache flush/invalidate failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  return zx::ok();
}

zx::result<> FtdiDevice::PrepareInRequest(usb::FidlRequest& request,
                                          usb::EndpointClient<FtdiDevice>& ep) {
  zx::result<ValidatedVmoBuffer> buf = ValidateAndMapSingleVmoBuffer(request, ep);
  if (buf.is_error()) {
    fdf::error("ftdi: IN request failed to resolve VMO mapping: {}", buf);
    return buf.take_error();
  }
  return PrepareInRequest(request, buf->mapped);
}

zx::result<cpp20::span<const uint8_t>> FtdiDevice::PrepareOutRequest(
    usb::FidlRequest& request, usb::MappedVmo mapped, cpp20::span<const uint8_t> data) {
  auto& data_regions = request->data();
  if (!data_regions.has_value() || data_regions->size() != 1) {
    fdf::error("ftdi: invalid OUT request buffer geometry");
    return zx::error(ZX_ERR_INTERNAL);
  }
  const size_t max_len = std::min<size_t>(kUsbBufSize, mapped.size);
  if (max_len == 0) {
    fdf::error("ftdi: OUT request has zero-sized mapped VMO");
    return zx::error(ZX_ERR_INTERNAL);
  }
  const size_t to_copy = std::min(data.size(), max_len);
  auto* dst = reinterpret_cast<uint8_t*>(static_cast<uintptr_t>(mapped.addr));
  if (to_copy > 0) {
    std::memcpy(dst, data.data(), to_copy);
    const zx_status_t flush_status = zx_cache_flush(dst, to_copy, ZX_CACHE_FLUSH_DATA);
    if (flush_status != ZX_OK) {
      fdf::error("ftdi: OUT request cache flush failed: {}", zx_status_get_string(flush_status));
      return zx::error(flush_status);
    }
  }
  data_regions->at(0).offset(0).size(to_copy);
  return zx::ok(data.subspan(to_copy));
}

zx::result<FtdiDevice::PreparedOutRequest> FtdiDevice::PrepareOutRequest(
    usb::FidlRequest& request, cpp20::span<const uint8_t> data) {
  zx::result<ValidatedVmoBuffer> buf = ValidateAndMapSingleVmoBuffer(request, bulk_out_ep_);
  if (buf.is_error()) {
    fdf::error("ftdi: OUT request failed to resolve VMO mapping: {}", buf);
    return buf.take_error();
  }
  zx::result<cpp20::span<const uint8_t>> remaining = PrepareOutRequest(request, buf->mapped, data);
  if (remaining.is_error()) {
    return remaining.take_error();
  }
  return zx::ok(PreparedOutRequest{
      .remaining = *remaining,
      .vmo_id = buf->vmo_id,
  });
}

zx::result<> FtdiDevice::CancelEndpoint(usb::EndpointClient<FtdiDevice>& ep, const char* name,
                                        bool expected_teardown) {
  if (!ep.client().is_valid()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  fidl::WireResult result = ep.client().wire_sync()->CancelAll();
  if (!result.ok()) {
    if (expected_teardown &&
        (result.status() == ZX_ERR_PEER_CLOSED || result.status() == ZX_ERR_CANCELED)) {
      fdf::debug("ftdi: {} endpoint already closed during Stop: {}", name,
                 result.FormatDescription());
    } else {
      fdf::warn("ftdi: CancelAll failed on {} endpoint: {}", name, result.FormatDescription());
    }
    return zx::error(result.status());
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    if (expected_teardown && IsTerminalStatus(err)) {
      fdf::debug("ftdi: {} endpoint already absent during Stop: {}", name,
                 zx_status_get_string(err));
    } else {
      fdf::warn("ftdi: CancelAll returned error on {} endpoint: {}", name,
                zx_status_get_string(err));
    }
    return zx::error(err);
  }
  return zx::ok();
}

zx::result<> FtdiDevice::ControlOut(uint8_t request_type, uint8_t request, uint16_t value,
                                    uint16_t index) {
  if (!usb_client_.is_valid()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = request_type,
      .b_request = request,
      .w_value = value,
      .w_index = index,
      .w_length = 0,
  };
  fidl::WireResult result =
      fidl::WireCall(usb_client_)->ControlTransfer(setup, /*timeout_ns=*/0, {});
  if (!result.ok()) {
    return zx::error(result.status());
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    return zx::error(err == ZX_OK ? ZX_ERR_INTERNAL : err);
  }
  return zx::ok();
}

zx::result<> FtdiDevice::ClearEndpointHalt(uint8_t ep_addr) {
  if (!usb_client_.is_valid()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  fidl::WireResult reset_result = fidl::WireCall(usb_client_)->ResetEndpoint(ep_addr);
  if (!reset_result.ok()) {
    return zx::error(reset_result.status());
  }
  // xHCI returns ZX_ERR_INVALID_ARGS if an endpoint is not marked stalled. Other non-OK statuses
  // (including ZX_ERR_NOT_SUPPORTED) indicate the host endpoint ring was not reset.
  if (reset_result->is_error()) {
    const zx_status_t err = reset_result->error_value();
    if (err != ZX_ERR_INVALID_ARGS) {
      return zx::error(err == ZX_OK ? ZX_ERR_INTERNAL : err);
    }
  }
  return ControlOut(kStandardEndpointOut,
                    fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                    fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt), ep_addr);
}

FtdiDevice::VmoIdBatch FtdiDevice::TrackBulkInLocked(const std::vector<usb::FidlRequest>& reqs) {
  VmoIdBatch batch;
  for (const auto& req : reqs) {
    if (std::optional<uint64_t> vmo_id = ExtractSingleVmoId(req); vmo_id.has_value()) {
      active_in_vmos_.Insert(*vmo_id);
      ZX_DEBUG_ASSERT(batch.count < batch.ids.size());
      if (batch.count < batch.ids.size()) {
        batch.ids[batch.count++] = *vmo_id;
      }
    }
  }
  return batch;
}

void FtdiDevice::UntrackBulkInLocked(const VmoIdBatch& batch) {
  for (size_t i = 0; i < batch.count; ++i) {
    active_in_vmos_.Erase(batch.ids[i]);
  }
}

void FtdiDevice::FinishWriteContextLocked(std::optional<WriteContext>& out_completed) {
  write_context_.swap(out_completed);
  if (!out_completed) {
    return;
  }
  for (uint64_t vmo_id : out_completed->in_flight_vmo_ids) {
    stale_out_vmo_ids_.insert(vmo_id);
  }
  stale_out_malformed_count_ += out_completed->malformed_completions;
  NormalizeStaleOutLocked();
  if (HasPendingStaleOutLocked() && out_completed->saw_io_refused) {
    pending_bulk_out_halt_clear_ = true;
  }
}

void FtdiDevice::ResetTransferStateLocked(bool clear_in_tracking) {
  pending_bulk_out_halt_clear_ = false;
  bulk_out_halted_ = false;
  pending_in_requeues_ = 0;
  read_offset_ = 0;
  ClearStaleOutLocked();
  if (clear_in_tracking) {
    bulk_in_state_ = BulkInState::kActive;
    active_in_vmos_.clear();
    resync_in_vmos_.clear();
    resync_min_expected_responses_ = 0;
  }
  sync_completion_signal(&serial_readable_);
}

bool FtdiDevice::FailStrandedReadsLocked(std::optional<ReadCompleter::Async>* out_completer) {
  if (stopping_ || endpoints_unbound_ || !HasNoPendingReadsLocked()) {
    return false;
  }
  if (out_completer != nullptr && !*out_completer && read_completer_) {
    out_completer->swap(read_completer_);
  }
  if (completed_reads_queue_.empty()) {
    sync_completion_signal(&serial_readable_);
  }
  return true;
}

void FtdiDevice::HandleOutQueueFailureLocked(zx_status_t status,
                                             const std::vector<uint64_t>& vmo_ids,
                                             std::optional<WriteContext>& out_completed) {
  if (!write_context_) {
    return;
  }
  write_context_->data = {};
  if (write_context_->status == ZX_OK) {
    write_context_->status = status;
  }
  for (uint64_t vmo_id : vmo_ids) {
    write_context_->EraseInFlight(vmo_id);
  }
  if (write_context_->pending_requests() == 0 && !out_completed) {
    FinishWriteContextLocked(out_completed);
  }
}

void FtdiDevice::OnEndpointUnbind(const char* name, fidl::UnbindInfo info) {
  std::optional<ReadCompleter::Async> read_completer;
  std::optional<WriteContext> write_context;
  std::deque<CompletedRead> buffered_reads;
  std::vector<usb::FidlRequest> stalled_reads;

  {
    fbl::AutoLock lock(&mutex_);
    if (stopping_) {
      fdf::debug("ftdi: {} endpoint unbound during Stop: {}", name, info.FormatDescription());
      return;
    }
    fdf::warn("ftdi: {} endpoint unbound unexpectedly: {}", name, info.FormatDescription());
    endpoints_unbound_ = true;
    // Keep active_in_vmos_/resync_in_vmos_ intact until FinishStop closes endpoints so in-flight
    // bulk-IN completions during teardown return cleanly via PutRequest.
    ResetTransferStateLocked(/*clear_in_tracking=*/false);
    read_completer_.swap(read_completer);
    write_context_.swap(write_context);
    completed_reads_queue_.swap(buffered_reads);
    stalled_in_requests_.swap(stalled_reads);
  }

  for (auto& entry : buffered_reads) {
    bulk_in_ep_.PutRequest(std::move(entry.request));
  }
  for (auto& req : stalled_reads) {
    bulk_in_ep_.PutRequest(std::move(req));
  }

  fdf::Arena arena('FTDI');
  if (read_completer) {
    read_completer->buffer(arena).ReplyError(ZX_ERR_IO_NOT_PRESENT);
  }
  if (write_context) {
    if (write_context->status == ZX_OK) {
      write_context->status = ZX_ERR_IO_NOT_PRESENT;
    }
    write_context->Complete(arena);
  }
}

void FtdiDevice::FinishStop() {
  std::deque<CompletedRead> buffered_reads;
  std::vector<usb::FidlRequest> stalled_reads;
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&mutex_);
    completed_reads_queue_.swap(buffered_reads);
    stalled_in_requests_.swap(stalled_reads);
    if (stop_completer_.has_value()) {
      stop_completer.emplace(std::move(*stop_completer_));
      stop_completer_.reset();
    }
  }

  for (auto& entry : buffered_reads) {
    bulk_in_ep_.PutRequest(std::move(entry.request));
  }
  buffered_reads.clear();
  for (auto& req : stalled_reads) {
    bulk_in_ep_.PutRequest(std::move(req));
  }
  stalled_reads.clear();

  static_cast<void>(CancelEndpoint(bulk_in_ep_, "bulk IN", /*expected_teardown=*/true));
  static_cast<void>(CancelEndpoint(bulk_out_ep_, "bulk OUT", /*expected_teardown=*/true));

  bulk_in_ep_.Close();
  bulk_out_ep_.Close();

  {
    fbl::AutoLock lock(&mutex_);
    ResetTransferStateLocked(/*clear_in_tracking=*/true);
  }

  if (stop_completer) {
    (*stop_completer)(zx::ok());
  }
}

void FtdiDevice::ReadComplete(std::vector<fendpoint::Completion> completions) {
  std::function<void()> on_complete_cb;
  auto notify_test = fit::defer([&] {
    if (on_complete_cb) {
      on_complete_cb();
    }
  });

  struct ParsedInCompletion {
    uint64_t vmo_id = 0;
    std::optional<usb::FidlRequest> req;
    usb::MappedVmo mapped;
    zx_status_t raw_status = ZX_OK;
    zx_status_t effective_status = ZX_OK;
    MappedInBuffer rx_buffer;
  };

  std::vector<ParsedInCompletion> parsed;
  parsed.reserve(completions.size());
  size_t unidentified_malformed_count = 0;

  for (auto& completion : completions) {
    auto& maybe_req = completion.request();
    if (!maybe_req.has_value()) {
      fdf::error("ftdi: ReadComplete missing request");
      ++unidentified_malformed_count;
      continue;
    }

    usb::FidlRequest req(std::move(*maybe_req));
    std::optional<uint64_t> vmo_id = ExtractSingleVmoId(req);
    if (!vmo_id.has_value()) {
      fdf::error("ftdi: ReadComplete malformed request buffer (ZX_ERR_INVALID_ARGS); dropping");
      ++unidentified_malformed_count;
      continue;
    }

    ParsedInCompletion item{
        .vmo_id = *vmo_id,
    };
    zx::result<usb::MappedVmo> mapped = bulk_in_ep_.GetMapped()(*vmo_id);
    if (mapped.is_error()) {
      fdf::error("ftdi: ReadComplete malformed request buffer ({}); dropping", mapped);
    } else {
      item.mapped = *mapped;
      item.raw_status = completion.status().value_or(ZX_ERR_INTERNAL);
      const size_t transfer_size = completion.transfer_size().value_or(0);
      item.effective_status = item.raw_status;
      if (item.raw_status == ZX_OK) {
        if (transfer_size < kFtdiStatusSize) {
          item.effective_status = ZX_ERR_IO_INVALID;
        } else {
          zx::result<MappedInBuffer> mapped_data =
              MapAndInvalidateInBuffer(req, item.mapped, transfer_size);
          if (mapped_data.is_error()) {
            fdf::error(
                "ftdi: ReadComplete failed to map/invalidate IN buffer (transfer_size={}): {}",
                transfer_size, mapped_data);
            item.effective_status = mapped_data.status_value();
          } else {
            item.rx_buffer = *mapped_data;
          }
        }
      }
      item.req.emplace(std::move(req));
    }

    parsed.push_back(std::move(item));
  }

  uint8_t reply_buffer[kUsbBufSize];
  std::optional<ReadCompleter::Async> pending_read_completer;
  zx_status_t reply_status = ZX_OK;
  size_t reply_len = 0;
  std::vector<usb::FidlRequest> to_requeue;
  std::vector<usb::FidlRequest> to_return;
  std::vector<usb::FidlRequest> to_recover;
  bool need_cancel_in_for_stall = false;
  bool need_resync_cancel_in = false;
  to_requeue.reserve(parsed.size());

  {
    fbl::AutoLock lock(&mutex_);
    on_complete_cb = on_read_complete_for_testing_;
    for (auto& item : parsed) {
      bool expect_cancel_rearm = false;
      if (active_in_vmos_.Erase(item.vmo_id, &expect_cancel_rearm)) {
        // Tracked active read completed.
      } else if (resync_in_vmos_.Erase(item.vmo_id)) {
        expect_cancel_rearm = true;
        if (resync_min_expected_responses_ > 0) {
          --resync_min_expected_responses_;
        }
      } else {
        fdf::debug("ftdi: ignoring untracked bulk IN completion for vmo_id={}", item.vmo_id);
        continue;
      }
      if (!item.req.has_value()) {
        continue;
      }

      usb::FidlRequest req = std::move(*item.req);

      if (stopping_ || endpoints_unbound_) {
        to_return.push_back(std::move(req));
        continue;
      }

      if (item.raw_status == ZX_ERR_IO_NOT_PRESENT) {
        fdf::debug("ftdi: bulk IN remote closed");
        if (read_completer_) {
          ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
          pending_read_completer.swap(read_completer_);
          reply_status = ZX_ERR_IO_NOT_PRESENT;
          reply_len = 0;
        }
        to_return.push_back(std::move(req));
        continue;
      }

      const bool canceled_by_stop_endpoint =
          item.raw_status == ZX_ERR_CANCELED ||
          (item.raw_status == ZX_ERR_IO_INVALID &&
           (expect_cancel_rearm || BulkInIsStallRecoveringLocked()));
      if (canceled_by_stop_endpoint) {
        if ((expect_cancel_rearm || BulkInIsStallRecoveringLocked()) &&
            bulk_in_state_ != BulkInState::kHalted && PrepareInRequest(req, item.mapped).is_ok()) {
          to_requeue.push_back(std::move(req));
        } else {
          if (!expect_cancel_rearm && !BulkInIsStallRecoveringLocked() && read_completer_) {
            // Unexpected cancellation from the endpoint server: fail any pending read and park
            // the request instead of spinning in a re-queue loop.
            ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
            pending_read_completer.swap(read_completer_);
            reply_status = item.raw_status;
            reply_len = 0;
          }
          to_return.push_back(std::move(req));
        }
        continue;
      }

      const bool permanent_error = IsPermanentTransferError(item.effective_status);

      if (item.effective_status == ZX_OK) {
        const std::span<const uint8_t> payload = item.rx_buffer.data.subspan(kFtdiStatusSize);
        if (read_completer_) {
          ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
          ZX_ASSERT(payload.size() <= std::size(reply_buffer));
          if (!payload.empty()) {
            std::memcpy(reply_buffer, payload.data(), payload.size());
          }
          pending_read_completer.swap(read_completer_);
          reply_status = ZX_OK;
          reply_len = payload.size();
          if (bulk_in_state_ != BulkInState::kHalted &&
              PrepareInRequest(req, item.mapped).is_ok()) {
            to_requeue.push_back(std::move(req));
          } else {
            to_return.push_back(std::move(req));
          }
        } else {
          completed_reads_queue_.push_back(CompletedRead{
              .request = std::move(req),
              .mapped = item.mapped,
              .data_offset = item.rx_buffer.region_offset + kFtdiStatusSize,
              .data_size = payload.size(),
          });
          // Wake any blocked FtdiSerial::Read() under mutex_.
          sync_completion_signal(&serial_readable_);
        }
      } else {
        if (read_completer_) {
          ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
          pending_read_completer.swap(read_completer_);
          reply_status = item.effective_status;
          reply_len = 0;
        }
        if (permanent_error || bulk_in_state_ == BulkInState::kHalted ||
            PrepareInRequest(req, item.mapped).is_error()) {
          to_return.push_back(std::move(req));
        } else if (item.effective_status == ZX_ERR_IO_REFUSED) {
          // Coalesce bulk-IN stall recovery until all in-flight reads drain so ClearEndpointHalt()
          // and re-queueing happen once rather than spinning on a halted ring.
          if (bulk_in_state_ == BulkInState::kActive) {
            bulk_in_state_ = BulkInState::kStallDraining;
          }
          stalled_in_requests_.push_back(std::move(req));
        } else {
          to_requeue.push_back(std::move(req));
        }
      }
    }

    if (unidentified_malformed_count > 0 && !stopping_ && !endpoints_unbound_ &&
        bulk_in_state_ != BulkInState::kHalted &&
        (!active_in_vmos_.empty() || resync_min_expected_responses_ > 0)) {
      // Cancel and re-sync active bulk-IN requests so a lost/corrupted completion cannot leave a
      // ghost vmo_id in active_in_vmos_ or stall resync_min_expected_responses_.
      need_resync_cancel_in = !active_in_vmos_.empty();
      const size_t total_min = resync_min_expected_responses_ + active_in_vmos_.size();
      resync_min_expected_responses_ =
          total_min > unidentified_malformed_count ? total_min - unidentified_malformed_count : 0;
      if (!active_in_vmos_.empty()) {
        resync_in_vmos_.MergeFrom(active_in_vmos_);
        active_in_vmos_.clear();
      }
    }

    if (BulkInIsStallRecoveringLocked()) {
      MoveRequests(to_requeue, stalled_in_requests_);
      if (stopping_ || endpoints_unbound_) {
        bulk_in_state_ = BulkInState::kActive;
        MoveRequests(stalled_in_requests_, to_return);
      } else if (active_in_vmos_.empty() && resync_min_expected_responses_ == 0) {
        // Wait for ClearEndpointHalt() unless a resync CancelEndpoint() still needs to run first
        // to flush any remaining queued requests after an unidentified malformed completion.
        if (!need_resync_cancel_in) {
          bulk_in_state_ = BulkInState::kClearingHalt;
          stalled_in_requests_.swap(to_recover);
        } else if (bulk_in_state_ == BulkInState::kStallDraining) {
          bulk_in_state_ = BulkInState::kStallCancelSent;
        }
      } else if (bulk_in_state_ == BulkInState::kStallDraining) {
        bulk_in_state_ = BulkInState::kStallCancelSent;
        need_cancel_in_for_stall = !active_in_vmos_.empty() || resync_min_expected_responses_ > 0;
      }
    }
  }

  if (need_cancel_in_for_stall || need_resync_cancel_in) {
    const zx::result<> in_cancel = CancelEndpoint(bulk_in_ep_, "bulk IN", false);
    fbl::AutoLock lock(&mutex_);
    bool terminal_cancel_err = false;
    if (in_cancel.is_error()) {
      const zx_status_t err = in_cancel.status_value();
      terminal_cancel_err = IsTerminalStatus(err) || err == ZX_ERR_BAD_STATE;
      if (terminal_cancel_err) {
        bulk_in_state_ =
            (stopping_ || endpoints_unbound_) ? BulkInState::kActive : BulkInState::kHalted;
        active_in_vmos_.clear();
        resync_in_vmos_.clear();
        resync_min_expected_responses_ = 0;
        MoveRequests(stalled_in_requests_, to_return);
      } else if (need_cancel_in_for_stall) {
        fdf::warn(
            "ftdi: bulk IN CancelAll failed ({}) during stall recovery; "
            "waiting for in-flight reads to drain",
            in_cancel);
      } else {
        // Keep resync_in_vmos_ and the reduced resync_min_expected_responses_ so live reads
        // still drain without re-introducing a ghost vmo_id into active_in_vmos_.
        fdf::warn(
            "ftdi: bulk IN CancelAll failed ({}) during resync; "
            "waiting for in-flight reads to drain",
            in_cancel);
      }
    }
    if (!terminal_cancel_err && need_resync_cancel_in && BulkInIsStallRecoveringLocked() &&
        active_in_vmos_.empty() && resync_min_expected_responses_ == 0 && !stopping_ &&
        !endpoints_unbound_) {
      bulk_in_state_ = BulkInState::kClearingHalt;
      stalled_in_requests_.swap(to_recover);
    }
  }

  if (!to_recover.empty()) {
    bool should_reset = false;
    {
      fbl::AutoLock lock(&mutex_);
      should_reset = !stopping_ && !endpoints_unbound_;
    }
    const zx::result<> clear_result =
        should_reset ? ClearEndpointHalt(bulk_in_addr_) : zx::error(ZX_ERR_BAD_STATE);
    fbl::AutoLock lock(&mutex_);
    if (stopping_ || endpoints_unbound_) {
      bulk_in_state_ = BulkInState::kActive;
      MoveRequests(to_recover, to_return);
      MoveRequests(stalled_in_requests_, to_return);
    } else if (clear_result.is_ok()) {
      MoveRequests(to_recover, to_requeue);
      MoveRequests(stalled_in_requests_, to_requeue);
      if (to_requeue.empty()) {
        bulk_in_state_ = BulkInState::kActive;
      }
    } else {
      fdf::warn("ftdi: bulk IN ClearEndpointHalt failed ({}); parking {} request(s)", clear_result,
                to_recover.size());
      bulk_in_state_ = BulkInState::kHalted;
      MoveRequests(to_recover, to_return);
      MoveRequests(stalled_in_requests_, to_return);
    }
  }

  for (auto& req : to_return) {
    bulk_in_ep_.PutRequest(std::move(req));
  }

  if (!to_requeue.empty()) {
    VmoIdBatch queued_vmo_ids;
    {
      fbl::AutoLock lock(&mutex_);
      if (!stopping_ && !endpoints_unbound_ && bulk_in_state_ != BulkInState::kHalted) {
        if (bulk_in_state_ == BulkInState::kClearingHalt) {
          MoveRequests(stalled_in_requests_, to_requeue);
          bulk_in_state_ = BulkInState::kActive;
        }
        queued_vmo_ids = TrackBulkInLocked(to_requeue);
      }
    }
    if (!queued_vmo_ids.empty()) {
      if (fidl::OneWayStatus result = bulk_in_ep_.QueueRequests(std::move(to_requeue));
          !result.ok()) {
        fdf::error("ftdi: failed to re-queue bulk IN requests: {}", result.FormatDescription());
        fbl::AutoLock lock(&mutex_);
        UntrackBulkInLocked(queued_vmo_ids);
      }
    } else {
      for (auto& req : to_requeue) {
        bulk_in_ep_.PutRequest(std::move(req));
      }
    }
  }

  {
    fbl::AutoLock lock(&mutex_);
    const bool had_completer = pending_read_completer.has_value();
    FailStrandedReadsLocked(had_completer ? nullptr : &pending_read_completer);
    if (!had_completer && pending_read_completer) {
      reply_status = ZX_ERR_BAD_STATE;
      reply_len = 0;
    }
  }

  if (pending_read_completer) {
    fdf::Arena arena('FTDI');
    if (reply_status == ZX_OK) {
      pending_read_completer->buffer(arena).ReplySuccess(
          fidl::VectorView<uint8_t>::FromExternal(reply_buffer, reply_len));
    } else {
      pending_read_completer->buffer(arena).ReplyError(reply_status);
    }
  }
}

void FtdiDevice::WriteComplete(std::vector<fendpoint::Completion> completions) {
  std::function<void()> on_complete_cb;
  auto notify_test = fit::defer([&] {
    if (on_complete_cb) {
      on_complete_cb();
    }
  });

  struct ParsedOutCompletion {
    zx_status_t raw_status = ZX_OK;
    std::optional<usb::FidlRequest> req;
    usb::MappedVmo mapped;
    uint64_t vmo_id = 0;
  };

  std::vector<ParsedOutCompletion> parsed;
  parsed.reserve(completions.size());
  for (auto& completion : completions) {
    ParsedOutCompletion item{
        .raw_status = completion.status().value_or(ZX_ERR_INTERNAL),
    };
    auto& maybe_req = completion.request();
    if (!maybe_req.has_value()) {
      fdf::error("ftdi: WriteComplete missing request");
    } else {
      usb::FidlRequest req(std::move(*maybe_req));
      if (zx::result<ValidatedVmoBuffer> buf = ValidateAndMapSingleVmoBuffer(req, bulk_out_ep_);
          buf.is_error()) {
        fdf::error("ftdi: WriteComplete malformed request buffer ({}); dropping", buf);
      } else {
        item.req.emplace(std::move(req));
        item.mapped = buf->mapped;
        item.vmo_id = buf->vmo_id;
      }
    }
    parsed.push_back(std::move(item));
  }

  std::optional<WriteContext> completed_write;
  std::vector<usb::FidlRequest> to_queue;
  std::vector<uint64_t> to_queue_vmo_ids;
  std::vector<usb::FidlRequest> to_return;
  bool need_cancel_out = false;
  bool need_deferred_out_halt_clear = false;

  auto abort_pending_refills_locked = [&] __TA_REQUIRES(mutex_) {
    if (!to_queue.empty()) {
      MoveRequests(to_queue, to_return);
      if (write_context_) {
        for (uint64_t vmo_id : to_queue_vmo_ids) {
          write_context_->EraseInFlight(vmo_id);
        }
      }
      to_queue_vmo_ids.clear();
    }
  };

  {
    fbl::AutoLock lock(&mutex_);
    on_complete_cb = on_write_complete_for_testing_;
    for (auto& item : parsed) {
      const bool erased_stale = item.req.has_value() && stale_out_vmo_ids_.erase(item.vmo_id) > 0;
      if (erased_stale) {
        NormalizeStaleOutLocked();
      }
      const bool unowned_completion =
          item.req.has_value() &&
          (erased_stale || !write_context_ ||
           std::ranges::find(write_context_->in_flight_vmo_ids, item.vmo_id) ==
               write_context_->in_flight_vmo_ids.end());
      if (unowned_completion) {
        if (item.raw_status == ZX_ERR_IO_REFUSED) {
          if (write_context_) {
            write_context_->saw_io_refused = true;
          } else {
            pending_bulk_out_halt_clear_ = true;
          }
        }
        if (!HasPendingStaleOutLocked() && pending_bulk_out_halt_clear_ && !write_context_ &&
            !stopping_ && !endpoints_unbound_) {
          need_deferred_out_halt_clear = true;
        }
        if (!erased_stale && write_context_) {
          // Stale completion from an abandoned write: recycle without affecting the active write.
          fdf::debug("ftdi: ignoring stale bulk OUT completion for vmo_id={}", item.vmo_id);
        }
        to_return.push_back(std::move(*item.req));
        continue;
      }

      if (!write_context_) {
        if (!item.req.has_value() && !stale_out_vmo_ids_.empty()) {
          // An unrecoverable malformed completion from a previously abandoned write cannot match by
          // vmo_id, so count it toward draining stale_out_vmo_ids_.
          ++stale_out_malformed_count_;
          NormalizeStaleOutLocked();
          if (item.raw_status == ZX_ERR_IO_REFUSED) {
            pending_bulk_out_halt_clear_ = true;
          }
          if (!HasPendingStaleOutLocked() && pending_bulk_out_halt_clear_ && !stopping_ &&
              !endpoints_unbound_) {
            need_deferred_out_halt_clear = true;
          }
        }
        continue;
      }

      ZX_ASSERT(write_context_->pending_requests() > 0);
      ZX_DEBUG_ASSERT(!stopping_ && !endpoints_unbound_);

      const zx_status_t status = item.req.has_value() ? item.raw_status : ZX_ERR_INTERNAL;

      if (status != ZX_OK) {
        if (item.raw_status == ZX_ERR_IO_NOT_PRESENT) {
          fdf::debug("ftdi: bulk OUT remote closed");
        } else if (item.raw_status == ZX_ERR_IO_REFUSED) {
          write_context_->saw_io_refused = true;
        }
        abort_pending_refills_locked();
        if (item.req.has_value()) {
          write_context_->EraseInFlight(item.vmo_id);
          to_return.push_back(std::move(*item.req));
        } else {
          write_context_->malformed_completions++;
        }
        if (write_context_->status == ZX_OK) {
          write_context_->data = {};
          write_context_->status = status;
        }
        if (write_context_->pending_requests() > 0 && !write_context_->cancel_issued &&
            (!IsTerminalStatus(write_context_->status) ||
             write_context_->malformed_completions > 0)) {
          need_cancel_out = true;
        }
        if (write_context_->pending_requests() == 0) {
          need_cancel_out = false;
          FinishWriteContextLocked(completed_write);
        }
        continue;
      }

      ZX_ASSERT(item.req.has_value());
      if (!write_context_->data.empty()) {
        zx::result<cpp20::span<const uint8_t>> remaining =
            PrepareOutRequest(*item.req, item.mapped, write_context_->data);
        if (remaining.is_ok()) {
          write_context_->data = *remaining;
          to_queue.push_back(std::move(*item.req));
          to_queue_vmo_ids.push_back(item.vmo_id);
          continue;
        }
        abort_pending_refills_locked();
        if (write_context_->status == ZX_OK) {
          write_context_->data = {};
          write_context_->status = remaining.status_value();
          if (write_context_->pending_requests() > 1 && !write_context_->cancel_issued) {
            need_cancel_out = true;
          }
        }
      }

      write_context_->EraseInFlight(item.vmo_id);
      to_return.push_back(std::move(*item.req));
      if (write_context_->pending_requests() == 0) {
        need_cancel_out = false;
        FinishWriteContextLocked(completed_write);
      }
    }
  }

  for (auto& req : to_return) {
    bulk_out_ep_.PutRequest(std::move(req));
  }

  if (need_deferred_out_halt_clear) {
    bool should_reset = false;
    {
      fbl::AutoLock lock(&mutex_);
      should_reset = !stopping_ && !endpoints_unbound_ && pending_bulk_out_halt_clear_ &&
                     !HasPendingStaleOutLocked() && !bulk_out_halted_;
      if (should_reset) {
        pending_bulk_out_halt_clear_ = false;
      }
    }
    if (should_reset) {
      ClearBulkOutHalt();
    }
  }

  if (need_cancel_out) {
    {
      fbl::AutoLock lock(&mutex_);
      if (write_context_) {
        write_context_->cancel_issued = true;
      }
    }
    if (const zx::result<> cancel_result = CancelEndpoint(bulk_out_ep_, "bulk OUT", false);
        cancel_result.is_error()) {
      fbl::AutoLock lock(&mutex_);
      if (!completed_write && write_context_) {
        FinishWriteContextLocked(completed_write);
      }
    } else {
      fbl::AutoLock lock(&mutex_);
      if (!completed_write && write_context_ && write_context_->cancel_issued &&
          write_context_->malformed_completions >= write_context_->in_flight_vmo_ids.size()) {
        FinishWriteContextLocked(completed_write);
      }
    }
  } else {
    fbl::AutoLock lock(&mutex_);
    if (!completed_write && write_context_ && write_context_->cancel_issued &&
        write_context_->malformed_completions >= write_context_->in_flight_vmo_ids.size()) {
      // CancelEndpoint() has already canceled any requests still queued on the endpoint; complete
      // now so an unidentifiable malformed completion cannot wedge Write().
      FinishWriteContextLocked(completed_write);
    }
  }

  if (!to_queue.empty()) {
    bool should_queue = false;
    {
      fbl::AutoLock lock(&mutex_);
      should_queue = !stopping_ && !endpoints_unbound_;
    }
    if (should_queue) {
      if (fidl::OneWayStatus result = bulk_out_ep_.QueueRequests(std::move(to_queue));
          !result.ok()) {
        fdf::error("ftdi: failed to refill bulk OUT requests: {}", result.FormatDescription());
        fbl::AutoLock lock(&mutex_);
        HandleOutQueueFailureLocked(result.status(), to_queue_vmo_ids, completed_write);
      }
    } else {
      for (auto& req : to_queue) {
        bulk_out_ep_.PutRequest(std::move(req));
      }
      fbl::AutoLock lock(&mutex_);
      ZX_DEBUG_ASSERT(!write_context_.has_value());
    }
  }

  if (completed_write) {
    bool should_reset = false;
    {
      fbl::AutoLock lock(&mutex_);
      if ((completed_write->saw_io_refused || pending_bulk_out_halt_clear_) && !stopping_ &&
          !endpoints_unbound_ && !bulk_out_halted_) {
        if (!HasPendingStaleOutLocked()) {
          pending_bulk_out_halt_clear_ = false;
          should_reset = true;
        } else {
          pending_bulk_out_halt_clear_ = true;
        }
      }
    }
    if (should_reset) {
      ClearBulkOutHalt();
    }
    fdf::Arena arena('FTDI');
    completed_write->Complete(arena);
  }
}

void FtdiDevice::ClearBulkOutHalt() {
  if (const zx::result<> clear_result = ClearEndpointHalt(bulk_out_addr_);
      clear_result.is_error()) {
    fdf::warn("ftdi: failed to clear bulk OUT halt: {}", clear_result);
    fbl::AutoLock lock(&mutex_);
    if (!stopping_ && !endpoints_unbound_) {
      bulk_out_halted_ = true;
    }
  }
}

zx_status_t FtdiDevice::CalcDividers(uint32_t* baudrate, uint32_t clock, uint32_t divisor,
                                     uint16_t* integer_div, uint16_t* fraction_div) {
  static constexpr uint8_t kFractionLookup[8] = {0, 3, 2, 4, 1, 5, 6, 7};

  uint32_t base_clock = clock / divisor;

  // Integer dividers of 1 and 0 are special cases.
  // 0 = base_clock and 1 = 2/3 of base clock.
  if (*baudrate >= base_clock) {
    // Return with max baud rate achievable.
    *fraction_div = 0;
    *integer_div = 0;
    *baudrate = base_clock;
  } else if (*baudrate >= (base_clock * 2) / 3) {
    *integer_div = 1;
    *fraction_div = 0;
    *baudrate = (base_clock * 2) / 3;
  } else {
    // Create a 28.4 fractional integer.
    uint32_t ratio = (base_clock * 16) / *baudrate;

    // Round up if needed.
    ratio++;
    ratio = ratio & 0xfffffffe;

    *baudrate = (base_clock << 4) / ratio;
    *integer_div = static_cast<uint16_t>(ratio >> 4);
    *fraction_div = kFractionLookup[(ratio >> 1) & 0x07];
  }
  return ZX_OK;
}

void FtdiDevice::Write(fuchsia_hardware_serialimpl::wire::DeviceWriteRequest* request,
                       fdf::Arena& arena, WriteCompleter::Sync& completer) {
  zx_status_t status = ZX_OK;
  std::vector<usb::FidlRequest> to_queue;
  std::vector<uint64_t> queued_vmo_ids;
  std::vector<usb::FidlRequest> to_return;

  {
    fbl::AutoLock lock(&mutex_);

    if (stopping_) {
      status = ZX_ERR_CANCELED;
    } else if (endpoints_unbound_) {
      status = ZX_ERR_IO_NOT_PRESENT;
    } else if (bulk_out_halted_) {
      status = ZX_ERR_BAD_STATE;
    } else if (write_context_) {
      // Per the serialimpl protocol, ZX_ERR_ALREADY_BOUND should be returned if the client makes a
      // write request when one was already in progress.
      status = ZX_ERR_ALREADY_BOUND;
    } else if (pending_bulk_out_halt_clear_ && HasPendingStaleOutLocked()) {
      status = ZX_ERR_SHOULD_WAIT;
    } else if (request->data.size() > 0) {
      cpp20::span<const uint8_t> data = request->data.get();
      to_queue.reserve(kWriteReqCount);
      queued_vmo_ids.reserve(kWriteReqCount);
      while (!data.empty()) {
        std::optional<usb::FidlRequest> req = bulk_out_ep_.GetRequest();
        if (!req.has_value()) {
          break;
        }
        zx::result<PreparedOutRequest> prepared = PrepareOutRequest(*req, data);
        if (prepared.is_error()) {
          status = prepared.status_value();
          to_return.push_back(std::move(*req));
          MoveRequests(to_queue, to_return);
          queued_vmo_ids.clear();
          break;
        }
        data = prepared->remaining;
        queued_vmo_ids.push_back(prepared->vmo_id);
        to_queue.push_back(std::move(*req));
      }

      if (status == ZX_OK) {
        if (to_queue.empty()) {
          status = ZX_ERR_SHOULD_WAIT;
        } else {
          // Copy the remaining write data to the vector, resizing if necessary.
          write_buffer_.assign(data.begin(), data.end());
          write_context_.emplace(completer.ToAsync(), write_buffer_, queued_vmo_ids);
        }
      }
    }
  }

  for (auto& req : to_return) {
    bulk_out_ep_.PutRequest(std::move(req));
  }

  if (to_queue.empty()) {
    completer.buffer(arena).Reply(zx::make_result(status));
    return;
  }

  if (fidl::OneWayStatus result = bulk_out_ep_.QueueRequests(std::move(to_queue)); !result.ok()) {
    fdf::error("ftdi: failed to queue bulk OUT requests: {}", result.FormatDescription());
    std::optional<WriteContext> failed_write;
    {
      fbl::AutoLock lock(&mutex_);
      HandleOutQueueFailureLocked(result.status(), queued_vmo_ids, failed_write);
    }
    if (failed_write) {
      failed_write->Complete(arena);
    }
  }
}

size_t FtdiDevice::CopyFromCompletedRead(const CompletedRead& entry, size_t request_offset,
                                         cpp20::span<uint8_t> buffer) {
  ZX_ASSERT(entry.data_size >= request_offset);
  const size_t to_copy = std::min(entry.data_size - request_offset, buffer.size());
  if (to_copy > 0) {
    const auto* src = reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(entry.mapped.addr) +
                                                       entry.data_offset + request_offset);
    std::memcpy(buffer.data(), src, to_copy);
  }
  return to_copy;
}

size_t FtdiDevice::ReadAtMost(uint8_t* buffer, size_t len,
                              std::vector<usb::FidlRequest>& to_requeue,
                              std::vector<usb::FidlRequest>& to_return) {
  size_t bytes_copied = 0;
  size_t offset = read_offset_;

  while (bytes_copied < len) {
    if (completed_reads_queue_.empty()) {
      break;
    }

    CompletedRead entry = std::move(completed_reads_queue_.front());
    completed_reads_queue_.pop_front();

    const size_t to_copy =
        CopyFromCompletedRead(entry, offset, {&buffer[bytes_copied], len - bytes_copied});
    bytes_copied += to_copy;

    // If we aren't reading the whole request then put it back on the front of the queue and return.
    if ((to_copy + offset) < entry.data_size) {
      offset += to_copy;
      completed_reads_queue_.push_front(std::move(entry));
      break;
    }

    offset = 0;
    if (stopping_ || endpoints_unbound_ || bulk_in_state_ == BulkInState::kHalted ||
        PrepareInRequest(entry.request, entry.mapped).is_error()) {
      to_return.push_back(std::move(entry.request));
    } else if (BulkInIsStallRecoveringLocked()) {
      stalled_in_requests_.push_back(std::move(entry.request));
    } else {
      to_requeue.push_back(std::move(entry.request));
    }
  }

  read_offset_ = offset;
  return bytes_copied;
}

void FtdiDevice::Read(fdf::Arena& arena, ReadCompleter::Sync& completer) {
  // This was the maximum size for reads from the serial core driver at the time of our conversion
  // from Banjo to FIDL.
  uint8_t buffer[fuchsia_io::wire::kMaxBuf];
  size_t bytes_copied = 0;
  zx_status_t status = ZX_OK;
  std::vector<usb::FidlRequest> to_requeue;
  VmoIdBatch queued_vmo_ids;
  std::vector<usb::FidlRequest> to_return;
  bool deferred = false;

  {
    fbl::AutoLock lock(&mutex_);

    if (stopping_) {
      status = ZX_ERR_CANCELED;
    } else if (endpoints_unbound_) {
      status = ZX_ERR_IO_NOT_PRESENT;
    } else if (read_completer_) {
      // Per the serialimpl protocol, ZX_ERR_ALREADY_BOUND should be returned if the client makes a
      // read request when one was already in progress.
      status = ZX_ERR_ALREADY_BOUND;
    } else {
      bytes_copied = ReadAtMost(buffer, std::size(buffer), to_requeue, to_return);
      queued_vmo_ids = TrackBulkInLocked(to_requeue);
      if (bytes_copied == 0) {
        if (HasNoPendingReadsLocked()) {
          status = ZX_ERR_BAD_STATE;
        } else {
          // No data is available to read, respond to this request asynchronously.
          read_completer_.emplace(completer.ToAsync());
          deferred = true;
        }
      }
    }
  }

  for (auto& req : to_return) {
    bulk_in_ep_.PutRequest(std::move(req));
  }

  if (!to_requeue.empty()) {
    if (fidl::OneWayStatus result = bulk_in_ep_.QueueRequests(std::move(to_requeue));
        !result.ok()) {
      fdf::error("ftdi: failed to re-queue bulk IN requests in Read: {}",
                 result.FormatDescription());
      std::optional<ReadCompleter::Async> stranded_completer;
      {
        fbl::AutoLock lock(&mutex_);
        UntrackBulkInLocked(queued_vmo_ids);
        FailStrandedReadsLocked(deferred ? &stranded_completer : nullptr);
      }
      if (stranded_completer) {
        stranded_completer->buffer(arena).ReplyError(ZX_ERR_BAD_STATE);
        return;
      }
    }
  }

  if (deferred) {
    return;
  }

  if (status == ZX_OK) {
    completer.buffer(arena).ReplySuccess(
        fidl::VectorView<uint8_t>::FromExternal(buffer, bytes_copied));
  } else {
    completer.buffer(arena).ReplyError(status);
  }
}

zx_status_t FtdiDevice::SetBaudrate(uint32_t baudrate) {
  uint16_t whole, fraction, value, index;

  switch (ftditype_) {
    case kFtdiTypeR:
    case kFtdiType2232c:
    case kFtdiTypeBm:
      CalcDividers(&baudrate, kFtdiCClk, 16, &whole, &fraction);
      break;
    default:
      return ZX_ERR_INVALID_ARGS;
  }
  value = static_cast<uint16_t>((whole & 0x3fff) | (fraction << 14));
  ZX_DEBUG_ASSERT(port_index_ <= 255);
  index = static_cast<uint16_t>((fraction >> 2) | ((port_index_ & 0xFF) << 8));
  const zx::result<> result = ControlOut(kVendorDeviceOut, kFtdiSioSetBaudrate, value, index);
  if (result.is_ok()) {
    baudrate_ = baudrate;
  }
  return result.status_value();
}

zx_status_t FtdiDevice::Reset() {
  ZX_DEBUG_ASSERT(port_index_ <= 255);
  uint16_t index = static_cast<uint16_t>((port_index_ & 0xFF) << 8);
  return ControlOut(kVendorDeviceOut, kFtdiSioResetRequest, kFtdiSioReset, index).status_value();
}

zx_status_t FtdiDevice::SetBitMode(uint8_t line_mask, uint8_t mode) {
  uint16_t val = static_cast<uint16_t>(line_mask | (mode << 8));
  ZX_DEBUG_ASSERT(port_index_ <= 255);
  uint16_t index = static_cast<uint16_t>((port_index_ & 0xFF) << 8);
  const zx::result<> result = ControlOut(kVendorDeviceOut, kFtdiSioSetBitmode, val, index);
  if (result.is_error()) {
    fdf::error("FTDI set bitmode failed: {}", result);
  }
  return result.status_value();
}

void FtdiDevice::Config(fuchsia_hardware_serialimpl::wire::DeviceConfigRequest* request,
                        fdf::Arena& arena, ConfigCompleter::Sync& completer) {
  zx_status_t state_status = ZX_OK;
  {
    fbl::AutoLock lock(&mutex_);
    if (stopping_) {
      state_status = ZX_ERR_CANCELED;
    } else if (endpoints_unbound_) {
      state_status = ZX_ERR_IO_NOT_PRESENT;
    }
  }
  if (state_status != ZX_OK) {
    completer.buffer(arena).ReplyError(state_status);
    return;
  }
  if (request->baud_rate == 0) {
    completer.buffer(arena).ReplyError(ZX_ERR_INVALID_ARGS);
    return;
  }
  if (request->baud_rate != baudrate_) {
    completer.buffer(arena).Reply(zx::make_result(SetBaudrate(request->baud_rate)));
    return;
  }

  completer.buffer(arena).ReplySuccess();
}

void FtdiDevice::GetInfo(fdf::Arena& arena, GetInfoCompleter::Sync& completer) {
  fuchsia_hardware_serial::wire::SerialPortInfo info;
  {
    fbl::AutoLock lock(&mutex_);
    info = serial_port_info_;
  }
  completer.buffer(arena).ReplySuccess(info);
}

void FtdiDevice::Enable(fuchsia_hardware_serialimpl::wire::DeviceEnableRequest* request,
                        fdf::Arena& arena, EnableCompleter::Sync& completer) {
  completer.buffer(arena).ReplySuccess();
}

void FtdiDevice::CancelAll(fdf::Arena& arena, CancelAllCompleter::Sync& completer) {
  std::optional<ReadCompleter::Async> read_completer;
  bool has_pending_write = false;
  bool already_canceling_write = false;
  bool endpoints_dead = false;
  VmoIdBatch marked_rearms;

  {
    fbl::AutoLock lock(&mutex_);

    read_completer_.swap(read_completer);
    endpoints_dead = stopping_ || endpoints_unbound_;

    if (write_context_) {
      already_canceling_write = !write_context_->cancel_all_completers.empty();
      write_context_->data = {};
      if (write_context_->status == ZX_OK) {
        write_context_->status = ZX_ERR_CANCELED;
      }
      if (!endpoints_dead && !already_canceling_write) {
        write_context_->cancel_issued = true;
      }
      write_context_->cancel_all_completers.push_back(completer.ToAsync());
      has_pending_write = true;
    }

    if (!endpoints_dead && !already_canceling_write) {
      marked_rearms = active_in_vmos_.MarkExpectCancelRearm();
    }
  }

  if (read_completer) {
    read_completer->buffer(arena).ReplyError(ZX_ERR_CANCELED);
  }

  if (already_canceling_write) {
    return;
  }

  if (endpoints_dead) {
    ZX_DEBUG_ASSERT(!has_pending_write);
    completer.buffer(arena).Reply();
    return;
  }

  if (CancelEndpoint(bulk_in_ep_, "bulk IN", false).is_error()) {
    fbl::AutoLock lock(&mutex_);
    active_in_vmos_.ClearExpectCancelRearm(marked_rearms);
  }

  const zx::result<> out_cancel = CancelEndpoint(bulk_out_ep_, "bulk OUT", false);
  std::optional<WriteContext> aborted_write;
  bool need_halt_clear = false;
  {
    fbl::AutoLock lock(&mutex_);
    if (has_pending_write && write_context_ &&
        (out_cancel.is_error() ||
         write_context_->malformed_completions >= write_context_->in_flight_vmo_ids.size())) {
      FinishWriteContextLocked(aborted_write);
    }
    if (out_cancel.is_ok() && !stopping_ && !endpoints_unbound_ && !write_context_ &&
        !bulk_out_halted_ &&
        (pending_bulk_out_halt_clear_ || (aborted_write && aborted_write->saw_io_refused))) {
      if (!HasPendingStaleOutLocked()) {
        pending_bulk_out_halt_clear_ = false;
        need_halt_clear = true;
      } else {
        // Wait for WriteComplete() to drain queued OnCompletion events from CancelAll() before
        // clearing halt so pre-halt ZX_ERR_IO_REFUSED completions do not poison later writes.
        pending_bulk_out_halt_clear_ = true;
      }
    }
  }
  if (need_halt_clear) {
    ClearBulkOutHalt();
  }
  if (aborted_write) {
    aborted_write->Complete(arena);
    return;
  }
  if (has_pending_write) {
    return;
  }

  completer.buffer(arena).Reply();
}

void FtdiDevice::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_serialimpl::Device> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("Unknown method ordinal {}", metadata.method_ordinal);
}

void FtdiDevice::SetSerialReadHooksForTesting(fit::closure on_wait,
                                              fit::function<void(zx_status_t)> on_exit) {
  fbl::AutoLock lock(&mutex_);
  on_serial_read_wait_ = std::move(on_wait);
  on_serial_read_exit_ = std::move(on_exit);
}

zx_status_t FtdiDevice::Read(uint8_t* buf, size_t len) {
  size_t read_len = 0;
  uint8_t* buf_index = buf;
  zx_status_t status = ZX_OK;
  auto notify_exit = fit::defer([&] {
    fit::function<void(zx_status_t)> on_exit;
    {
      fbl::AutoLock lock(&mutex_);
      on_exit = std::exchange(on_serial_read_exit_, nullptr);
    }
    if (on_exit) {
      on_exit(status);
    }
  });

  while (read_len < len) {
    size_t actual = 0;
    std::vector<usb::FidlRequest> to_requeue;
    std::vector<usb::FidlRequest> to_return;
    fit::closure on_wait;

    size_t posted_requeues = 0;
    bool no_pending_reads = false;
    {
      fbl::AutoLock lock(&mutex_);
      if (stopping_) {
        status = ZX_ERR_CANCELED;
        break;
      }
      if (endpoints_unbound_) {
        status = ZX_ERR_IO_NOT_PRESENT;
        break;
      }
      actual = ReadAtMost(buf_index, len - read_len, to_requeue, to_return);
      posted_requeues = to_requeue.size();
      pending_in_requeues_ += posted_requeues;
      no_pending_reads = (actual == 0 && HasNoPendingReadsLocked());
      if (actual == 0 && !no_pending_reads) {
        if (completed_reads_queue_.empty()) {
          sync_completion_reset(&serial_readable_);
        }
        if (on_serial_read_wait_) {
          on_wait = std::exchange(on_serial_read_wait_, nullptr);
        }
      }
    }

    if (no_pending_reads) {
      for (auto& req : to_return) {
        bulk_in_ep_.PutRequest(std::move(req));
      }
      status = ZX_ERR_BAD_STATE;
      break;
    }

    if (posted_requeues > 0 || !to_return.empty()) {
      struct PendingBulkInBatch {
        std::vector<usb::FidlRequest> to_requeue;
        std::vector<usb::FidlRequest> to_return;
      };
      auto batch = std::make_shared<PendingBulkInBatch>(PendingBulkInBatch{
          .to_requeue = std::move(to_requeue),
          .to_return = std::move(to_return),
      });
      // Dispatch bulk-IN returns and re-queues onto driver_dispatcher() so QueueRequests() and
      // active_in_vmos_ updates are serialized with CancelAll().
      const zx_status_t post_status = async::PostTask(dispatcher(), [this, batch, posted_requeues] {
        for (auto& req : batch->to_return) {
          bulk_in_ep_.PutRequest(std::move(req));
        }
        if (batch->to_requeue.empty()) {
          return;
        }
        VmoIdBatch queued_vmo_ids;
        std::optional<ReadCompleter::Async> parked_completer;
        bool queue_requests = false;
        {
          fbl::AutoLock lock(&mutex_);
          pending_in_requeues_ = (pending_in_requeues_ > posted_requeues)
                                     ? (pending_in_requeues_ - posted_requeues)
                                     : 0;
          if (stopping_ || endpoints_unbound_) {
            queue_requests = false;
          } else if (bulk_in_state_ == BulkInState::kHalted) {
            FailStrandedReadsLocked(&parked_completer);
          } else if (BulkInIsStallRecoveringLocked()) {
            MoveRequests(batch->to_requeue, stalled_in_requests_);
            return;
          } else {
            queue_requests = true;
            queued_vmo_ids = TrackBulkInLocked(batch->to_requeue);
          }
        }
        if (!queue_requests) {
          for (auto& req : batch->to_requeue) {
            bulk_in_ep_.PutRequest(std::move(req));
          }
          if (parked_completer) {
            fdf::Arena arena('FTDI');
            parked_completer->buffer(arena).ReplyError(ZX_ERR_BAD_STATE);
          }
          return;
        }
        if (fidl::OneWayStatus result = bulk_in_ep_.QueueRequests(std::move(batch->to_requeue));
            !result.ok()) {
          fdf::error("ftdi: failed to re-queue bulk IN requests in FtdiSerial::Read: {}",
                     result.FormatDescription());
          std::optional<ReadCompleter::Async> stranded_completer;
          {
            fbl::AutoLock lock(&mutex_);
            UntrackBulkInLocked(queued_vmo_ids);
            FailStrandedReadsLocked(&stranded_completer);
          }
          if (stranded_completer) {
            fdf::Arena arena('FTDI');
            stranded_completer->buffer(arena).ReplyError(ZX_ERR_BAD_STATE);
          }
        }
      });
      if (post_status != ZX_OK) {
        fdf::debug("ftdi: failed to post bulk IN re-queue from FtdiSerial::Read: {}",
                   zx_status_get_string(post_status));
        bool failed_no_pending = false;
        std::optional<ReadCompleter::Async> stranded_completer;
        {
          fbl::AutoLock lock(&mutex_);
          pending_in_requeues_ = (pending_in_requeues_ > posted_requeues)
                                     ? (pending_in_requeues_ - posted_requeues)
                                     : 0;
          if (FailStrandedReadsLocked(&stranded_completer)) {
            failed_no_pending = (actual == 0);
          }
        }
        if (stranded_completer) {
          fdf::Arena arena('FTDI');
          stranded_completer->buffer(arena).ReplyError(ZX_ERR_BAD_STATE);
        }
        for (auto& req : batch->to_return) {
          bulk_in_ep_.PutRequest(std::move(req));
        }
        for (auto& req : batch->to_requeue) {
          bulk_in_ep_.PutRequest(std::move(req));
        }
        if (failed_no_pending) {
          status = ZX_ERR_BAD_STATE;
          break;
        }
      }
    }

    if (actual == 0) {
      if (on_wait) {
        on_wait();
      }
      status = sync_completion_wait_deadline(&serial_readable_,
                                             zx::deadline_after(kSerialReadWriteTimeout).get());
      if (status != ZX_OK) {
        break;
      }
    }

    read_len += actual;
    buf_index += actual;
  }

  return status;
}

zx_status_t FtdiDevice::Write(uint8_t* buf, size_t len) {
  fdf::Arena arena('FTDI');
  auto result =
      device_client_.buffer(arena)->Write(fidl::VectorView<uint8_t>::FromExternal(buf, len));
  if (!result.ok()) {
    return result.status();
  }
  if (result->is_error()) {
    return result->error_value();
  }
  return ZX_OK;
}

void FtdiDevice::ServeFtdiDevfs(fidl::ServerEnd<fuchsia_hardware_ftdi::Device> server_end) {
  ftdi_bindings_.AddBinding(dispatcher(), std::move(server_end), this, fidl::kIgnoreBindingClosure);
}

void FtdiDevice::CreateI2C(CreateI2CRequestView request, CreateI2CCompleter::Sync& completer) {
  {
    fbl::AutoLock lock(&mutex_);
    if (stopping_ || endpoints_unbound_) {
      return;
    }
  }
  // CreateI2C is one-shot; if Enable() or AddChild() fails asynchronously, ftdi_i2c_ stays parked
  // until Stop() shuts down i2c_dispatcher_.
  if (ftdi_i2c_) {
    fdf::error("FTDI: I2C child already created");
    return;
  }

  // Note: This driver has only been tested on one set of pins.
  if (request->layout.scl != 0 || request->layout.sda_out != 1 || request->layout.sda_in != 2) {
    fdf::error("FTDI: invalid I2C pin layout ({}, {}, {})", request->layout.scl,
               request->layout.sda_out, request->layout.sda_in);
    return;
  }

  // Set the chip to run in MPSSE mode.
  zx_status_t status = SetBitMode(0, 0);
  if (status != ZX_OK) {
    fdf::error("FTDI: setting bitmode 0 failed");
    return;
  }
  status = SetBitMode(0, 2);
  if (status != ZX_OK) {
    fdf::error("FTDI: setting bitmode 2 failed");
    return;
  }

  ftdi_mpsse::FtdiI2c::I2cLayout i2c_layout = {
      .scl = request->layout.scl,
      .sda_out = request->layout.sda_out,
      .sda_in = request->layout.sda_in,
  };
  std::vector<ftdi_mpsse::FtdiI2c::I2cDevice> i2c_devices = {
      {.address = request->device.address},
  };

  auto i2c = std::make_unique<ftdi_mpsse::FtdiI2c>(this, i2c_layout, std::move(i2c_devices));
  auto alive = alive_;
  zx::result<> start_result = i2c->Start(
      *outgoing(), dispatcher(),
      [this, alive](zx_status_t enable_status,
                    std::vector<fuchsia_driver_framework::Offer> offers) {
        if (!alive->load()) {
          return;
        }
        {
          fbl::AutoLock lock(&mutex_);
          if (stopping_ || endpoints_unbound_) {
            return;
          }
        }
        if (enable_status != ZX_OK) {
          fdf::error("FTDI: failed to enable I2C child: {}", zx_status_get_string(enable_status));
          return;
        }
        zx::result child = AddChild(kI2cChildName, {}, offers);
        if (child.is_error()) {
          fdf::error("FTDI: failed to add I2C child node: {}", child);
          return;
        }
        i2c_child_controller_ = std::move(*child);
      },
      [this] {
        // Post back onto the driver dispatcher so Endpoint CancelAll/Close stay serialized with
        // endpoint callbacks.
        if (async::PostTask(dispatcher(), [this] { FinishStop(); }) != ZX_OK) {
          FinishStop();
        }
      });
  if (start_result.is_error()) {
    fdf::error("FTDI: failed to start I2C child: {}", start_result);
    return;
  }

  ftdi_i2c_ = std::move(i2c);
}

zx::result<> FtdiDevice::Start(fdf::DriverContext context) {
  auto incoming = std::shared_ptr<fdf::Namespace>(context.take_incoming());
  zx::result usb_fidl = incoming->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("Failed to connect to USB FIDL service: {}", usb_fidl);
    return usb_fidl.take_error();
  }
  usb_client_ = std::move(*usb_fidl);

  // Find our endpoints.
  zx::result usb_interface_list =
      usb_descriptors::InterfaceList::Create(usb_client_.borrow(), /*skip_alt=*/true);
  if (usb_interface_list.is_error()) {
    fdf::error("Failed to create USB interface list: {}", usb_interface_list);
    return usb_interface_list.take_error();
  }

  uint8_t bulk_in_addr = 0;
  uint8_t bulk_out_addr = 0;

  for (auto& interface : *usb_interface_list) {
    if (interface.descriptor()->b_interface_number >= 4) {
      return zx::error(ZX_ERR_NOT_SUPPORTED);
    }
    uint8_t in_addr = 0;
    uint8_t out_addr = 0;
    for (auto ep_itr : interface.GetEndpointList()) {
      if (usb_ep_direction(ep_itr.descriptor()) == fdescriptor::EndpointDirection::kOut) {
        if (usb_ep_type(ep_itr.descriptor()) == fdescriptor::EndpointType::kBulk) {
          out_addr = ep_itr.descriptor()->b_endpoint_address;
        }
      } else {
        if (usb_ep_type(ep_itr.descriptor()) == fdescriptor::EndpointType::kBulk) {
          in_addr = ep_itr.descriptor()->b_endpoint_address;
        }
      }
    }
    if (in_addr && out_addr) {
      bulk_in_addr = in_addr;
      bulk_out_addr = out_addr;
      port_index_ = static_cast<uint16_t>(interface.descriptor()->b_interface_number + 1);
      break;
    }
  }

  if (!bulk_in_addr || !bulk_out_addr) {
    fdf::error("FTDI: could not find all endpoints");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  bulk_in_addr_ = bulk_in_addr;
  bulk_out_addr_ = bulk_out_addr;
  ftditype_ = kFtdiTypeR;

  zx_status_t status = Reset();
  if (status != ZX_OK) {
    fdf::error("FTDI reset failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  status = SetBaudrate(115200);
  if (status != ZX_OK) {
    fdf::error("FTDI: set baudrate failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  {
    fbl::AutoLock lock(&mutex_);
    serial_port_info_.serial_class = fuchsia_hardware_serial::Class::kGeneric;
  }

  bool bulk_in_initialized = false;
  bool bulk_out_initialized = false;
  bool serial_service_added = false;
  auto cleanup = fit::defer([&] {
    std::deque<CompletedRead> buffered_reads;
    {
      fbl::AutoLock lock(&mutex_);
      stopping_ = true;
      completed_reads_queue_.swap(buffered_reads);
    }
    bindings_.RemoveAll();
    ftdi_bindings_.CloseAll(ZX_ERR_CANCELED);
    if (serial_service_added) {
      [[maybe_unused]] zx::result<> res =
          outgoing()->RemoveService<fuchsia_hardware_serialimpl::Service>(kSerialChildName);
    }
    for (auto& entry : buffered_reads) {
      bulk_in_ep_.PutRequest(std::move(entry.request));
    }
    if (bulk_in_initialized) {
      static_cast<void>(CancelEndpoint(bulk_in_ep_, "bulk IN", /*expected_teardown=*/true));
      bulk_in_ep_.Close();
    }
    if (bulk_out_initialized) {
      static_cast<void>(CancelEndpoint(bulk_out_ep_, "bulk OUT", /*expected_teardown=*/true));
      bulk_out_ep_.Close();
    }
    fbl::AutoLock lock(&mutex_);
    ResetTransferStateLocked(/*clear_in_tracking=*/true);
  });

  auto init_ep = [this](usb::EndpointClient<FtdiDevice>& ep, uint8_t addr, const char* name,
                        size_t req_count, bool* initialized) -> zx::result<> {
    const zx_status_t ep_status = ep.Init(addr, usb_client_, dispatcher());
    if (ep_status != ZX_OK) {
      fdf::error("ftdi: failed to init {} endpoint (0x{:02x}): {}", name, addr,
                 zx_status_get_string(ep_status));
      return zx::error(ep_status);
    }
    *initialized = true;
    ep.SetOnUnbind([this, name](fidl::UnbindInfo info) { OnEndpointUnbind(name, info); });
    const size_t actual = ep.AddRequests(req_count, kUsbBufSize);
    if (actual != req_count) {
      fdf::error("ftdi: failed to allocate {} requests for {} endpoint (got {})", req_count, name,
                 actual);
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    return zx::ok();
  };

  if (zx::result<> result =
          init_ep(bulk_in_ep_, bulk_in_addr_, "bulk IN", kReadReqCount, &bulk_in_initialized);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result =
          init_ep(bulk_out_ep_, bulk_out_addr_, "bulk OUT", kWriteReqCount, &bulk_out_initialized);
      result.is_error()) {
    return result.take_error();
  }

  {
    auto [client, server] = fdf::Endpoints<fuchsia_hardware_serialimpl::Device>::Create();
    device_client_.Bind(std::move(client));
    bindings_.AddBinding(driver_dispatcher()->get(), std::move(server), this,
                         fidl::kIgnoreBindingClosure);
  }

  {
    fuchsia_hardware_serialimpl::Service::InstanceHandler handler({
        .device =
            bindings_.CreateHandler(this, driver_dispatcher()->get(), fidl::kIgnoreBindingClosure),
    });
    zx::result<> result = outgoing()->AddService<fuchsia_hardware_serialimpl::Service>(
        std::move(handler), kSerialChildName);
    if (result.is_error()) {
      fdf::error("AddService failed: {}", result);
      return result.take_error();
    }
    serial_service_added = true;
  }

  zx::result connector = ftdi_devfs_connector_.Bind(dispatcher());
  if (connector.is_error()) {
    fdf::error("Failed to bind devfs connector: {}", connector);
    return connector.take_error();
  }
  fuchsia_driver_framework::DevfsAddArgs devfs_args{{
      .connector = std::move(*connector),
  }};

  // Prepare and queue initial bulk-IN read requests before publishing the child node.
  std::vector<usb::FidlRequest> initial_reads;
  initial_reads.reserve(kReadReqCount);
  for (size_t i = 0; i < kReadReqCount; i++) {
    std::optional<usb::FidlRequest> req = bulk_in_ep_.GetRequest();
    if (!req.has_value()) {
      fdf::error("ftdi: failed to pop initial bulk IN request {}", i);
      for (auto& prepared : initial_reads) {
        bulk_in_ep_.PutRequest(std::move(prepared));
      }
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    if (zx::result<> prep_status = PrepareInRequest(*req, bulk_in_ep_); prep_status.is_error()) {
      bulk_in_ep_.PutRequest(std::move(*req));
      for (auto& prepared : initial_reads) {
        bulk_in_ep_.PutRequest(std::move(prepared));
      }
      return prep_status.take_error();
    }
    initial_reads.push_back(std::move(*req));
  }

  VmoIdBatch initial_vmo_ids;
  {
    fbl::AutoLock lock(&mutex_);
    initial_vmo_ids = TrackBulkInLocked(initial_reads);
  }
  if (fidl::OneWayStatus queue_status = bulk_in_ep_.QueueRequests(std::move(initial_reads));
      !queue_status.ok()) {
    fdf::error("ftdi: failed to queue initial bulk IN requests: {}",
               queue_status.FormatDescription());
    fbl::AutoLock lock(&mutex_);
    UntrackBulkInLocked(initial_vmo_ids);
    return zx::error(queue_status.status());
  }

  std::array<fuchsia_driver_framework::Offer, 1> offers{
      fdf::MakeOffer2<fuchsia_hardware_serialimpl::Service>(kSerialChildName),
  };
  zx::result child = AddChild(kSerialChildName, devfs_args, {}, offers);
  if (child.is_error()) {
    fdf::error("ftdi_uart: AddChild failed: {}", child);
    return child.take_error();
  }
  serial_child_controller_ = std::move(*child);

  cleanup.cancel();
  fdf::info("ftdi start successful");
  return zx::ok();
}

void FtdiDevice::Stop(fdf::StopCompleter completer) {
  std::optional<ReadCompleter::Async> read_completer;
  std::optional<WriteContext> write_context;
  bool has_i2c = false;

  alive_->store(false);

  {
    fbl::AutoLock lock(&mutex_);
    stopping_ = true;
    // Keep active_in_vmos_/resync_in_vmos_ intact until FinishStop closes endpoints so in-flight
    // bulk-IN completions during async I2C shutdown return cleanly via PutRequest.
    ResetTransferStateLocked(/*clear_in_tracking=*/false);
    read_completer_.swap(read_completer);
    write_context_.swap(write_context);
    stop_completer_.emplace(std::move(completer));
    has_i2c = (ftdi_i2c_ != nullptr);
  }

  {
    fdf::Arena arena('FTDI');
    if (read_completer) {
      read_completer->buffer(arena).ReplyError(ZX_ERR_CANCELED);
    }
    if (write_context) {
      write_context->status = ZX_ERR_CANCELED;
      write_context->Complete(arena);
    }
  }

  ftdi_bindings_.CloseAll(ZX_ERR_CANCELED);
  bindings_.RemoveAll();

  if (has_i2c) {
    // Shut down i2c_dispatcher_ first so no FtdiSerial::Read() can touch bulk_in_ep_ while
    // FinishStop() cancels and closes the endpoints.
    ftdi_i2c_->ShutdownAsync();
    return;
  }

  FinishStop();
}

}  // namespace ftdi_serial

FUCHSIA_DRIVER_EXPORT2(ftdi_serial::FtdiDevice);
