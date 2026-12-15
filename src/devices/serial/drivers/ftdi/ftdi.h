// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_SERIAL_DRIVERS_FTDI_FTDI_H_
#define SRC_DEVICES_SERIAL_DRIVERS_FTDI_FTDI_H_

#include <fidl/fuchsia.hardware.ftdi/cpp/wire.h>
#include <fidl/fuchsia.hardware.serialimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/devfs/cpp/connector.h>
#include <lib/fit/function.h>
#include <lib/stdcompat/span.h>
#include <lib/sync/completion.h>
#include <lib/zx/time.h>

#include <atomic>
#include <memory>
#include <optional>
#include <vector>

#include <fbl/mutex.h>
#include <usb/request-cpp.h>
#include <usb/usb-request.h>
#include <usb/usb.h>

namespace ftdi_mpsse {
class FtdiI2c;
}  // namespace ftdi_mpsse

namespace ftdi_serial {

constexpr uint16_t kFtdiTypeR = 0x0600;
constexpr uint16_t kFtdiTypeBm = 0x0400;
constexpr uint16_t kFtdiTypeAm = 0x0200;
constexpr uint16_t kFtdiType2232c = 0x0500;
constexpr uint16_t kFtdiType2232h = 0x0700;
constexpr uint16_t kFtdiType4232h = 0x0800;
constexpr uint16_t kFtdiType232h = 0x0900;

// Clock divisors.
constexpr uint32_t kFtdiTypeRDivisor = 16;
constexpr uint32_t kFtdiHClk = 120000000;
constexpr uint32_t kFtdiCClk = 48000000;

// Usb binding rules.
constexpr uint32_t kFtdiUsbVid = 0x0403;
constexpr uint32_t kFtdiUsb232rPid = 0x6001;
constexpr uint32_t kFtdiUsb2232Pid = 0x6010;
constexpr uint32_t kFtdiUsb232hPid = 0x6014;

// Buffer and queue sizing.
constexpr size_t kFtdiStatusSize = 2;
constexpr size_t kUsbBufSize = 2048;
constexpr size_t kReadReqCount = 8;
constexpr size_t kWriteReqCount = 4;

// Reset the port.
constexpr uint8_t kFtdiSioReset = 0;

// Set the modem control register.
constexpr uint8_t kFtdiSioModemCtrl = 1;

// Set flow control register.
constexpr uint8_t kFtdiSioSetFlowCtrl = 2;

// Set baud rate.
constexpr uint8_t kFtdiSioSetBaudrate = 3;

// Set the data characteristics of the port.
constexpr uint8_t kFtdiSioSetData = 4;

// Set the bitmode.
constexpr uint8_t kFtdiSioSetBitmode = 0x0B;

// Requests.
constexpr uint8_t kFtdiSioResetRequest = kFtdiSioReset;
constexpr uint8_t kFtdiSioSetBaudrateRequest = kFtdiSioSetBaudrate;
constexpr uint8_t kFtdiSioSetDataRequest = kFtdiSioSetData;
constexpr uint8_t kFtdiSioSetFlowCtrlRequest = kFtdiSioSetFlowCtrl;
constexpr uint8_t kFtdiSioSetModemCtrlRequest = kFtdiSioModemCtrl;
constexpr uint8_t kFtdiSioPollModemStatusRequest = 0x05;
constexpr uint8_t kFtdiSioSetEventCharRequest = 0x06;
constexpr uint8_t kFtdiSioSetErrorCharRequest = 0x07;
constexpr uint8_t kFtdiSioSetLatencyTimerRequest = 0x09;
constexpr uint8_t kFtdiSioGetLatencyTimerRequest = 0x0A;
constexpr uint8_t kFtdiSioSetBitmodeRequest = 0x0B;
constexpr uint8_t kFtdiSioReadPinsRequest = 0x0C;
constexpr uint8_t kFtdiSioReadEepromRequest = 0x90;
constexpr uint8_t kFtdiSioWriteEepromRequest = 0x91;
constexpr uint8_t kFtdiSioEraseEepromRequest = 0x92;

class FtdiSerial {
 public:
  virtual ~FtdiSerial() = default;

  // Synchronously read len bytes into buf.
  virtual zx_status_t Read(uint8_t* buf, size_t len) = 0;

  // Synchronously write len bytes from buf.
  virtual zx_status_t Write(uint8_t* buf, size_t len) = 0;
};

class FtdiDevice : public fdf::DriverBase2,
                   public fdf::WireServer<fuchsia_hardware_serialimpl::Device>,
                   public fidl::WireServer<fuchsia_hardware_ftdi::Device>,
                   public FtdiSerial {
 public:
  static constexpr char kDriverName[] = "ftdi";
  static constexpr char kSerialChildName[] = "ftdi-uart";
  static constexpr char kI2cChildName[] = "ftdi-i2c";

  FtdiDevice();
  ~FtdiDevice() override;

  // |fdf::DriverBase2|
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // |FtdiSerial::Read|
  zx_status_t Read(uint8_t* buf, size_t len) override;

  // |FtdiSerial::Write|
  zx_status_t Write(uint8_t* buf, size_t len) override;

  // |fidl::WireServer<fuchsia_hardware_ftdi::Device>|
  void CreateI2C(CreateI2CRequestView request, CreateI2CCompleter::Sync& completer) override;

  void SetSerialReadHooksForTesting(fit::closure on_wait, fit::function<void(zx_status_t)> on_exit);

 private:
  static constexpr zx::duration kSerialReadWriteTimeout = zx::sec(1);

  struct WriteContext {
    WriteContext(WriteCompleter::Async completer, cpp20::span<const uint8_t> data,
                 size_t pending_requests)
        : completer(std::move(completer)), data(data), pending_requests(pending_requests) {}

    void Complete(fdf::Arena& arena) {
      for (auto& cancel_completer : cancel_all_completers) {
        cancel_completer.buffer(arena).Reply();
      }
      completer.buffer(arena).Reply(zx::make_result(status));
    }

    WriteCompleter::Async completer;
    cpp20::span<const uint8_t> data;
    size_t pending_requests;
    zx_status_t status = ZX_OK;
    std::vector<CancelAllCompleter::Async> cancel_all_completers;
  };

  // |fdf::WireServer<fuchsia_hardware_serialimpl::Device>|
  void GetInfo(fdf::Arena& arena, GetInfoCompleter::Sync& completer) override;
  void Config(fuchsia_hardware_serialimpl::wire::DeviceConfigRequest* request, fdf::Arena& arena,
              ConfigCompleter::Sync& completer) override;
  void Enable(fuchsia_hardware_serialimpl::wire::DeviceEnableRequest* request, fdf::Arena& arena,
              EnableCompleter::Sync& completer) override;
  void Read(fdf::Arena& arena, ReadCompleter::Sync& completer) override;
  void Write(fuchsia_hardware_serialimpl::wire::DeviceWriteRequest* request, fdf::Arena& arena,
             WriteCompleter::Sync& completer) override;
  void CancelAll(fdf::Arena& arena, CancelAllCompleter::Sync& completer) override;
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_serialimpl::Device> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override;

  void ServeFtdiDevfs(fidl::ServerEnd<fuchsia_hardware_ftdi::Device> server_end);

  zx_status_t Reset();
  zx_status_t SetBaudrate(uint32_t baudrate);
  zx_status_t CalcDividers(uint32_t* baudrate, uint32_t clock, uint32_t divisor,
                           uint16_t* integer_div, uint16_t* fraction_div);
  void WriteComplete(usb_request_t* request);
  void ReadComplete(usb_request_t* request);
  // Copies starting at request_offset bytes into request, and returns the number of bytes copied.
  static size_t CopyFromRequest(usb::Request<>& request, size_t request_offset,
                                cpp20::span<uint8_t> buffer);
  // The FIDL Read method reads as many bytes as possible. This helper reads at most len bytes,
  // returning any consumed USB read requests in |requeue_reqs| to be re-queued outside |mutex_|.
  size_t ReadAtMost(uint8_t* buffer, size_t len, std::vector<usb::Request<>>& requeue_reqs)
      __TA_REQUIRES(mutex_);
  // Copies as much data as possible into |req| and returns a subspan pointing to the remaining
  // data.
  static cpp20::span<const uint8_t> PrepareWriteRequest(cpp20::span<const uint8_t> data,
                                                        usb::Request<>& req);
  // Queues prepared USB requests outside |mutex_| while keeping Stop() gated on
  // |pending_usb_ops_| and re-canceling if Stop() or a write error raced with queuing.
  void QueueRequestsUnlocked(std::vector<usb::Request<>> requests, uint8_t ep_addr,
                             const usb_request_complete_callback_t& complete_cb);
  void ReleasePendingUsbOp(std::optional<fdf::StopCompleter>& out);
  void MaybeTakeStopCompleterLocked(std::optional<fdf::StopCompleter>& out) __TA_REQUIRES(mutex_);

  zx_status_t SetBitMode(uint8_t line_mask, uint8_t mode);

  ddk::UsbProtocolClient usb_client_ = {};

  uint16_t ftditype_ = 0;
  uint32_t baudrate_ = 0;
  uint16_t port_index_ = 1;

  size_t read_offset_ __TA_GUARDED(mutex_) = 0;

  size_t parent_req_size_ = 0;
  uint8_t bulk_in_addr_ = 0;
  uint8_t bulk_out_addr_ = 0;

  fbl::Mutex mutex_ = {};

  // Pool of free USB requests.
  usb::RequestQueue<> free_read_queue_ __TA_GUARDED(mutex_);
  usb::RequestQueue<> free_write_queue_ __TA_GUARDED(mutex_);
  // List of received packets not yet read by upper layer.
  usb::RequestQueue<> completed_reads_queue_ __TA_GUARDED(mutex_);

  std::optional<ReadCompleter::Async> read_completer_ __TA_GUARDED(mutex_);

  std::vector<uint8_t> write_buffer_ __TA_GUARDED(mutex_);
  std::optional<WriteContext> write_context_ __TA_GUARDED(mutex_);

  fuchsia_hardware_serial::wire::SerialPortInfo serial_port_info_ __TA_GUARDED(mutex_);

  bool stopping_ __TA_GUARDED(mutex_) = false;
  size_t in_flight_requests_ __TA_GUARDED(mutex_) = 0;
  size_t pending_usb_ops_ __TA_GUARDED(mutex_) = 0;
  bool i2c_stopping_ __TA_GUARDED(mutex_) = false;
  std::optional<fdf::StopCompleter> stop_completer_ __TA_GUARDED(mutex_);

  sync_completion_t serial_readable_;

  usb_request_complete_callback_t read_complete_cb_ = {
      .callback = [](void* ctx, usb_request_t* request) {
        static_cast<FtdiDevice*>(ctx)->ReadComplete(request);
      },
      .ctx = this,
  };
  usb_request_complete_callback_t write_complete_cb_ = {
      .callback = [](void* ctx, usb_request_t* request) {
        static_cast<FtdiDevice*>(ctx)->WriteComplete(request);
      },
      .ctx = this,
  };

  fdf::ServerBindingGroup<fuchsia_hardware_serialimpl::Device> bindings_;
  // Keep a client so that we can make synchronous Write() calls on ourself when requested by MPSSE.
  fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device> device_client_;

  driver_devfs::Connector<fuchsia_hardware_ftdi::Device> ftdi_devfs_connector_{
      fit::bind_member<&FtdiDevice::ServeFtdiDevfs>(this)};
  fidl::ServerBindingGroup<fuchsia_hardware_ftdi::Device> ftdi_bindings_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> serial_child_controller_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> i2c_child_controller_;

  fit::closure on_serial_read_wait_ __TA_GUARDED(mutex_);
  fit::function<void(zx_status_t)> on_serial_read_exit_ __TA_GUARDED(mutex_);

  std::shared_ptr<std::atomic<bool>> alive_ = std::make_shared<std::atomic<bool>>(true);
  std::unique_ptr<ftdi_mpsse::FtdiI2c> ftdi_i2c_;
};

}  // namespace ftdi_serial

#endif  // SRC_DEVICES_SERIAL_DRIVERS_FTDI_FTDI_H_
