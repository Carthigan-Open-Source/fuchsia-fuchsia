// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_SERIAL_DRIVERS_USB_CDC_ACM_USB_CDC_ACM_H_
#define SRC_DEVICES_SERIAL_DRIVERS_USB_CDC_ACM_USB_CDC_ACM_H_

#include <fidl/fuchsia.hardware.serialimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/stdcompat/span.h>
#include <lib/zx/result.h>
#include <zircon/types.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <optional>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/request-fidl.h>
#include <usb/usb.h>

namespace usb_cdc_acm_serial {

constexpr int32_t kReadRequestCount = 8;
constexpr int32_t kWriteRequestCount = 8;

constexpr uint32_t kDefaultBaudRate = 115200;
constexpr uint32_t kDefaultConfig = fuchsia_hardware_serialimpl::wire::kSerialDataBits8 |
                                    fuchsia_hardware_serialimpl::wire::kSerialStopBits1 |
                                    fuchsia_hardware_serialimpl::wire::kSerialParityNone;

constexpr uint32_t kUsbBufferSize = 2048;

constexpr uint32_t kUsbCdcAcmSetLineCoding = 0x20;
constexpr uint32_t kUsbCdcAcmGetLineCoding = 0x21;

class UsbCdcAcmDevice : public fdf::DriverBase2,
                        public fdf::WireServer<fuchsia_hardware_serialimpl::Device> {
 public:
  static constexpr char kDriverName[] = "usb-cdc-acm";

  UsbCdcAcmDevice() : fdf::DriverBase2(kDriverName) {}
  ~UsbCdcAcmDevice() override = default;

  // |fdf::DriverBase2|
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

 private:
  template <size_t Capacity>
  class VmoIdSet {
   public:
    void insert(uint64_t id) {
      if (contains(id) || count_ >= ids_.size()) {
        return;
      }
      ids_[count_++] = id;
    }

    bool erase(uint64_t id) {
      for (size_t i = 0; i < count_; ++i) {
        if (ids_[i] == id) {
          ids_[i] = ids_[--count_];
          return true;
        }
      }
      return false;
    }

    template <size_t OtherCapacity>
    void merge(VmoIdSet<OtherCapacity>& other) {
      for (uint64_t id : other) {
        insert(id);
      }
      other.clear();
    }

    void clear() { count_ = 0; }
    bool empty() const { return count_ == 0; }
    size_t size() const { return count_; }
    bool contains(uint64_t id) const {
      for (size_t i = 0; i < count_; ++i) {
        if (ids_[i] == id) {
          return true;
        }
      }
      return false;
    }

    const uint64_t* begin() const { return ids_.data(); }
    const uint64_t* end() const { return ids_.data() + count_; }

   private:
    std::array<uint64_t, Capacity> ids_{};
    size_t count_ = 0;
  };

  using InVmoIdSet = VmoIdSet<kReadRequestCount>;
  using OutVmoIdSet = VmoIdSet<kWriteRequestCount>;

  struct CompletedRead {
    usb::FidlRequest request;
    usb::MappedVmo mapped;
    size_t region_offset = 0;
    size_t transfer_size = 0;
  };

  struct WriteContext {
    WriteContext(WriteCompleter::Async completer, cpp20::span<const uint8_t> data,
                 size_t pending_requests)
        : completer(std::move(completer)), data(data), pending_requests(pending_requests) {}

    void Complete(fdf::Arena& arena) {
      completer.buffer(arena).Reply(zx::make_result(status));
      for (auto& cancel_completer : cancel_all_completers) {
        cancel_completer.buffer(arena).Reply();
      }
    }

    WriteCompleter::Async completer;
    cpp20::span<const uint8_t> data;
    size_t pending_requests;
    zx_status_t status = ZX_OK;
    bool saw_io_refused = false;
    OutVmoIdSet active_vmo_ids;
    size_t unrecoverable_vmo_count = 0;
    std::vector<CancelAllCompleter::Async> cancel_all_completers;
  };

  // fdf::WireServer<fuchsia_hardware_serialimpl::Device> implementations.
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

  void ReadComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void WriteComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void OnEndpointUnbind(const char* name, fidl::UnbindInfo info);

  static size_t CopyFromCompletedRead(const CompletedRead& entry, size_t request_offset,
                                      cpp20::span<uint8_t> buffer);
  static zx::result<> PrepareInRequest(usb::FidlRequest& request, usb::MappedVmo mapped);
  zx::result<> PrepareInRequest(usb::FidlRequest& request,
                                usb::EndpointClient<UsbCdcAcmDevice>& ep);
  static zx::result<cpp20::span<const uint8_t>> PrepareOutRequest(usb::FidlRequest& request,
                                                                  usb::MappedVmo mapped,
                                                                  cpp20::span<const uint8_t> data);
  zx::result<cpp20::span<const uint8_t>> PrepareOutRequest(usb::FidlRequest& request,
                                                           cpp20::span<const uint8_t> data);
  [[nodiscard]] static zx_status_t CancelEndpoint(usb::EndpointClient<UsbCdcAcmDevice>& ep,
                                                  const char* name, bool expected_teardown);

  struct DrainedBulkInState {
    std::deque<CompletedRead> buffered_reads;
    std::vector<usb::FidlRequest> stalled_reads;
  };
  DrainedBulkInState DrainBulkInStateLocked() __TA_REQUIRES(lock_);
  void ReturnBulkInState(DrainedBulkInState drained);
  static void ShutdownEndpoint(usb::EndpointClient<UsbCdcAcmDevice>& ep, const char* name);
  void FinishWriteContextLocked(std::optional<WriteContext>& out_completed,
                                bool wait_for_stale_drain) __TA_REQUIRES(lock_);
  bool FinishStaleOutDrainIfCompleteLocked() __TA_REQUIRES(lock_);

  zx::result<> ClearEndpointHalt(uint8_t ep_addr);
  zx_status_t ConfigureDevice(uint32_t baud_rate, uint32_t flags);

  fbl::Mutex lock_;

  // USB connection (kept for EP0 control transfers and descriptor enumeration), endpoint
  // addresses, and current configuration.
  ddk::UsbProtocolClient usb_client_ = {};
  uint8_t bulk_in_addr_ = 0;
  uint8_t bulk_out_addr_ = 0;
  uint32_t baud_rate_ = 0;
  uint32_t config_flags_ = 0;
  uint16_t comm_intf_num_ = 0;

  bool stopping_ __TA_GUARDED(lock_) = false;
  bool endpoints_unbound_ __TA_GUARDED(lock_) = false;
  bool bulk_in_stall_pending_ __TA_GUARDED(lock_) = false;
  bool bulk_in_stall_cancel_sent_ __TA_GUARDED(lock_) = false;
  size_t in_flight_reads_ __TA_GUARDED(lock_) = 0;
  InVmoIdSet active_in_vmo_ids_ __TA_GUARDED(lock_);
  size_t pending_cancel_rearms_ __TA_GUARDED(lock_) = 0;
  std::vector<usb::FidlRequest> stalled_in_requests_ __TA_GUARDED(lock_);

  // Completed reads not yet read by the upper layer and offset into the front entry.
  std::deque<CompletedRead> completed_reads_queue_ __TA_GUARDED(lock_);
  size_t read_offset_ __TA_GUARDED(lock_) = 0;

  // SerialImpl port info and pending operations.
  fuchsia_hardware_serial::wire::SerialPortInfo serial_port_info_ __TA_GUARDED(lock_);
  std::optional<ReadCompleter::Async> read_completer_ __TA_GUARDED(lock_);

  std::vector<uint8_t> write_buffer_ __TA_GUARDED(lock_);
  std::optional<WriteContext> write_context_ __TA_GUARDED(lock_);
  OutVmoIdSet stale_out_vmo_ids_ __TA_GUARDED(lock_);
  size_t stale_unrecoverable_out_vmo_count_ __TA_GUARDED(lock_) = 0;
  bool pending_bulk_out_halt_clear_ __TA_GUARDED(lock_) = false;
  bool stale_out_drain_pending_ __TA_GUARDED(lock_) = false;

  fdf::ServerBindingGroup<fuchsia_hardware_serialimpl::Device> bindings_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> controller_;

  // Declared last so endpoint clients stop callbacks and unmap VMOs before driver state is
  // destroyed.
  usb::EndpointClient<UsbCdcAcmDevice> bulk_in_ep_{usb::EndpointType::BULK, this,
                                                   std::mem_fn(&UsbCdcAcmDevice::ReadComplete)};
  usb::EndpointClient<UsbCdcAcmDevice> bulk_out_ep_{usb::EndpointType::BULK, this,
                                                    std::mem_fn(&UsbCdcAcmDevice::WriteComplete)};
};

}  // namespace usb_cdc_acm_serial

#endif  // SRC_DEVICES_SERIAL_DRIVERS_USB_CDC_ACM_USB_CDC_ACM_H_
