// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ftdi.h"

#include <fidl/fuchsia.hardware.serial/cpp/wire.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/zx/time.h>

#include <algorithm>
#include <array>

#include <fbl/auto_lock.h>
#include <usb/usb-request.h>
#include <usb/usb.h>

#include "ftdi-i2c.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace ftdi_serial {

FtdiDevice::FtdiDevice() : fdf::DriverBase2(kDriverName) {}

FtdiDevice::~FtdiDevice() = default;

void FtdiDevice::MaybeTakeStopCompleterLocked(std::optional<fdf::StopCompleter>& out) {
  if (stopping_ && in_flight_requests_ == 0 && pending_usb_ops_ == 0 && !i2c_stopping_ &&
      stop_completer_.has_value()) {
    out.emplace(std::move(*stop_completer_));
    stop_completer_.reset();
  }
}

void FtdiDevice::ReleasePendingUsbOp(std::optional<fdf::StopCompleter>& out) {
  fbl::AutoLock lock(&mutex_);
  ZX_ASSERT(pending_usb_ops_ > 0);
  pending_usb_ops_--;
  MaybeTakeStopCompleterLocked(out);
}

void FtdiDevice::QueueRequestsUnlocked(std::vector<usb::Request<>> requests, uint8_t ep_addr,
                                       const usb_request_complete_callback_t& complete_cb) {
  for (auto& req : requests) {
    usb_client_.RequestQueue(req.take(), &complete_cb);
  }

  bool need_recancel = false;
  {
    fbl::AutoLock lock(&mutex_);
    if ((stopping_ && in_flight_requests_ > 0) ||
        (ep_addr == bulk_out_addr_ && write_context_ && write_context_->status != ZX_OK &&
         write_context_->pending_requests > 0)) {
      need_recancel = true;
    }
  }
  if (need_recancel) {
    usb_client_.CancelAll(ep_addr);
  }

  std::optional<fdf::StopCompleter> stop_completer;
  ReleasePendingUsbOp(stop_completer);
  if (stop_completer) {
    (*stop_completer)(zx::ok());
  }
}

void FtdiDevice::ReadComplete(usb_request_t* request) {
  usb::Request<> req(request, parent_req_size_);
  uint8_t buffer[kUsbBufSize];
  fuchsia_hardware_serialimpl::wire::DeviceReadResponse response;
  std::optional<ReadCompleter::Async> read_completer;
  std::vector<usb::Request<>> requeue_reqs;
  std::optional<fdf::StopCompleter> stop_completer;

  zx_status_t status = req.request()->response.status;
  // Check that we read at least the FTDI status bytes.
  if (status == ZX_OK && req.request()->response.actual < kFtdiStatusSize) {
    status = ZX_ERR_IO_INVALID;
  }

  {
    fbl::AutoLock lock(&mutex_);
    ZX_ASSERT(in_flight_requests_ > 0);

    if (stopping_ || status == ZX_ERR_IO_NOT_PRESENT) {
      if (status == ZX_ERR_IO_NOT_PRESENT) {
        fdf::info("FTDI: remote closed");
      }
      in_flight_requests_--;
      free_read_queue_.push(std::move(req));
      if (status == ZX_ERR_IO_NOT_PRESENT) {
        read_completer_.swap(read_completer);
        if (read_completer) {
          pending_usb_ops_++;
        }
      }
      MaybeTakeStopCompleterLocked(stop_completer);
    } else {
      if (read_completer_ && status == ZX_OK) {
        // The USB request succeeded and there is a pending read. Copy the serial data out and use
        // it to populate the response.
        ZX_ASSERT(req.request()->response.actual <= std::size(buffer));
        size_t actual = CopyFromRequest(req, 0, {buffer, std::size(buffer)});
        response.data = fidl::VectorView<uint8_t>::FromExternal(buffer, actual);
      }

      if (!read_completer_ && status == ZX_OK) {
        // The USB request succeeded and there is no pending read. Add the request to the queue to
        // be read by the client, and wake any blocked FtdiSerial::Read() under mutex_ before
        // Stop() can observe in_flight_requests_ == 0 and destroy |this|.
        completed_reads_queue_.push(std::move(req));
        in_flight_requests_--;
        sync_completion_signal(&serial_readable_);
      } else {
        // The USB request did not succeed, or there is a pending read that will consume the entire
        // buffer. Re-queue the request outside mutex_ to receive the next batch of serial data.
        // Keep in_flight_requests_ unchanged (1 completed, 1 immediately re-queued).
        requeue_reqs.push_back(std::move(req));
        pending_usb_ops_++;
      }

      // Swap out the completer so that we can reply after releasing the lock.
      read_completer_.swap(read_completer);
      if (read_completer) {
        pending_usb_ops_++;
      }
    }
  }

  if (read_completer) {
    fdf::Arena arena('FTDI');
    read_completer->buffer(arena).Reply(zx::make_result(status, &response));
    ReleasePendingUsbOp(stop_completer);
  }

  if (!requeue_reqs.empty()) {
    QueueRequestsUnlocked(std::move(requeue_reqs), bulk_in_addr_, read_complete_cb_);
  }

  if (stop_completer) {
    (*stop_completer)(zx::ok());
  }
}

void FtdiDevice::WriteComplete(usb_request_t* request) {
  usb::Request<> req(request, parent_req_size_);
  std::optional<WriteContext> completed_write;
  std::vector<usb::Request<>> requeue_reqs;
  std::optional<fdf::StopCompleter> stop_completer;
  bool need_cancel_writes = false;

  {
    fbl::AutoLock lock(&mutex_);
    ZX_ASSERT(in_flight_requests_ > 0);

    const zx_status_t req_status = req.request()->response.status;
    if (stopping_ || !write_context_) {
      // Unbinding/stopping or write already aborted.
      free_write_queue_.push(std::move(req));
      in_flight_requests_--;
      MaybeTakeStopCompleterLocked(stop_completer);
    } else {
      ZX_ASSERT(write_context_->pending_requests > 0);

      if (req_status != ZX_OK && write_context_->status == ZX_OK) {
        write_context_->data = {};
        write_context_->status = req_status;
        if (write_context_->pending_requests > 1) {
          need_cancel_writes = true;
          pending_usb_ops_++;
        }
      }

      if (!write_context_->data.empty()) {
        // There is more data to write; refill the request and queue it outside mutex_.
        // Keep in_flight_requests_ unchanged (1 completed, 1 immediately re-queued).
        write_context_->data = PrepareWriteRequest(write_context_->data, req);
        requeue_reqs.push_back(std::move(req));
        pending_usb_ops_++;
      } else {
        free_write_queue_.push(std::move(req));
        in_flight_requests_--;
        write_context_->pending_requests--;
        if (write_context_->pending_requests == 0) {
          // All requests have been completed, possibly with errors. Swap out the completer so that
          // we can reply after releasing the lock while keeping Stop() gated on |pending_usb_ops_|.
          write_context_.swap(completed_write);
          pending_usb_ops_++;
        }
      }
    }
  }

  if (need_cancel_writes) {
    usb_client_.CancelAll(bulk_out_addr_);
    ReleasePendingUsbOp(stop_completer);
  }

  if (!requeue_reqs.empty()) {
    QueueRequestsUnlocked(std::move(requeue_reqs), bulk_out_addr_, write_complete_cb_);
  }

  if (completed_write) {
    fdf::Arena arena('FTDI');
    completed_write->Complete(arena);
    ReleasePendingUsbOp(stop_completer);
  }

  if (stop_completer) {
    (*stop_completer)(zx::ok());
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

cpp20::span<const uint8_t> FtdiDevice::PrepareWriteRequest(cpp20::span<const uint8_t> data,
                                                           usb::Request<>& req) {
  const ssize_t actual = req.CopyTo(data.data(), data.size(), 0);
  ZX_ASSERT(actual >= 0);
  req.request()->header.length = static_cast<size_t>(actual);
  return data.subspan(static_cast<size_t>(actual));
}

void FtdiDevice::Write(fuchsia_hardware_serialimpl::wire::DeviceWriteRequest* request,
                       fdf::Arena& arena, WriteCompleter::Sync& completer) {
  zx_status_t status = ZX_OK;
  std::vector<usb::Request<>> to_queue;

  {
    fbl::AutoLock lock(&mutex_);

    if (stopping_) {
      status = ZX_ERR_CANCELED;
    } else if (write_context_) {
      // Per the serialimpl protocol, ZX_ERR_ALREADY_BOUND should be returned if the client makes a
      // write request when one was already in progress.
      status = ZX_ERR_ALREADY_BOUND;
    } else if (request->data.size() > 0) {
      cpp20::span<const uint8_t> data = request->data.get();
      while (!data.empty()) {
        if (std::optional<usb::Request<>> req = free_write_queue_.pop(); req) {
          data = PrepareWriteRequest(data, *req);
          to_queue.push_back(*std::move(req));
        } else {
          break;
        }
      }

      if (to_queue.empty()) {
        status = ZX_ERR_SHOULD_WAIT;
      } else {
        // Copy the remaining write data to the vector, resizing if necessary.
        write_buffer_.clear();
        write_buffer_.insert(write_buffer_.begin(), data.begin(), data.end());
        write_context_.emplace(completer.ToAsync(), write_buffer_, to_queue.size());
        in_flight_requests_ += to_queue.size();
        pending_usb_ops_++;
      }
    }
  }

  if (!to_queue.empty()) {
    QueueRequestsUnlocked(std::move(to_queue), bulk_out_addr_, write_complete_cb_);
    return;
  }

  completer.buffer(arena).Reply(zx::make_result(status));
}

size_t FtdiDevice::CopyFromRequest(usb::Request<>& request, size_t request_offset,
                                   cpp20::span<uint8_t> buffer) {
  ZX_ASSERT(request.request()->response.actual >= request_offset + kFtdiStatusSize);
  const size_t to_copy = std::min(
      request.request()->response.actual - request_offset - kFtdiStatusSize, buffer.size());

  const size_t result = request.CopyFrom(buffer.data(), to_copy, request_offset + kFtdiStatusSize);
  ZX_ASSERT(result == to_copy);
  return to_copy;
}

size_t FtdiDevice::ReadAtMost(uint8_t* buffer, size_t len,
                              std::vector<usb::Request<>>& requeue_reqs) {
  size_t bytes_copied = 0;
  size_t offset = read_offset_;

  while (bytes_copied < len) {
    std::optional<usb::Request<>> req = completed_reads_queue_.pop();

    if (!req) {
      sync_completion_reset(&serial_readable_);
      break;
    }

    size_t to_copy = CopyFromRequest(*req, offset, {&buffer[bytes_copied], len - bytes_copied});
    bytes_copied += to_copy;

    // If we aren't reading the whole request then put it in the front of the queue and return.
    if ((to_copy + offset + kFtdiStatusSize) < req->request()->response.actual) {
      offset += to_copy;
      completed_reads_queue_.push_next(*std::move(req));
      break;
    }

    if (stopping_) {
      free_read_queue_.push(*std::move(req));
    } else {
      requeue_reqs.push_back(*std::move(req));
    }
    offset = 0;
  }

  read_offset_ = offset;
  if (!requeue_reqs.empty()) {
    in_flight_requests_ += requeue_reqs.size();
    pending_usb_ops_++;
  }
  return bytes_copied;
}

void FtdiDevice::Read(fdf::Arena& arena, ReadCompleter::Sync& completer) {
  // This was the maximum size for reads from the serial core driver at the time of our conversion
  // from Banjo to FIDL.
  uint8_t buffer[fuchsia_io::wire::kMaxBuf];
  fuchsia_hardware_serialimpl::wire::DeviceReadResponse response;
  zx_status_t status = ZX_OK;
  std::vector<usb::Request<>> requeue_reqs;
  bool deferred = false;

  {
    fbl::AutoLock lock(&mutex_);

    if (stopping_) {
      status = ZX_ERR_CANCELED;
    } else if (read_completer_) {
      // Per the serialimpl protocol, ZX_ERR_ALREADY_BOUND should be returned if the client makes a
      // read request when one was already in progress.
      status = ZX_ERR_ALREADY_BOUND;
    } else {
      size_t actual = ReadAtMost(buffer, std::size(buffer), requeue_reqs);
      if (actual == 0) {
        // No data is available to read, respond to this request asynchronously.
        read_completer_.emplace(completer.ToAsync());
        deferred = true;
      } else {
        response.data = fidl::VectorView<uint8_t>::FromExternal(buffer, actual);
      }
    }
  }

  if (!requeue_reqs.empty()) {
    QueueRequestsUnlocked(std::move(requeue_reqs), bulk_in_addr_, read_complete_cb_);
  }

  if (!deferred) {
    completer.buffer(arena).Reply(zx::make_result(status, &response));
  }
}

zx_status_t FtdiDevice::SetBaudrate(uint32_t baudrate) {
  uint16_t whole, fraction, value, index;
  zx_status_t status;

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
  status = usb_client_.ControlOut(kVendorDeviceOut, kFtdiSioSetBaudrate, value, index,
                                  ZX_TIME_INFINITE, nullptr, 0);
  if (status == ZX_OK) {
    baudrate_ = baudrate;
  }
  return status;
}

zx_status_t FtdiDevice::Reset() {
  if (!usb_client_.is_valid()) {
    return ZX_ERR_INVALID_ARGS;
  }
  ZX_DEBUG_ASSERT(port_index_ <= 255);
  uint16_t index = static_cast<uint16_t>((port_index_ & 0xFF) << 8);
  return usb_client_.ControlOut(kVendorDeviceOut, kFtdiSioResetRequest, kFtdiSioReset, index,
                                ZX_TIME_INFINITE, nullptr, 0);
}

zx_status_t FtdiDevice::SetBitMode(uint8_t line_mask, uint8_t mode) {
  uint16_t val = static_cast<uint16_t>(line_mask | (mode << 8));
  ZX_DEBUG_ASSERT(port_index_ <= 255);
  uint16_t index = static_cast<uint16_t>((port_index_ & 0xFF) << 8);
  zx_status_t status = usb_client_.ControlOut(kVendorDeviceOut, kFtdiSioSetBitmode, val, index,
                                              ZX_TIME_INFINITE, nullptr, 0);
  if (status != ZX_OK) {
    fdf::error("FTDI set bitmode failed: {}", zx_status_get_string(status));
    return status;
  }

  return status;
}

void FtdiDevice::Config(fuchsia_hardware_serialimpl::wire::DeviceConfigRequest* request,
                        fdf::Arena& arena, ConfigCompleter::Sync& completer) {
  {
    fbl::AutoLock lock(&mutex_);
    if (stopping_) {
      completer.buffer(arena).ReplyError(ZX_ERR_CANCELED);
      return;
    }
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
  fbl::AutoLock lock(&mutex_);
  completer.buffer(arena).ReplySuccess(serial_port_info_);
}

void FtdiDevice::Enable(fuchsia_hardware_serialimpl::wire::DeviceEnableRequest* request,
                        fdf::Arena& arena, EnableCompleter::Sync& completer) {
  completer.buffer(arena).ReplySuccess();
}

void FtdiDevice::CancelAll(fdf::Arena& arena, CancelAllCompleter::Sync& completer) {
  std::optional<ReadCompleter::Async> read_completer;
  bool deferred_to_write = false;

  {
    fbl::AutoLock lock(&mutex_);
    if (stopping_) {
      completer.buffer(arena).Reply();
      return;
    }

    read_completer_.swap(read_completer);

    if (write_context_) {
      write_context_->data = {};
      if (write_context_->status == ZX_OK) {
        write_context_->status = ZX_ERR_CANCELED;
      }
      // Register the completer before calling usb_client_.CancelAll so synchronous completions
      // inside CancelAll reply cleanly through WriteContext::Complete().
      write_context_->cancel_all_completers.push_back(completer.ToAsync());
      deferred_to_write = true;
    }
  }

  if (read_completer) {
    read_completer->buffer(arena).ReplyError(ZX_ERR_CANCELED);
  }

  usb_client_.CancelAll(bulk_in_addr_);
  usb_client_.CancelAll(bulk_out_addr_);

  if (!deferred_to_write) {
    completer.buffer(arena).Reply();
  }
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

  while (read_len < len) {
    size_t actual = 0;
    std::vector<usb::Request<>> requeue_reqs;
    fit::closure on_wait;

    {
      fbl::AutoLock lock(&mutex_);
      if (stopping_) {
        status = ZX_ERR_CANCELED;
        break;
      }
      actual = ReadAtMost(buf_index, len - read_len, requeue_reqs);
      if (actual == 0 && on_serial_read_wait_) {
        on_wait = std::exchange(on_serial_read_wait_, nullptr);
      }
    }

    if (!requeue_reqs.empty()) {
      QueueRequestsUnlocked(std::move(requeue_reqs), bulk_in_addr_, read_complete_cb_);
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

  fit::function<void(zx_status_t)> on_exit;
  {
    fbl::AutoLock lock(&mutex_);
    on_exit = std::exchange(on_serial_read_exit_, nullptr);
  }
  if (on_exit) {
    on_exit(status);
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
    if (stopping_) {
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
        std::optional<fdf::StopCompleter> stop_completer;
        {
          fbl::AutoLock lock(&mutex_);
          i2c_stopping_ = false;
          MaybeTakeStopCompleterLocked(stop_completer);
        }
        if (stop_completer) {
          (*stop_completer)(zx::ok());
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
  zx::result usb_result = compat::ConnectBanjo<ddk::UsbProtocolClient>(incoming);
  if (usb_result.is_error()) {
    fdf::error("Failed to connect to Banjo USB protocol: {}", usb_result);
    return usb_result.take_error();
  }
  usb_client_ = *usb_result;

  if (!usb_client_.is_valid()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  // Find our endpoints.
  std::optional<usb::InterfaceList> usb_interface_list;
  zx_status_t status = usb::InterfaceList::Create(usb_client_, true, &usb_interface_list);
  if (status != ZX_OK) {
    fdf::error("Failed to create USB interface list: {}", zx_status_get_string(status));
    return zx::error(status);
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
  parent_req_size_ = usb_client_.GetRequestSize();

  std::vector<usb::Request<>> initial_reads;
  initial_reads.reserve(kReadReqCount);
  {
    fbl::AutoLock lock(&mutex_);
    for (size_t i = 0; i < kReadReqCount; i++) {
      std::optional<usb::Request<>> req;
      status = usb::Request<>::Alloc(&req, kUsbBufSize, bulk_in_addr_, parent_req_size_);
      if (status != ZX_OK || !req.has_value()) {
        fdf::error("FTDI allocating reads failed: {}", zx_status_get_string(status));
        return zx::error(status != ZX_OK ? status : ZX_ERR_NO_MEMORY);
      }
      initial_reads.push_back(*std::move(req));
    }
    for (size_t i = 0; i < kWriteReqCount; i++) {
      std::optional<usb::Request<>> req;
      status = usb::Request<>::Alloc(&req, kUsbBufSize, bulk_out_addr_, parent_req_size_);
      if (status != ZX_OK || !req.has_value()) {
        fdf::error("FTDI allocating writes failed: {}", zx_status_get_string(status));
        return zx::error(status != ZX_OK ? status : ZX_ERR_NO_MEMORY);
      }
      free_write_queue_.push(*std::move(req));
    }
    serial_port_info_.serial_class = fuchsia_hardware_serial::Class::kGeneric;
  }

  status = Reset();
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
  }

  zx::result connector = ftdi_devfs_connector_.Bind(dispatcher());
  if (connector.is_error()) {
    fdf::error("Failed to bind devfs connector: {}", connector);
    return connector.take_error();
  }
  fuchsia_driver_framework::DevfsAddArgs devfs_args{{
      .connector = std::move(*connector),
  }};

  std::array<fuchsia_driver_framework::Offer, 1> offers{
      fdf::MakeOffer2<fuchsia_hardware_serialimpl::Service>(kSerialChildName),
  };
  zx::result child = AddChild(kSerialChildName, devfs_args, {}, offers);
  if (child.is_error()) {
    fdf::error("ftdi_uart: AddChild failed: {}", child);
    return child.take_error();
  }
  serial_child_controller_ = std::move(*child);

  // Queue initial bulk-IN read requests after all Start() steps have succeeded.
  {
    fbl::AutoLock lock(&mutex_);
    in_flight_requests_ += initial_reads.size();
    pending_usb_ops_++;
  }
  QueueRequestsUnlocked(std::move(initial_reads), bulk_in_addr_, read_complete_cb_);

  fdf::info("ftdi start successful");
  return zx::ok();
}

void FtdiDevice::Stop(fdf::StopCompleter completer) {
  std::optional<ReadCompleter::Async> read_completer;
  std::optional<WriteContext> write_context;
  bool has_i2c = false;
  uint8_t bulk_in_addr = 0;
  uint8_t bulk_out_addr = 0;
  bool has_usb = false;

  alive_->store(false);

  {
    fbl::AutoLock lock(&mutex_);
    stopping_ = true;
    read_completer_.swap(read_completer);
    write_context_.swap(write_context);
    bulk_in_addr = bulk_in_addr_;
    bulk_out_addr = bulk_out_addr_;
    has_usb = usb_client_.is_valid() && bulk_in_addr_ != 0 && bulk_out_addr_ != 0;
    if (ftdi_i2c_) {
      i2c_stopping_ = true;
      has_i2c = true;
    }
  }

  // Wake any synchronous FtdiSerial::Read() call blocked on serial_readable_.
  sync_completion_signal(&serial_readable_);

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
    ftdi_i2c_->ShutdownAsync();
  }

  if (has_usb) {
    usb_client_.CancelAll(bulk_in_addr);
    usb_client_.CancelAll(bulk_out_addr);
  }

  {
    fbl::AutoLock lock(&mutex_);
    if (in_flight_requests_ != 0 || pending_usb_ops_ != 0 || i2c_stopping_) {
      stop_completer_.emplace(std::move(completer));
      return;
    }
  }

  completer(zx::ok());
}

}  // namespace ftdi_serial

FUCHSIA_DRIVER_EXPORT2(ftdi_serial::FtdiDevice);
