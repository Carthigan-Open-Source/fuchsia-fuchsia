// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_SERIAL_DRIVERS_FTDI_FTDI_H_
#define SRC_DEVICES_SERIAL_DRIVERS_FTDI_FTDI_H_

#include <fidl/fuchsia.hardware.ftdi/cpp/wire.h>
#include <fidl/fuchsia.hardware.serialimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/devfs/cpp/connector.h>
#include <lib/fit/function.h>
#include <lib/stdcompat/span.h>
#include <lib/sync/completion.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <optional>
#include <unordered_set>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/request-fidl.h>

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

  size_t GetBulkInInFlightCountForTesting() { return bulk_in_ep_.GetInFlightCount(); }

  void SetOnReadCompleteForTesting(std::function<void()> cb) {
    fbl::AutoLock lock(&mutex_);
    on_read_complete_for_testing_ = std::move(cb);
  }

  void SetOnWriteCompleteForTesting(std::function<void()> cb) {
    fbl::AutoLock lock(&mutex_);
    on_write_complete_for_testing_ = std::move(cb);
  }

 private:
  static constexpr zx::duration kSerialReadWriteTimeout = zx::sec(1);

  enum class BulkInState : uint8_t {
    kActive,
    kStallDraining,
    kStallCancelSent,
    kClearingHalt,
    kHalted,
  };

  struct CompletedRead {
    usb::FidlRequest request;
    usb::MappedVmo mapped;
    // Offset and byte count of the serial payload inside |mapped| (after stripping the 2-byte FTDI
    // status header).
    size_t data_offset = 0;
    size_t data_size = 0;
  };

  struct WriteContext {
    WriteContext(WriteCompleter::Async completer, cpp20::span<const uint8_t> data,
                 std::vector<uint64_t> in_flight_vmo_ids)
        : completer(std::move(completer)),
          data(data),
          in_flight_vmo_ids(std::move(in_flight_vmo_ids)) {}

    size_t pending_requests() const { return in_flight_vmo_ids.size(); }

    bool EraseInFlight(uint64_t vmo_id) {
      auto it = std::ranges::find(in_flight_vmo_ids, vmo_id);
      if (it == in_flight_vmo_ids.end()) {
        return false;
      }
      in_flight_vmo_ids.erase(it);
      return true;
    }

    void Complete(fdf::Arena& arena) {
      completer.buffer(arena).Reply(zx::make_result(status));
      for (auto& cancel_completer : cancel_all_completers) {
        cancel_completer.buffer(arena).Reply();
      }
    }

    WriteCompleter::Async completer;
    cpp20::span<const uint8_t> data;
    std::vector<uint64_t> in_flight_vmo_ids;
    size_t malformed_completions = 0;
    bool cancel_issued = false;
    bool saw_io_refused = false;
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
  void ReadComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void WriteComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void OnEndpointUnbind(const char* name, fidl::UnbindInfo info);
  void FinishStop();

  // Copies payload bytes starting at |request_offset| into |buffer| and returns the number of bytes
  // copied.
  static size_t CopyFromCompletedRead(const CompletedRead& entry, size_t request_offset,
                                      cpp20::span<uint8_t> buffer);
  // Reads at most |len| bytes from |completed_reads_queue_|, returning consumed bulk-IN requests in
  // |to_requeue| (prepared for re-submission) or |to_return| (to be returned to the free pool).
  // Callers are responsible for updating |active_in_vmos_| and submitting |to_requeue| on the
  // driver dispatcher.
  size_t ReadAtMost(uint8_t* buffer, size_t len, std::vector<usb::FidlRequest>& to_requeue,
                    std::vector<usb::FidlRequest>& to_return) __TA_REQUIRES(mutex_);

  struct PreparedOutRequest {
    cpp20::span<const uint8_t> remaining;
    uint64_t vmo_id = 0;
  };

  static zx::result<> PrepareInRequest(usb::FidlRequest& request, usb::MappedVmo mapped);
  static zx::result<> PrepareInRequest(usb::FidlRequest& request,
                                       usb::EndpointClient<FtdiDevice>& ep);
  static zx::result<cpp20::span<const uint8_t>> PrepareOutRequest(usb::FidlRequest& request,
                                                                  usb::MappedVmo mapped,
                                                                  cpp20::span<const uint8_t> data);
  zx::result<PreparedOutRequest> PrepareOutRequest(usb::FidlRequest& request,
                                                   cpp20::span<const uint8_t> data);
  static zx::result<> CancelEndpoint(usb::EndpointClient<FtdiDevice>& ep, const char* name,
                                     bool expected_teardown);
  struct ActiveInVmo {
    uint64_t vmo_id = 0;
    bool expect_cancel_rearm = false;
  };

  struct VmoIdBatch {
    std::array<uint64_t, kReadReqCount> ids{};
    size_t count = 0;
    bool empty() const { return count == 0; }
  };

  class ActiveInVmoSet {
   public:
    bool empty() const { return size_ == 0; }
    size_t size() const { return size_; }
    void clear() { size_ = 0; }

    void Insert(uint64_t vmo_id, bool expect_cancel_rearm = false) {
      for (size_t i = 0; i < size_; ++i) {
        if (entries_[i].vmo_id == vmo_id) {
          entries_[i].expect_cancel_rearm = expect_cancel_rearm;
          return;
        }
      }
      ZX_DEBUG_ASSERT(size_ < entries_.size());
      if (size_ < entries_.size()) {
        entries_[size_++] = {.vmo_id = vmo_id, .expect_cancel_rearm = expect_cancel_rearm};
      }
    }

    bool Erase(uint64_t vmo_id, bool* out_expect_cancel_rearm = nullptr) {
      for (size_t i = 0; i < size_; ++i) {
        if (entries_[i].vmo_id == vmo_id) {
          if (out_expect_cancel_rearm != nullptr) {
            *out_expect_cancel_rearm = entries_[i].expect_cancel_rearm;
          }
          entries_[i] = entries_[--size_];
          return true;
        }
      }
      return false;
    }

    VmoIdBatch MarkExpectCancelRearm() {
      VmoIdBatch marked;
      for (size_t i = 0; i < size_; ++i) {
        if (!entries_[i].expect_cancel_rearm) {
          entries_[i].expect_cancel_rearm = true;
          marked.ids[marked.count++] = entries_[i].vmo_id;
        }
      }
      return marked;
    }

    void ClearExpectCancelRearm(const VmoIdBatch& batch) {
      for (size_t j = 0; j < batch.count; ++j) {
        for (size_t i = 0; i < size_; ++i) {
          if (entries_[i].vmo_id == batch.ids[j]) {
            entries_[i].expect_cancel_rearm = false;
            break;
          }
        }
      }
    }

    void MergeFrom(const ActiveInVmoSet& other) {
      for (size_t i = 0; i < other.size_; ++i) {
        Insert(other.entries_[i].vmo_id, other.entries_[i].expect_cancel_rearm);
      }
    }

   private:
    std::array<ActiveInVmo, kReadReqCount> entries_{};
    size_t size_ = 0;
  };

  zx::result<> ClearEndpointHalt(uint8_t ep_addr);
  void ClearBulkOutHalt();
  bool BulkInIsStallRecoveringLocked() const __TA_REQUIRES(mutex_) {
    return bulk_in_state_ == BulkInState::kStallDraining ||
           bulk_in_state_ == BulkInState::kStallCancelSent ||
           bulk_in_state_ == BulkInState::kClearingHalt;
  }
  bool HasNoPendingReadsLocked() const __TA_REQUIRES(mutex_) {
    if (bulk_in_state_ == BulkInState::kHalted) {
      return true;
    }
    return active_in_vmos_.empty() && resync_min_expected_responses_ == 0 &&
           pending_in_requeues_ == 0 && !BulkInIsStallRecoveringLocked();
  }
  VmoIdBatch TrackBulkInLocked(const std::vector<usb::FidlRequest>& reqs) __TA_REQUIRES(mutex_);
  void UntrackBulkInLocked(const VmoIdBatch& batch) __TA_REQUIRES(mutex_);
  void FinishWriteContextLocked(std::optional<WriteContext>& out_completed) __TA_REQUIRES(mutex_);
  void ResetTransferStateLocked(bool clear_in_tracking) __TA_REQUIRES(mutex_);
  bool FailStrandedReadsLocked(std::optional<ReadCompleter::Async>* out_completer)
      __TA_REQUIRES(mutex_);
  void HandleOutQueueFailureLocked(zx_status_t status, const std::vector<uint64_t>& vmo_ids,
                                   std::optional<WriteContext>& out_completed)
      __TA_REQUIRES(mutex_);
  bool HasPendingStaleOutLocked() const __TA_REQUIRES(mutex_) {
    return stale_out_vmo_ids_.size() > stale_out_malformed_count_;
  }
  void NormalizeStaleOutLocked() __TA_REQUIRES(mutex_) {
    if (stale_out_vmo_ids_.size() <= stale_out_malformed_count_) {
      stale_out_vmo_ids_.clear();
      stale_out_malformed_count_ = 0;
    }
  }
  void ClearStaleOutLocked() __TA_REQUIRES(mutex_) {
    stale_out_vmo_ids_.clear();
    stale_out_malformed_count_ = 0;
  }

  zx::result<> ControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index);
  zx_status_t SetBitMode(uint8_t line_mask, uint8_t mode);

  // Kept for EP0 control transfers, descriptor enumeration, endpoint resets, and endpoint
  // connections.
  fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_client_;

  uint16_t ftditype_ = 0;
  uint32_t baudrate_ = 0;
  uint16_t port_index_ = 1;
  uint8_t bulk_in_addr_ = 0;
  uint8_t bulk_out_addr_ = 0;

  fbl::Mutex mutex_ = {};

  bool stopping_ __TA_GUARDED(mutex_) = false;
  bool endpoints_unbound_ __TA_GUARDED(mutex_) = false;
  BulkInState bulk_in_state_ __TA_GUARDED(mutex_) = BulkInState::kActive;
  bool pending_bulk_out_halt_clear_ __TA_GUARDED(mutex_) = false;
  bool bulk_out_halted_ __TA_GUARDED(mutex_) = false;
  ActiveInVmoSet active_in_vmos_ __TA_GUARDED(mutex_);
  ActiveInVmoSet resync_in_vmos_ __TA_GUARDED(mutex_);
  size_t resync_min_expected_responses_ __TA_GUARDED(mutex_) = 0;
  size_t pending_in_requeues_ __TA_GUARDED(mutex_) = 0;

  // Completed reads not yet read by the upper layer and offset into the front entry's payload.
  std::deque<CompletedRead> completed_reads_queue_ __TA_GUARDED(mutex_);
  std::vector<usb::FidlRequest> stalled_in_requests_ __TA_GUARDED(mutex_);
  std::unordered_set<uint64_t> stale_out_vmo_ids_ __TA_GUARDED(mutex_);
  size_t stale_out_malformed_count_ __TA_GUARDED(mutex_) = 0;
  size_t read_offset_ __TA_GUARDED(mutex_) = 0;

  std::optional<ReadCompleter::Async> read_completer_ __TA_GUARDED(mutex_);

  std::vector<uint8_t> write_buffer_ __TA_GUARDED(mutex_);
  std::optional<WriteContext> write_context_ __TA_GUARDED(mutex_);

  fuchsia_hardware_serial::wire::SerialPortInfo serial_port_info_ __TA_GUARDED(mutex_);

  std::optional<fdf::StopCompleter> stop_completer_ __TA_GUARDED(mutex_);

  sync_completion_t serial_readable_;
  std::function<void()> on_read_complete_for_testing_ __TA_GUARDED(mutex_);
  std::function<void()> on_write_complete_for_testing_ __TA_GUARDED(mutex_);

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

  // Declared last so endpoint clients stop callbacks and unmap VMOs before driver state is
  // destroyed.
  usb::EndpointClient<FtdiDevice> bulk_in_ep_{usb::EndpointType::BULK, this,
                                              std::mem_fn(&FtdiDevice::ReadComplete)};
  usb::EndpointClient<FtdiDevice> bulk_out_ep_{usb::EndpointType::BULK, this,
                                               std::mem_fn(&FtdiDevice::WriteComplete)};
};

}  // namespace ftdi_serial

#endif  // SRC_DEVICES_SERIAL_DRIVERS_FTDI_FTDI_H_
