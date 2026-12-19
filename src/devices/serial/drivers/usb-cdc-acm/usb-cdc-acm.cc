// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-cdc-acm.h"

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <zircon/assert.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <cstring>
#include <span>

#include <usb/cdc.h>
#include <usb/descriptors.h>
#include <usb/interface-list.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;

namespace usb_cdc_acm_serial {

namespace {

struct usb_cdc_acm_line_coding_t {
  uint32_t dwDTERate;
  uint8_t bCharFormat;
  uint8_t bParityType;
  uint8_t bDataBits;
} __PACKED;

bool IsTerminalStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_PEER_CLOSED ||
         status == ZX_ERR_CANCELED;
}

bool IsPermanentTransferError(zx_status_t status) {
  return status == ZX_ERR_INVALID_ARGS || status == ZX_ERR_NOT_SUPPORTED ||
         status == ZX_ERR_BAD_STATE || status == ZX_ERR_INTERNAL;
}

zx::result<usb::MappedVmo> ValidateAndMapSingleVmoBuffer(const usb::FidlRequest& request,
                                                         usb::EndpointClient<UsbCdcAcmDevice>& ep) {
  const auto& data = request->data();
  if (!data.has_value() || data->size() != 1) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  const auto& vmo_id = data->at(0).vmo_id();
  if (!vmo_id.has_value()) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  return ep.GetMapped()(*vmo_id);
}

zx::result<std::span<const uint8_t>> MapAndInvalidateInBuffer(const usb::FidlRequest& request,
                                                              usb::MappedVmo mapped,
                                                              size_t transfer_size) {
  const auto& data_regions = request->data();
  if (!data_regions.has_value() || data_regions->size() != 1) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  const size_t reg_offset = data_regions->at(0).offset().value_or(0);
  if (transfer_size > kUsbBufferSize || reg_offset > mapped.size ||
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
  return zx::ok(std::span<const uint8_t>(ptr, transfer_size));
}

}  // namespace

zx::result<> UsbCdcAcmDevice::PrepareInRequest(usb::FidlRequest& request, usb::MappedVmo mapped) {
  auto& data_regions = request->data();
  if (!data_regions.has_value() || data_regions->size() != 1) {
    fdf::error("usb-cdc-acm: invalid IN request buffer geometry");
    return zx::error(ZX_ERR_INTERNAL);
  }
  if (mapped.size < kUsbBufferSize) {
    fdf::error("usb-cdc-acm: IN request buffer size {} < {}", mapped.size, kUsbBufferSize);
    return zx::error(ZX_ERR_INTERNAL);
  }
  data_regions->at(0).offset(0).size(kUsbBufferSize);
  const zx_status_t status = zx_cache_flush(reinterpret_cast<void*>(mapped.addr), kUsbBufferSize,
                                            ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  if (status != ZX_OK) {
    fdf::error("usb-cdc-acm: IN request cache flush/invalidate failed: {}",
               zx_status_get_string(status));
    return zx::error(status);
  }
  return zx::ok();
}

zx::result<> UsbCdcAcmDevice::PrepareInRequest(usb::FidlRequest& request,
                                               usb::EndpointClient<UsbCdcAcmDevice>& ep) {
  zx::result<usb::MappedVmo> mapped = ValidateAndMapSingleVmoBuffer(request, ep);
  if (mapped.is_error()) {
    fdf::error("usb-cdc-acm: IN request failed to resolve VMO mapping: {}", mapped);
    return mapped.take_error();
  }
  return PrepareInRequest(request, *mapped);
}

zx::result<cpp20::span<const uint8_t>> UsbCdcAcmDevice::PrepareOutRequest(
    usb::FidlRequest& request, usb::MappedVmo mapped, cpp20::span<const uint8_t> data) {
  auto& data_regions = request->data();
  if (!data_regions.has_value() || data_regions->size() != 1) {
    fdf::error("usb-cdc-acm: invalid OUT request buffer geometry");
    return zx::error(ZX_ERR_INTERNAL);
  }
  const size_t max_len = std::min<size_t>(kUsbBufferSize, mapped.size);
  if (max_len == 0) {
    fdf::error("usb-cdc-acm: OUT request has zero-sized mapped VMO");
    return zx::error(ZX_ERR_INTERNAL);
  }
  const size_t to_copy = std::min(data.size(), max_len);
  auto* dst = reinterpret_cast<uint8_t*>(static_cast<uintptr_t>(mapped.addr));
  if (to_copy > 0) {
    std::memcpy(dst, data.data(), to_copy);
    const zx_status_t flush_status = zx_cache_flush(dst, to_copy, ZX_CACHE_FLUSH_DATA);
    if (flush_status != ZX_OK) {
      fdf::error("usb-cdc-acm: OUT request cache flush failed: {}",
                 zx_status_get_string(flush_status));
      return zx::error(flush_status);
    }
  }
  data_regions->at(0).offset(0).size(to_copy);
  return zx::ok(data.subspan(to_copy));
}

zx::result<cpp20::span<const uint8_t>> UsbCdcAcmDevice::PrepareOutRequest(
    usb::FidlRequest& request, cpp20::span<const uint8_t> data) {
  zx::result<usb::MappedVmo> mapped = ValidateAndMapSingleVmoBuffer(request, bulk_out_ep_);
  if (mapped.is_error()) {
    fdf::error("usb-cdc-acm: OUT request failed to resolve VMO mapping: {}", mapped);
    return mapped.take_error();
  }
  return PrepareOutRequest(request, *mapped, data);
}

zx_status_t UsbCdcAcmDevice::CancelEndpoint(usb::EndpointClient<UsbCdcAcmDevice>& ep,
                                            const char* name, bool expected_teardown) {
  if (!ep.client().is_valid()) {
    return ZX_ERR_BAD_STATE;
  }
  fidl::WireResult result = ep.client().wire_sync()->CancelAll();
  if (!result.ok()) {
    if (expected_teardown &&
        (result.status() == ZX_ERR_PEER_CLOSED || result.status() == ZX_ERR_CANCELED)) {
      fdf::debug("usb-cdc-acm: {} endpoint already closed during Stop: {}", name,
                 result.FormatDescription());
    } else {
      fdf::warn("usb-cdc-acm: CancelAll failed on {} endpoint: {}", name,
                result.FormatDescription());
    }
    return result.status();
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    if (expected_teardown && IsTerminalStatus(err)) {
      fdf::debug("usb-cdc-acm: {} endpoint already absent during Stop: {}", name,
                 zx_status_get_string(err));
    } else {
      fdf::warn("usb-cdc-acm: CancelAll returned error on {} endpoint: {}", name,
                zx_status_get_string(err));
    }
    return err;
  }
  return ZX_OK;
}

UsbCdcAcmDevice::DrainedBulkInState UsbCdcAcmDevice::DrainBulkInStateLocked() {
  bulk_in_stall_pending_ = false;
  bulk_in_stall_cancel_sent_ = false;
  pending_cancel_rearms_ = 0;
  in_flight_reads_ = 0;
  active_in_vmo_ids_.clear();
  read_offset_ = 0;
  DrainedBulkInState drained;
  completed_reads_queue_.swap(drained.buffered_reads);
  stalled_in_requests_.swap(drained.stalled_reads);
  return drained;
}

void UsbCdcAcmDevice::ReturnBulkInState(DrainedBulkInState drained) {
  for (auto& entry : drained.buffered_reads) {
    bulk_in_ep_.PutRequest(std::move(entry.request));
  }
  for (auto& req : drained.stalled_reads) {
    bulk_in_ep_.PutRequest(std::move(req));
  }
}

void UsbCdcAcmDevice::ShutdownEndpoint(usb::EndpointClient<UsbCdcAcmDevice>& ep, const char* name) {
  static_cast<void>(CancelEndpoint(ep, name, /*expected_teardown=*/true));
  ep.Close();
}

bool UsbCdcAcmDevice::FinishStaleOutDrainIfCompleteLocked() {
  if (stale_out_vmo_ids_.size() > stale_unrecoverable_out_vmo_count_) {
    return false;
  }
  // Any remaining entries came from malformed completions whose VMO IDs can never complete.
  stale_out_vmo_ids_.clear();
  stale_unrecoverable_out_vmo_count_ = 0;
  stale_out_drain_pending_ = false;
  return true;
}

void UsbCdcAcmDevice::FinishWriteContextLocked(std::optional<WriteContext>& out_completed,
                                               bool wait_for_stale_drain) {
  write_context_.swap(out_completed);
  if (!out_completed) {
    return;
  }
  stale_out_vmo_ids_.merge(out_completed->active_vmo_ids);
  stale_unrecoverable_out_vmo_count_ += out_completed->unrecoverable_vmo_count;
  if (!FinishStaleOutDrainIfCompleteLocked()) {
    if (out_completed->saw_io_refused) {
      pending_bulk_out_halt_clear_ = true;
    }
    if (wait_for_stale_drain) {
      stale_out_drain_pending_ = true;
    }
  }
}

void UsbCdcAcmDevice::OnEndpointUnbind(const char* name, fidl::UnbindInfo info) {
  std::optional<ReadCompleter::Async> read_completer;
  std::optional<WriteContext> write_context;
  DrainedBulkInState drained;

  {
    fbl::AutoLock lock(&lock_);
    if (stopping_) {
      fdf::debug("usb-cdc-acm: {} endpoint unbound during Stop: {}", name,
                 info.FormatDescription());
      return;
    }
    fdf::warn("usb-cdc-acm: {} endpoint unbound unexpectedly: {}", name, info.FormatDescription());
    endpoints_unbound_ = true;
    pending_bulk_out_halt_clear_ = false;
    stale_out_drain_pending_ = false;
    drained = DrainBulkInStateLocked();
    read_completer_.swap(read_completer);
    write_context_.swap(write_context);
    stale_out_vmo_ids_.clear();
    stale_unrecoverable_out_vmo_count_ = 0;
  }

  ReturnBulkInState(std::move(drained));

  fdf::Arena arena('CACM');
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

void UsbCdcAcmDevice::Stop(fdf::StopCompleter completer) {
  std::optional<ReadCompleter::Async> read_completer;
  std::optional<WriteContext> write_context;
  DrainedBulkInState drained;

  {
    fbl::AutoLock lock(&lock_);
    stopping_ = true;
    pending_bulk_out_halt_clear_ = false;
    stale_out_drain_pending_ = false;
    drained = DrainBulkInStateLocked();
    read_completer_.swap(read_completer);
    write_context_.swap(write_context);
    stale_out_vmo_ids_.clear();
    stale_unrecoverable_out_vmo_count_ = 0;
  }

  ReturnBulkInState(std::move(drained));

  ShutdownEndpoint(bulk_in_ep_, "bulk IN");
  ShutdownEndpoint(bulk_out_ep_, "bulk OUT");

  fdf::Arena arena('CACM');
  if (read_completer) {
    read_completer->buffer(arena).ReplyError(ZX_ERR_CANCELED);
  }
  if (write_context) {
    write_context->status = ZX_ERR_CANCELED;
    write_context->Complete(arena);
  }

  completer(zx::ok());
}

void UsbCdcAcmDevice::GetInfo(fdf::Arena& arena, GetInfoCompleter::Sync& completer) {
  fuchsia_hardware_serial::wire::SerialPortInfo info;
  {
    fbl::AutoLock lock(&lock_);
    info = serial_port_info_;
  }
  completer.buffer(arena).ReplySuccess(info);
}

void UsbCdcAcmDevice::Config(fuchsia_hardware_serialimpl::wire::DeviceConfigRequest* request,
                             fdf::Arena& arena, ConfigCompleter::Sync& completer) {
  zx_status_t status = ZX_OK;
  if (baud_rate_ != request->baud_rate || request->flags != config_flags_) {
    status = ConfigureDevice(request->baud_rate, request->flags);
  }
  completer.buffer(arena).Reply(zx::make_result(status));
}

void UsbCdcAcmDevice::Enable(fuchsia_hardware_serialimpl::wire::DeviceEnableRequest* request,
                             fdf::Arena& arena, EnableCompleter::Sync& completer) {
  completer.buffer(arena).ReplySuccess();
}

size_t UsbCdcAcmDevice::CopyFromCompletedRead(const CompletedRead& entry, size_t request_offset,
                                              cpp20::span<uint8_t> buffer) {
  ZX_ASSERT(entry.transfer_size >= request_offset);
  const size_t to_copy = std::min(entry.transfer_size - request_offset, buffer.size());
  if (to_copy > 0) {
    const auto* src = reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(entry.mapped.addr) +
                                                       entry.region_offset + request_offset);
    std::memcpy(buffer.data(), src, to_copy);
  }
  return to_copy;
}

void UsbCdcAcmDevice::Read(fdf::Arena& arena, ReadCompleter::Sync& completer) {
  // This was the maximum size for reads from the serial core driver at the time of our conversion
  // from Banjo to FIDL.
  uint8_t buffer[fuchsia_io::wire::kMaxBuf];
  size_t bytes_copied = 0;
  zx_status_t status = ZX_OK;
  bool parked_read = false;
  std::vector<usb::FidlRequest> to_requeue;
  InVmoIdSet requeue_vmo_ids;
  std::vector<usb::FidlRequest> to_return;

  {
    fbl::AutoLock lock(&lock_);

    if (stopping_) {
      status = ZX_ERR_CANCELED;
    } else if (endpoints_unbound_) {
      status = ZX_ERR_IO_NOT_PRESENT;
    } else if (read_completer_) {
      // Per the serialimpl protocol, ZX_ERR_ALREADY_BOUND should be returned if the client makes a
      // read request when one was already in progress.
      status = ZX_ERR_ALREADY_BOUND;
    } else {
      size_t offset = read_offset_;
      while (bytes_copied < std::size(buffer) && !completed_reads_queue_.empty()) {
        CompletedRead entry = std::move(completed_reads_queue_.front());
        completed_reads_queue_.pop_front();

        const size_t to_copy = CopyFromCompletedRead(
            entry, offset, {&buffer[bytes_copied], std::size(buffer) - bytes_copied});
        bytes_copied += to_copy;

        // If we aren't reading the whole request, put it back on the front of the completed queue
        // and mark the offset into it for the next read.
        if ((to_copy + offset) < entry.transfer_size) {
          offset += to_copy;
          completed_reads_queue_.push_front(std::move(entry));
          break;
        }

        offset = 0;
        if (PrepareInRequest(entry.request, entry.mapped).is_ok()) {
          if (bulk_in_stall_pending_) {
            stalled_in_requests_.push_back(std::move(entry.request));
          } else {
            if (const auto& vmo_id = entry.request->data()->at(0).vmo_id(); vmo_id.has_value()) {
              requeue_vmo_ids.insert(*vmo_id);
              active_in_vmo_ids_.insert(*vmo_id);
            }
            to_requeue.push_back(std::move(entry.request));
          }
        } else {
          to_return.push_back(std::move(entry.request));
        }
      }

      // Store the offset into the current request for the next read.
      read_offset_ = offset;
      in_flight_reads_ += to_requeue.size();

      if (bytes_copied == 0) {
        if (in_flight_reads_ == 0 && !bulk_in_stall_pending_) {
          status = ZX_ERR_BAD_STATE;
        } else {
          read_completer_.emplace(completer.ToAsync());
          parked_read = true;
        }
      }
    }
  }

  for (auto& req : to_return) {
    bulk_in_ep_.PutRequest(std::move(req));
  }

  if (!to_requeue.empty()) {
    const size_t queued_count = to_requeue.size();
    if (fidl::OneWayStatus result = bulk_in_ep_.QueueRequests(std::move(to_requeue));
        !result.ok()) {
      fdf::error("usb-cdc-acm: failed to re-queue bulk IN requests in Read: {}",
                 result.FormatDescription());
      std::optional<ReadCompleter::Async> stranded_completer;
      {
        fbl::AutoLock lock(&lock_);
        for (uint64_t id : requeue_vmo_ids) {
          active_in_vmo_ids_.erase(id);
        }
        in_flight_reads_ =
            (in_flight_reads_ > queued_count) ? (in_flight_reads_ - queued_count) : 0;
        if (parked_read && read_completer_ && !stopping_ && !endpoints_unbound_ &&
            in_flight_reads_ == 0 && !bulk_in_stall_pending_) {
          stranded_completer.swap(read_completer_);
        }
      }
      if (stranded_completer) {
        stranded_completer->buffer(arena).ReplyError(ZX_ERR_BAD_STATE);
        return;
      }
    }
  }

  if (parked_read) {
    return;
  }

  if (status == ZX_OK) {
    completer.buffer(arena).ReplySuccess(
        fidl::VectorView<uint8_t>::FromExternal(buffer, bytes_copied));
  } else {
    completer.buffer(arena).ReplyError(status);
  }
}

void UsbCdcAcmDevice::Write(fuchsia_hardware_serialimpl::wire::DeviceWriteRequest* request,
                            fdf::Arena& arena, WriteCompleter::Sync& completer) {
  zx_status_t status = ZX_OK;
  std::vector<usb::FidlRequest> to_queue;
  std::vector<usb::FidlRequest> to_return;
  OutVmoIdSet queued_vmo_ids;
  size_t queued_count = 0;

  {
    fbl::AutoLock lock(&lock_);

    if (stopping_) {
      status = ZX_ERR_CANCELED;
    } else if (endpoints_unbound_) {
      status = ZX_ERR_IO_NOT_PRESENT;
    } else if (write_context_) {
      // Per the serialimpl protocol, ZX_ERR_ALREADY_BOUND should be returned if the client makes a
      // write request when one was already in progress.
      status = ZX_ERR_ALREADY_BOUND;
    } else if (pending_bulk_out_halt_clear_ || stale_out_drain_pending_) {
      status = ZX_ERR_SHOULD_WAIT;
    } else if (request->data.size() > 0) {
      cpp20::span<const uint8_t> data = request->data.get();
      while (!data.empty()) {
        std::optional<usb::FidlRequest> req = bulk_out_ep_.GetRequest();
        if (!req.has_value()) {
          break;
        }
        zx::result<cpp20::span<const uint8_t>> remaining = PrepareOutRequest(*req, data);
        if (remaining.is_error()) {
          status = remaining.status_value();
          to_return.push_back(std::move(*req));
          for (auto& prepared : to_queue) {
            to_return.push_back(std::move(prepared));
          }
          to_queue.clear();
          queued_vmo_ids.clear();
          break;
        }
        data = *remaining;
        queued_vmo_ids.insert(*(*req)->data()->at(0).vmo_id());
        to_queue.push_back(std::move(*req));
      }

      if (status == ZX_OK) {
        if (to_queue.empty()) {
          status = ZX_ERR_SHOULD_WAIT;
        } else {
          // Copy the remaining write data to the vector, resizing if necessary.
          write_buffer_.assign(data.begin(), data.end());
          queued_count = to_queue.size();
          write_context_.emplace(completer.ToAsync(), write_buffer_, queued_count);
          write_context_->active_vmo_ids = queued_vmo_ids;
        }
      }
    }
  }

  for (auto& req : to_return) {
    bulk_out_ep_.PutRequest(std::move(req));
  }

  if (queued_count == 0) {
    completer.buffer(arena).Reply(zx::make_result(status));
    return;
  }

  if (fidl::OneWayStatus result = bulk_out_ep_.QueueRequests(std::move(to_queue)); !result.ok()) {
    fdf::error("usb-cdc-acm: failed to queue bulk OUT requests: {}", result.FormatDescription());
    std::optional<WriteContext> failed_write;
    {
      fbl::AutoLock lock(&lock_);
      if (write_context_) {
        write_context_->data = {};
        if (write_context_->status == ZX_OK) {
          write_context_->status = result.status();
        }
        for (uint64_t vmo_id : queued_vmo_ids) {
          write_context_->active_vmo_ids.erase(vmo_id);
        }
        write_context_->pending_requests = (write_context_->pending_requests > queued_count)
                                               ? (write_context_->pending_requests - queued_count)
                                               : 0;
        if (write_context_->pending_requests == 0) {
          write_context_.swap(failed_write);
        }
      }
    }
    if (failed_write) {
      failed_write->Complete(arena);
    }
  }
}

void UsbCdcAcmDevice::CancelAll(fdf::Arena& arena, CancelAllCompleter::Sync& completer) {
  std::optional<ReadCompleter::Async> read_completer;
  bool has_pending_write = false;
  bool already_canceling_write = false;
  bool endpoints_dead = false;
  size_t added_cancel_rearms = 0;

  {
    fbl::AutoLock lock(&lock_);

    read_completer_.swap(read_completer);
    endpoints_dead = stopping_ || endpoints_unbound_;

    if (write_context_) {
      already_canceling_write = !write_context_->cancel_all_completers.empty();
      write_context_->data = {};
      if (write_context_->status == ZX_OK) {
        write_context_->status = ZX_ERR_CANCELED;
      }
      write_context_->cancel_all_completers.push_back(completer.ToAsync());
      has_pending_write = true;
    }

    if (!endpoints_dead && !already_canceling_write && in_flight_reads_ > pending_cancel_rearms_) {
      added_cancel_rearms = in_flight_reads_ - pending_cancel_rearms_;
      pending_cancel_rearms_ = in_flight_reads_;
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

  if (CancelEndpoint(bulk_in_ep_, "bulk IN", false) != ZX_OK) {
    fbl::AutoLock lock(&lock_);
    pending_cancel_rearms_ -= std::min(pending_cancel_rearms_, added_cancel_rearms);
  }

  const zx_status_t out_cancel = CancelEndpoint(bulk_out_ep_, "bulk OUT", false);
  if (out_cancel != ZX_OK && has_pending_write) {
    std::optional<WriteContext> aborted_write;
    {
      fbl::AutoLock lock(&lock_);
      FinishWriteContextLocked(
          aborted_write,
          /*wait_for_stale_drain=*/!IsTerminalStatus(out_cancel) && out_cancel != ZX_ERR_BAD_STATE);
    }
    if (aborted_write) {
      aborted_write->Complete(arena);
    }
    return;
  }

  if (!has_pending_write) {
    completer.buffer(arena).Reply();
  }
}

void UsbCdcAcmDevice::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_serialimpl::Device> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("Unknown method ordinal {}", metadata.method_ordinal);
}

void UsbCdcAcmDevice::ReadComplete(std::vector<fendpoint::Completion> completions) {
  uint8_t reply_buffer[kUsbBufferSize];
  std::optional<ReadCompleter::Async> pending_read_completer;
  zx_status_t reply_status = ZX_OK;
  size_t reply_len = 0;
  std::vector<usb::FidlRequest> to_requeue;
  std::vector<usb::FidlRequest> to_return;
  to_requeue.reserve(completions.size());

  struct DecodedInCompletion {
    bool has_request = false;
    std::optional<usb::FidlRequest> req;
    std::optional<uint64_t> vmo_id;
    usb::MappedVmo mapped{};
    zx_status_t status = ZX_ERR_INTERNAL;
    size_t transfer_size = 0;
  };
  std::vector<DecodedInCompletion> decoded;
  decoded.reserve(completions.size());

  for (auto& completion : completions) {
    DecodedInCompletion item;
    if (!completion.request().has_value()) {
      fdf::error("usb-cdc-acm: ReadComplete missing request");
      decoded.push_back(std::move(item));
      continue;
    }

    item.has_request = true;
    usb::FidlRequest req(std::move(*completion.request()));
    if (const auto& data = req->data(); data.has_value() && !data->empty()) {
      item.vmo_id = data->at(0).vmo_id();
    }
    zx::result<usb::MappedVmo> mapped = ValidateAndMapSingleVmoBuffer(req, bulk_in_ep_);
    if (mapped.is_error()) {
      fdf::error("usb-cdc-acm: ReadComplete malformed request buffer ({}); dropping", mapped);
      decoded.push_back(std::move(item));
      continue;
    }

    item.req.emplace(std::move(req));
    item.mapped = *mapped;
    item.status = completion.status().value_or(ZX_ERR_INTERNAL);
    item.transfer_size = completion.transfer_size().value_or(0);
    decoded.push_back(std::move(item));
  }

  // Coalesce bulk IN stall recovery until every in-flight request from the stalled generation
  // has drained so ClearEndpointHalt() and re-queueing happen once instead of resetting the data
  // toggle mid-transfer on trailing stall completions.
  bool need_cancel_in_for_stall = false;
  std::vector<usb::FidlRequest> to_recover;
  {
    fbl::AutoLock lock(&lock_);
    for (auto& item : decoded) {
      if (!item.has_request) {
        continue;
      }

      if (stopping_ || endpoints_unbound_) {
        if (in_flight_reads_ > 0) {
          in_flight_reads_--;
        }
        if (pending_cancel_rearms_ > 0) {
          pending_cancel_rearms_--;
        }
        if (item.req.has_value()) {
          to_return.push_back(std::move(*item.req));
        }
        continue;
      }

      if (item.req.has_value()) {
        if (!item.vmo_id.has_value() || !active_in_vmo_ids_.erase(*item.vmo_id)) {
          fdf::warn("usb-cdc-acm: ReadComplete dropping untracked VMO completion");
          continue;
        }
      } else if (item.vmo_id.has_value()) {
        active_in_vmo_ids_.erase(*item.vmo_id);
      }

      if (in_flight_reads_ > 0) {
        in_flight_reads_--;
      }
      const bool from_cancel_all = pending_cancel_rearms_ > 0;
      if (from_cancel_all) {
        pending_cancel_rearms_--;
      }

      if (!item.req.has_value()) {
        continue;
      }

      usb::FidlRequest req(std::move(*item.req));

      if (item.status == ZX_ERR_IO_NOT_PRESENT) {
        fdf::debug("usb-cdc-acm: bulk IN remote closed");
        if (read_completer_) {
          ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
          pending_read_completer.swap(read_completer_);
          reply_status = ZX_ERR_IO_NOT_PRESENT;
          reply_len = 0;
        }
        to_return.push_back(std::move(req));
        continue;
      }

      if (item.status == ZX_ERR_CANCELED) {
        if (from_cancel_all || bulk_in_stall_pending_) {
          // Expected cancellation from serialimpl::Device::CancelAll() or bulk IN stall draining:
          // do not disturb any newly queued Read(), and hold/re-arm bulk IN for future reads.
          if (PrepareInRequest(req, item.mapped).is_ok()) {
            to_requeue.push_back(std::move(req));
          } else {
            to_return.push_back(std::move(req));
          }
        } else {
          // Unexpected cancellation from the endpoint server: fail any pending read and park the
          // request instead of spinning in a re-queue loop.
          if (read_completer_) {
            ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
            pending_read_completer.swap(read_completer_);
            reply_status = ZX_ERR_CANCELED;
            reply_len = 0;
          }
          to_return.push_back(std::move(req));
        }
        continue;
      }

      zx::result<std::span<const uint8_t>> rx_data =
          (item.status == ZX_OK) ? MapAndInvalidateInBuffer(req, item.mapped, item.transfer_size)
                                 : zx::error(item.status);
      if (item.status == ZX_OK && rx_data.is_error()) {
        fdf::error(
            "usb-cdc-acm: ReadComplete failed to map/invalidate IN buffer (transfer_size={}): {}",
            item.transfer_size, rx_data);
      }
      const zx_status_t effective_status =
          (item.status == ZX_OK && rx_data.is_error()) ? rx_data.status_value() : item.status;
      const bool permanent_error = IsPermanentTransferError(effective_status);

      if (effective_status == ZX_OK) {
        if (read_completer_) {
          ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
          ZX_ASSERT(rx_data->size() <= std::size(reply_buffer));
          if (!rx_data->empty()) {
            std::memcpy(reply_buffer, rx_data->data(), rx_data->size());
          }
          pending_read_completer.swap(read_completer_);
          reply_status = ZX_OK;
          reply_len = rx_data->size();
          if (PrepareInRequest(req, item.mapped).is_ok()) {
            to_requeue.push_back(std::move(req));
          } else {
            to_return.push_back(std::move(req));
          }
        } else {
          const size_t reg_offset = req->data()->at(0).offset().value_or(0);
          completed_reads_queue_.push_back(
              CompletedRead{std::move(req), item.mapped, reg_offset, item.transfer_size});
        }
      } else {
        if (read_completer_) {
          ZX_DEBUG_ASSERT(!pending_read_completer.has_value());
          pending_read_completer.swap(read_completer_);
          reply_status = effective_status;
          reply_len = 0;
        }
        if (permanent_error || PrepareInRequest(req, item.mapped).is_error()) {
          to_return.push_back(std::move(req));
        } else if (effective_status == ZX_ERR_IO_REFUSED) {
          bulk_in_stall_pending_ = true;
          stalled_in_requests_.push_back(std::move(req));
        } else {
          to_requeue.push_back(std::move(req));
        }
      }
    }

    if (bulk_in_stall_pending_) {
      for (auto& req : to_requeue) {
        stalled_in_requests_.push_back(std::move(req));
      }
      to_requeue.clear();
      if (stopping_ || endpoints_unbound_) {
        bulk_in_stall_pending_ = false;
        bulk_in_stall_cancel_sent_ = false;
        for (auto& req : stalled_in_requests_) {
          to_return.push_back(std::move(req));
        }
        stalled_in_requests_.clear();
      } else if (in_flight_reads_ == 0) {
        bulk_in_stall_pending_ = false;
        bulk_in_stall_cancel_sent_ = false;
        stalled_in_requests_.swap(to_recover);
      } else if (!bulk_in_stall_cancel_sent_) {
        bulk_in_stall_cancel_sent_ = true;
        need_cancel_in_for_stall = true;
      }
    }
  }

  if (need_cancel_in_for_stall) {
    const zx_status_t in_cancel = CancelEndpoint(bulk_in_ep_, "bulk IN", false);
    if (in_cancel != ZX_OK) {
      if (IsTerminalStatus(in_cancel) || in_cancel == ZX_ERR_BAD_STATE) {
        fbl::AutoLock lock(&lock_);
        bulk_in_stall_pending_ = false;
        bulk_in_stall_cancel_sent_ = false;
        for (auto& req : stalled_in_requests_) {
          to_return.push_back(std::move(req));
        }
        stalled_in_requests_.clear();
      } else {
        fdf::warn(
            "usb-cdc-acm: bulk IN CancelAll failed ({}) during stall recovery; "
            "waiting for in-flight reads to drain",
            zx_status_get_string(in_cancel));
      }
    }
  }

  if (!to_recover.empty()) {
    bool should_reset = false;
    {
      fbl::AutoLock lock(&lock_);
      should_reset = !stopping_ && !endpoints_unbound_;
    }
    zx::result<> clear_result =
        should_reset ? ClearEndpointHalt(bulk_in_addr_) : zx::error(ZX_ERR_BAD_STATE);
    if (clear_result.is_ok()) {
      for (auto& req : to_recover) {
        to_requeue.push_back(std::move(req));
      }
    } else {
      if (should_reset) {
        fdf::warn("usb-cdc-acm: bulk IN ClearEndpointHalt failed ({}); parking {} request(s)",
                  clear_result, to_recover.size());
      }
      for (auto& req : to_recover) {
        to_return.push_back(std::move(req));
      }
    }
  }

  for (auto& req : to_return) {
    bulk_in_ep_.PutRequest(std::move(req));
  }

  if (!to_requeue.empty()) {
    InVmoIdSet requeue_vmo_ids;
    size_t queued_count = 0;
    {
      fbl::AutoLock lock(&lock_);
      if (!stopping_ && !endpoints_unbound_) {
        for (const auto& req : to_requeue) {
          if (const auto& vmo_id = req->data()->at(0).vmo_id(); vmo_id.has_value()) {
            requeue_vmo_ids.insert(*vmo_id);
            active_in_vmo_ids_.insert(*vmo_id);
          }
        }
        queued_count = to_requeue.size();
        in_flight_reads_ += queued_count;
      }
    }
    if (queued_count > 0) {
      if (fidl::OneWayStatus result = bulk_in_ep_.QueueRequests(std::move(to_requeue));
          !result.ok()) {
        fdf::error("usb-cdc-acm: failed to re-queue bulk IN requests: {}",
                   result.FormatDescription());
        fbl::AutoLock lock(&lock_);
        for (uint64_t id : requeue_vmo_ids) {
          active_in_vmo_ids_.erase(id);
        }
        in_flight_reads_ =
            (in_flight_reads_ > queued_count) ? (in_flight_reads_ - queued_count) : 0;
      }
    } else {
      for (auto& req : to_requeue) {
        bulk_in_ep_.PutRequest(std::move(req));
      }
    }
  }

  if (!pending_read_completer) {
    fbl::AutoLock lock(&lock_);
    if (read_completer_ && !stopping_ && !endpoints_unbound_ && in_flight_reads_ == 0 &&
        !bulk_in_stall_pending_) {
      pending_read_completer.swap(read_completer_);
      reply_status = ZX_ERR_BAD_STATE;
      reply_len = 0;
    }
  }

  if (pending_read_completer) {
    fdf::Arena arena('CACM');
    if (reply_status == ZX_OK) {
      pending_read_completer->buffer(arena).ReplySuccess(
          fidl::VectorView<uint8_t>::FromExternal(reply_buffer, reply_len));
    } else {
      pending_read_completer->buffer(arena).ReplyError(reply_status);
    }
  }
}

void UsbCdcAcmDevice::WriteComplete(std::vector<fendpoint::Completion> completions) {
  std::optional<WriteContext> completed_write;
  std::vector<usb::FidlRequest> to_queue;
  OutVmoIdSet to_queue_vmo_ids;
  std::vector<usb::FidlRequest> to_return;
  bool need_cancel_out = false;
  bool need_deferred_out_halt_clear = false;

  auto abort_pending_refills_locked = [&]() __TA_REQUIRES(lock_) {
    if (!to_queue.empty()) {
      const size_t aborted = to_queue.size();
      for (auto& req : to_queue) {
        to_return.push_back(std::move(req));
      }
      to_queue.clear();
      if (write_context_) {
        for (uint64_t id : to_queue_vmo_ids) {
          write_context_->active_vmo_ids.erase(id);
        }
        write_context_->pending_requests = (write_context_->pending_requests > aborted)
                                               ? (write_context_->pending_requests - aborted)
                                               : 0;
      }
      to_queue_vmo_ids.clear();
    }
  };

  {
    fbl::AutoLock lock(&lock_);
    for (auto& completion : completions) {
      const zx_status_t raw_status = completion.status().value_or(ZX_ERR_INTERNAL);

      std::optional<usb::FidlRequest> req;
      zx::result<usb::MappedVmo> mapped = zx::error(ZX_ERR_INVALID_ARGS);
      std::optional<uint64_t> vmo_id;
      bool has_request = false;
      bool valid_request = false;
      if (!completion.request().has_value()) {
        fdf::error("usb-cdc-acm: WriteComplete missing request");
      } else {
        has_request = true;
        req.emplace(std::move(*completion.request()));
        if (const auto& data = (*req)->data(); data.has_value() && !data->empty()) {
          vmo_id = data->at(0).vmo_id();
        }
        mapped = ValidateAndMapSingleVmoBuffer(*req, bulk_out_ep_);
        if (mapped.is_error()) {
          fdf::error("usb-cdc-acm: WriteComplete malformed request buffer ({}); dropping", mapped);
          req.reset();
        } else {
          valid_request = true;
        }
      }

      if (vmo_id.has_value() && stale_out_vmo_ids_.erase(*vmo_id)) {
        if (raw_status == ZX_ERR_IO_REFUSED) {
          if (write_context_) {
            write_context_->saw_io_refused = true;
          } else {
            pending_bulk_out_halt_clear_ = true;
          }
        }
        if (FinishStaleOutDrainIfCompleteLocked() && pending_bulk_out_halt_clear_ &&
            !write_context_ && !stopping_ && !endpoints_unbound_) {
          need_deferred_out_halt_clear = true;
        }
        if (valid_request) {
          to_return.push_back(std::move(*req));
        }
        continue;
      }

      if (!write_context_) {
        if (valid_request) {
          if (stopping_ || endpoints_unbound_) {
            to_return.push_back(std::move(*req));
          } else {
            fdf::warn("usb-cdc-acm: WriteComplete dropping untracked completion without write");
          }
        } else if (has_request && !stale_out_vmo_ids_.empty()) {
          // A queued stale request completed malformed without a tracked VMO ID, so one fewer live
          // request remains in bulk_out_ep_ than stale_out_vmo_ids_.size().
          if (raw_status == ZX_ERR_IO_REFUSED) {
            pending_bulk_out_halt_clear_ = true;
          }
          stale_unrecoverable_out_vmo_count_++;
          if (FinishStaleOutDrainIfCompleteLocked() && pending_bulk_out_halt_clear_ && !stopping_ &&
              !endpoints_unbound_) {
            need_deferred_out_halt_clear = true;
          }
        }
        continue;
      }

      if (valid_request &&
          (!vmo_id.has_value() || !write_context_->active_vmo_ids.contains(*vmo_id) ||
           to_queue_vmo_ids.contains(*vmo_id))) {
        fdf::warn("usb-cdc-acm: WriteComplete dropping untracked VMO completion");
        continue;
      }

      ZX_ASSERT(write_context_->pending_requests > 0);
      ZX_DEBUG_ASSERT(!stopping_ && !endpoints_unbound_);
      const zx_status_t status = valid_request ? raw_status : ZX_ERR_INTERNAL;

      if (status != ZX_OK) {
        if (status == ZX_ERR_IO_NOT_PRESENT) {
          fdf::debug("usb-cdc-acm: bulk OUT remote closed");
        } else if (status == ZX_ERR_IO_REFUSED) {
          write_context_->saw_io_refused = true;
        }
        abort_pending_refills_locked();
        if (write_context_->status == ZX_OK) {
          write_context_->data = {};
          write_context_->status = status;
          if (write_context_->pending_requests > 1 && !IsTerminalStatus(status)) {
            need_cancel_out = true;
          }
        }
        const bool erased = vmo_id.has_value() && write_context_->active_vmo_ids.erase(*vmo_id);
        if (!valid_request && has_request && !erased) {
          // The endpoint consumed the request without returning a tracked VMO ID, so its slot in
          // active_vmo_ids can never complete later.
          write_context_->unrecoverable_vmo_count++;
        }
        if (valid_request) {
          to_return.push_back(std::move(*req));
        }
        if (write_context_->pending_requests > 0) {
          write_context_->pending_requests--;
        }
        if (write_context_->pending_requests == 0) {
          need_cancel_out = false;
          FinishWriteContextLocked(completed_write, /*wait_for_stale_drain=*/false);
        }
        continue;
      }

      if (!write_context_->data.empty()) {
        zx::result<cpp20::span<const uint8_t>> remaining =
            PrepareOutRequest(*req, *mapped, write_context_->data);
        if (remaining.is_ok()) {
          write_context_->data = *remaining;
          to_queue_vmo_ids.insert(*vmo_id);
          to_queue.push_back(std::move(*req));
          continue;
        }
        abort_pending_refills_locked();
        if (write_context_->status == ZX_OK) {
          write_context_->data = {};
          write_context_->status = remaining.status_value();
          if (write_context_->pending_requests > 1) {
            need_cancel_out = true;
          }
        }
      }

      if (vmo_id.has_value()) {
        write_context_->active_vmo_ids.erase(*vmo_id);
      }
      to_return.push_back(std::move(*req));
      write_context_->pending_requests--;
      if (write_context_->pending_requests == 0) {
        need_cancel_out = false;
        FinishWriteContextLocked(completed_write, /*wait_for_stale_drain=*/false);
      }
    }
  }

  for (auto& req : to_return) {
    bulk_out_ep_.PutRequest(std::move(req));
  }

  if (need_deferred_out_halt_clear) {
    bool should_reset = false;
    {
      fbl::AutoLock lock(&lock_);
      should_reset = !stopping_ && !endpoints_unbound_ && pending_bulk_out_halt_clear_ &&
                     stale_out_vmo_ids_.empty();
    }
    if (should_reset) {
      if (zx::result<> clear_result = ClearEndpointHalt(bulk_out_addr_); clear_result.is_error()) {
        fdf::warn("usb-cdc-acm: failed to clear bulk OUT halt: {}", clear_result);
      }
      fbl::AutoLock lock(&lock_);
      pending_bulk_out_halt_clear_ = false;
    }
  }

  if (need_cancel_out) {
    const zx_status_t cancel_status = CancelEndpoint(bulk_out_ep_, "bulk OUT", false);
    if (cancel_status != ZX_OK) {
      if (IsTerminalStatus(cancel_status) || cancel_status == ZX_ERR_BAD_STATE) {
        fbl::AutoLock lock(&lock_);
        if (!completed_write && write_context_) {
          FinishWriteContextLocked(completed_write, /*wait_for_stale_drain=*/false);
        }
      } else {
        fdf::warn(
            "usb-cdc-acm: bulk OUT CancelAll failed ({}) during error recovery; "
            "waiting for in-flight writes to drain",
            zx_status_get_string(cancel_status));
      }
    }
  }

  if (!to_queue.empty()) {
    const size_t queued_count = to_queue.size();
    bool should_queue = false;
    {
      fbl::AutoLock lock(&lock_);
      should_queue = !stopping_ && !endpoints_unbound_;
    }
    if (should_queue) {
      if (fidl::OneWayStatus result = bulk_out_ep_.QueueRequests(std::move(to_queue));
          !result.ok()) {
        fdf::error("usb-cdc-acm: failed to refill bulk OUT requests: {}",
                   result.FormatDescription());
        fbl::AutoLock lock(&lock_);
        if (write_context_) {
          write_context_->data = {};
          if (write_context_->status == ZX_OK) {
            write_context_->status = result.status();
          }
          for (uint64_t id : to_queue_vmo_ids) {
            write_context_->active_vmo_ids.erase(id);
          }
          write_context_->pending_requests = (write_context_->pending_requests > queued_count)
                                                 ? (write_context_->pending_requests - queued_count)
                                                 : 0;
          if (write_context_->pending_requests == 0 && !completed_write) {
            FinishWriteContextLocked(completed_write, /*wait_for_stale_drain=*/false);
          }
        }
      }
    } else {
      for (auto& req : to_queue) {
        bulk_out_ep_.PutRequest(std::move(req));
      }
      fbl::AutoLock lock(&lock_);
      ZX_DEBUG_ASSERT(!write_context_.has_value());
    }
  }

  if (completed_write) {
    if (completed_write->saw_io_refused && !need_deferred_out_halt_clear) {
      bool should_reset = false;
      {
        fbl::AutoLock lock(&lock_);
        if (!stopping_ && !endpoints_unbound_) {
          if (stale_out_vmo_ids_.empty()) {
            should_reset = true;
          } else {
            pending_bulk_out_halt_clear_ = true;
          }
        }
      }
      if (should_reset) {
        if (zx::result<> clear_result = ClearEndpointHalt(bulk_out_addr_);
            clear_result.is_error()) {
          fdf::warn("usb-cdc-acm: failed to clear bulk OUT halt: {}", clear_result);
        }
      }
    }
    fdf::Arena arena('CACM');
    completed_write->Complete(arena);
  }
}

zx::result<> UsbCdcAcmDevice::ClearEndpointHalt(uint8_t ep_addr) {
  if (!usb_client_.is_valid()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  fidl::WireResult reset_result = fidl::WireCall(usb_client_)->ResetEndpoint(ep_addr);
  if (!reset_result.ok()) {
    return zx::error(reset_result.status());
  }
  if (reset_result->is_error()) {
    const zx_status_t err = reset_result->error_value();
    if (err != ZX_ERR_INVALID_ARGS && err != ZX_ERR_NOT_SUPPORTED) {
      return zx::error(err == ZX_OK ? ZX_ERR_INTERNAL : err);
    }
  }
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = kStandardEndpointOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };
  fidl::WireResult clear_result =
      fidl::WireCall(usb_client_)->ControlTransfer(setup, /*timeout_ns=*/0, {});
  const zx_status_t clear_status =
      !clear_result.ok() ? clear_result.status()
                         : (clear_result->is_error() ? clear_result->error_value() : ZX_OK);
  if (clear_status != ZX_OK) {
    return zx::error(clear_status);
  }
  return zx::ok();
}

zx_status_t UsbCdcAcmDevice::ConfigureDevice(uint32_t baud_rate, uint32_t flags) {
  if (!usb_client_.is_valid()) {
    return ZX_ERR_INVALID_ARGS;
  }

  usb_cdc_acm_line_coding_t coding{};
  const bool baud_rate_only =
      (flags & fuchsia_hardware_serialimpl::wire::kSerialSetBaudRateOnly) != 0;
  if (baud_rate_only) {
    const fdescriptor::wire::UsbSetup get_setup = {
        .bm_request_type = kClassInterfaceIn,
        .b_request = kUsbCdcAcmGetLineCoding,
        .w_value = 0,
        .w_index = comm_intf_num_,
        .w_length = sizeof(coding),
    };
    fidl::WireResult get_result =
        fidl::WireCall(usb_client_)->ControlTransfer(get_setup, /*timeout_ns=*/0, {});
    if (!get_result.ok()) {
      return get_result.status();
    }
    if (get_result->is_error()) {
      return get_result->error_value();
    }
    const fidl::VectorView<uint8_t>& read_data = get_result->value()->read_data;
    if (read_data.size() != sizeof(coding)) {
      fdf::trace("usb-cdc-acm: failed to fetch line coding");
      return ZX_ERR_IO;
    }
    std::memcpy(&coding, read_data.data(), sizeof(coding));
  } else {
    switch (flags & fuchsia_hardware_serialimpl::wire::kSerialStopBitsMask) {
      case fuchsia_hardware_serialimpl::wire::kSerialStopBits1:
        coding.bCharFormat = 0;
        break;
      case fuchsia_hardware_serialimpl::wire::kSerialStopBits2:
        coding.bCharFormat = 2;
        break;
      default:
        return ZX_ERR_INVALID_ARGS;
    }
    switch (flags & fuchsia_hardware_serialimpl::wire::kSerialParityMask) {
      case fuchsia_hardware_serialimpl::wire::kSerialParityNone:
        coding.bParityType = 0;
        break;
      case fuchsia_hardware_serialimpl::wire::kSerialParityEven:
        coding.bParityType = 2;
        break;
      case fuchsia_hardware_serialimpl::wire::kSerialParityOdd:
        coding.bParityType = 1;
        break;
      default:
        return ZX_ERR_INVALID_ARGS;
    }
    switch (flags & fuchsia_hardware_serialimpl::wire::kSerialDataBitsMask) {
      case fuchsia_hardware_serialimpl::wire::kSerialDataBits5:
        coding.bDataBits = 5;
        break;
      case fuchsia_hardware_serialimpl::wire::kSerialDataBits6:
        coding.bDataBits = 6;
        break;
      case fuchsia_hardware_serialimpl::wire::kSerialDataBits7:
        coding.bDataBits = 7;
        break;
      case fuchsia_hardware_serialimpl::wire::kSerialDataBits8:
        coding.bDataBits = 8;
        break;
      default:
        return ZX_ERR_INVALID_ARGS;
    }
  }

  coding.dwDTERate = baud_rate;

  const fdescriptor::wire::UsbSetup set_setup = {
      .bm_request_type = kClassInterfaceOut,
      .b_request = kUsbCdcAcmSetLineCoding,
      .w_value = 0,
      .w_index = comm_intf_num_,
      .w_length = sizeof(coding),
  };
  fidl::WireResult set_result =
      fidl::WireCall(usb_client_)
          ->ControlTransfer(set_setup, /*timeout_ns=*/0,
                            fidl::VectorView<uint8_t>::FromExternal(
                                reinterpret_cast<uint8_t*>(&coding), sizeof(coding)));
  const zx_status_t status = !set_result.ok()
                                 ? set_result.status()
                                 : (set_result->is_error() ? set_result->error_value() : ZX_OK);

  if (status == ZX_OK) {
    baud_rate_ = baud_rate;
    if (!baud_rate_only) {
      config_flags_ = flags;
    }
  }
  return status;
}

zx::result<> UsbCdcAcmDevice::Start(fdf::DriverContext context) {
  std::shared_ptr<fdf::Namespace> incoming(context.take_incoming());

  zx::result usb_fidl = incoming->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("Failed to connect to USB FIDL service: {}", usb_fidl);
    return usb_fidl.take_error();
  }
  usb_client_ = std::move(*usb_fidl);

  // Enumerate available interfaces and find bulk-in and bulk-out endpoints.
  zx::result usb_interface_list =
      usb_descriptors::InterfaceList::Create(usb_client_.borrow(), /*skip_alt=*/true);
  if (usb_interface_list.is_error()) {
    fdf::error("Failed to get USB interface list: {}", usb_interface_list);
    return usb_interface_list.take_error();
  }

  uint8_t bulk_in_address = 0;
  uint8_t bulk_out_address = 0;
  bool comm_intf_found = false;

  for (auto interface : *usb_interface_list) {
    if (!comm_intf_found && interface.descriptor()->b_interface_class ==
                                fidl::ToUnderlying(fdescriptor::UsbClass::kComm)) {
      comm_intf_num_ = interface.descriptor()->b_interface_number;
      comm_intf_found = true;
    }
    if (!bulk_in_address || !bulk_out_address) {
      if (interface.descriptor()->b_num_endpoints > 1) {
        for (auto& endpoint : interface.GetEndpointList()) {
          if (usb_ep_type(endpoint.descriptor()) == fdescriptor::EndpointType::kBulk) {
            if (usb_ep_direction(endpoint.descriptor()) == fdescriptor::EndpointDirection::kIn) {
              bulk_in_address = endpoint.descriptor()->b_endpoint_address;
            } else if (usb_ep_direction(endpoint.descriptor()) ==
                       fdescriptor::EndpointDirection::kOut) {
              bulk_out_address = endpoint.descriptor()->b_endpoint_address;
            }
          }
        }
      }
    }
    if (comm_intf_found && bulk_in_address && bulk_out_address) {
      break;
    }
  }

  if (!comm_intf_found) {
    fdf::error("usb-cdc-acm: Start() could not find communications interface");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  if (!bulk_in_address || !bulk_out_address) {
    fdf::error("usb-cdc-acm: Start() could not find bulk-in and bulk-out endpoints");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  bulk_in_addr_ = bulk_in_address;
  bulk_out_addr_ = bulk_out_address;

  zx_status_t status = ConfigureDevice(kDefaultBaudRate, kDefaultConfig);
  if (status != ZX_OK) {
    fdf::error("usb-cdc-acm: failed to set default baud rate: {}", zx::make_result(status));
    return zx::error(status);
  }

  {
    fbl::AutoLock lock(&lock_);
    serial_port_info_.serial_class = fuchsia_hardware_serial::Class::kGeneric;
  }

  bool bulk_in_initialized = false;
  bool bulk_out_initialized = false;
  auto cleanup = fit::defer([&] {
    DrainedBulkInState drained;
    {
      fbl::AutoLock lock(&lock_);
      stopping_ = true;
      pending_bulk_out_halt_clear_ = false;
      stale_out_drain_pending_ = false;
      stale_out_vmo_ids_.clear();
      stale_unrecoverable_out_vmo_count_ = 0;
      drained = DrainBulkInStateLocked();
    }
    ReturnBulkInState(std::move(drained));
    if (bulk_in_initialized) {
      ShutdownEndpoint(bulk_in_ep_, "bulk IN");
    }
    if (bulk_out_initialized) {
      ShutdownEndpoint(bulk_out_ep_, "bulk OUT");
    }
  });

  auto init_ep = [this](usb::EndpointClient<UsbCdcAcmDevice>& ep, uint8_t addr, const char* name,
                        size_t req_count, bool* initialized) -> zx::result<> {
    const zx_status_t ep_status = ep.Init(addr, usb_client_, dispatcher());
    if (ep_status != ZX_OK) {
      fdf::error("usb-cdc-acm: failed to init {} endpoint (0x{:02x}): {}", name, addr,
                 zx_status_get_string(ep_status));
      return zx::error(ep_status);
    }
    *initialized = true;
    ep.SetOnUnbind([this, name](fidl::UnbindInfo info) { OnEndpointUnbind(name, info); });
    const size_t actual = ep.AddRequests(req_count, kUsbBufferSize);
    if (actual != req_count) {
      fdf::error("usb-cdc-acm: failed to allocate {} requests for {} endpoint (got {})", req_count,
                 name, actual);
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    return zx::ok();
  };

  if (zx::result<> result =
          init_ep(bulk_in_ep_, bulk_in_addr_, "bulk IN", kReadRequestCount, &bulk_in_initialized);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = init_ep(bulk_out_ep_, bulk_out_addr_, "bulk OUT", kWriteRequestCount,
                                    &bulk_out_initialized);
      result.is_error()) {
    return result.take_error();
  }

  {
    fuchsia_hardware_serialimpl::Service::InstanceHandler handler({
        .device =
            bindings_.CreateHandler(this, driver_dispatcher()->get(), fidl::kIgnoreBindingClosure),
    });
    zx::result<> result = outgoing()->AddService<fuchsia_hardware_serialimpl::Service>(
        std::move(handler), kDriverName);
    if (result.is_error()) {
      fdf::error("AddService failed: {}", result);
      return result.take_error();
    }
  }

  std::vector<usb::FidlRequest> initial_reads;
  InVmoIdSet initial_in_vmo_ids;
  initial_reads.reserve(kReadRequestCount);
  for (int i = 0; i < kReadRequestCount; i++) {
    std::optional<usb::FidlRequest> req = bulk_in_ep_.GetRequest();
    if (!req.has_value()) {
      fdf::error("usb-cdc-acm: failed to pop initial bulk IN request {}", i);
      for (auto& prepared : initial_reads) {
        bulk_in_ep_.PutRequest(std::move(prepared));
      }
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    if (zx::result<> prep_result = PrepareInRequest(*req, bulk_in_ep_); prep_result.is_error()) {
      bulk_in_ep_.PutRequest(std::move(*req));
      for (auto& prepared : initial_reads) {
        bulk_in_ep_.PutRequest(std::move(prepared));
      }
      return prep_result.take_error();
    }
    if (const auto& vmo_id = (*req)->data()->at(0).vmo_id(); vmo_id.has_value()) {
      initial_in_vmo_ids.insert(*vmo_id);
    }
    initial_reads.push_back(std::move(*req));
  }

  {
    fbl::AutoLock lock(&lock_);
    active_in_vmo_ids_ = initial_in_vmo_ids;
    in_flight_reads_ = initial_reads.size();
  }
  if (fidl::OneWayStatus queue_status = bulk_in_ep_.QueueRequests(std::move(initial_reads));
      !queue_status.ok()) {
    fdf::error("usb-cdc-acm: failed to queue initial bulk IN requests: {}",
               queue_status.FormatDescription());
    return zx::error(queue_status.status());
  }

  {
    std::array<fuchsia_driver_framework::Offer, 1> offers{
        fdf::MakeOffer2<fuchsia_hardware_serialimpl::Service>(kDriverName),
    };
    std::array<fuchsia_driver_framework::NodeProperty2, 0> properties{};
    zx::result result = AddChild(kDriverName, properties, offers);
    if (result.is_error()) {
      fdf::error("usb-cdc-acm: failed to create child node: {}", result);
      return result.take_error();
    }
    controller_ = std::move(result.value());
  }

  cleanup.cancel();
  return zx::ok();
}

}  // namespace usb_cdc_acm_serial

FUCHSIA_DRIVER_EXPORT2(usb_cdc_acm_serial::UsbCdcAcmDevice);
