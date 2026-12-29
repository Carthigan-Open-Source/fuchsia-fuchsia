// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BLOCK_DRIVERS_USB_MASS_STORAGE_USB_MASS_STORAGE_H_
#define SRC_DEVICES_BLOCK_DRIVERS_USB_MASS_STORAGE_USB_MASS_STORAGE_H_

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <inttypes.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/fit/function.h>
#include <lib/scsi/block-device.h>
#include <lib/scsi/controller.h>
#include <lib/sync/completion.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <zircon/assert.h>

#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <vector>

#include <fbl/array.h>
#include <fbl/condition_variable.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/ums.h>

namespace ums {

// Abstract waiter class for waiting on a sync_completion_t.
// This is necessary to allow injection of a timer by a test
// into the UsbMassStorageDevice class, allowing for a simulated clock.
class WaiterInterface : public fbl::RefCounted<WaiterInterface> {
 public:
  virtual zx_status_t Wait(sync_completion_t* completion, zx_duration_t duration) = 0;
  virtual ~WaiterInterface() = default;
};

// struct representing a pending block request for a logical unit
struct Transaction {
  scsi::ScsiRequest request;
  uint8_t lun;
};

class UsbMassStorageDevice : public fdf::DriverBase2, public scsi::Controller {
 public:
  static constexpr char kDriverName[] = "ums";

  explicit UsbMassStorageDevice() : fdf::DriverBase2(kDriverName) {}
  ~UsbMassStorageDevice() override = default;

  zx::result<> Start(fdf::DriverContext context) override;

  void Stop(fdf::StopCompleter completer) override;

  // scsi::Controller
  fidl::WireSyncClient<fuchsia_driver_framework::Node>& root_node() override { return root_node_; }
  std::string_view driver_name() const override { return name(); }
  const std::shared_ptr<fdf::Namespace>& driver_incoming() const override { return incoming_; }
  std::shared_ptr<fdf::OutgoingDirectory>& driver_outgoing() override { return outgoing(); }
  const std::optional<std::string>& driver_node_name() const override { return node_name_; }
  fdf::Logger& driver_logger() override { return logger(); }
  zx_status_t ExecuteCommandSync(uint8_t target, uint16_t lun, iovec cdb, bool is_write,
                                 iovec data) override;
  void ExecuteCommandsAsync(uint8_t target, uint16_t lun,
                            std::span<scsi::ScsiRequest> batch) override;

  // Performs the object initialization.
  zx_status_t Init();

  // Visible for testing.
  const std::vector<std::unique_ptr<scsi::BlockDevice>>& block_devs() const
      TA_NO_THREAD_SAFETY_ANALYSIS {
    return block_devs_;
  }
  size_t queued_txns_count() {
    std::lock_guard<std::mutex> l(queue_lock_);
    return queued_txns_.size();
  }
  bool is_dead() {
    std::lock_guard<std::mutex> l(queue_lock_);
    return dead_;
  }
  zx_status_t CheckLunsReady();
  void set_on_pre_shutdown(fit::function<void(uint8_t lun)> on_pre_shutdown) {
    on_pre_shutdown_ = std::move(on_pre_shutdown);
  }

  DISALLOW_COPY_ASSIGN_AND_MOVE(UsbMassStorageDevice);

 protected:
  const std::shared_ptr<fdf::Namespace>& incoming() const { return incoming_; }
  void set_waiter(fbl::RefPtr<WaiterInterface> waiter) { waiter_ = std::move(waiter); }
  void SignalTxnCompletion() {
    std::lock_guard<std::mutex> l(queue_lock_);
    sync_completion_signal(&txn_completion_);
  }
  size_t bulk_out_in_flight_count() { return bulk_out_.client.GetInFlightCount(); }

 private:
  static constexpr size_t kBulkBufferSize = size_t{64} * 1024;

  struct EndpointState {
    EndpointState(UsbMassStorageDevice* device,
                  usb::EndpointClient<UsbMassStorageDevice>::OnCompletionFuncType on_completion)
        : client(usb::EndpointType::BULK, device, on_completion) {}

    usb::EndpointClient<UsbMassStorageDevice> client;
    std::mutex lock;
    bool stopping TA_GUARDED(lock) = false;
    bool active TA_GUARDED(lock) = false;
    bool unbound TA_GUARDED(lock) = false;
    zx_status_t status TA_GUARDED(lock) = ZX_OK;
    size_t actual TA_GUARDED(lock) = 0;
    std::optional<usb::FidlRequest> completed_req TA_GUARDED(lock);
    sync_completion_t completion;
  };

  zx_status_t ClearEndpointHalt(uint8_t ep_addr);
  zx_status_t ResetEndpoint(uint8_t ep_addr);
  zx_status_t Reset();

  // Sends a Command Block Wrapper (command portion of request)
  // to a USB mass storage device.
  zx_status_t SendCbw(uint8_t lun, uint32_t transfer_length, uint8_t flags, uint8_t command_len,
                      const void* command);

  // Reads a Command Status Wrapper from a USB mass storage device
  // and validates that the command index in the response matches the index
  // in the previous request.
  zx_status_t ReadCsw(uint32_t* out_residue, bool retry = false);

  // Validates the command index and signature of a command status wrapper.
  csw_status_t VerifyCsw(const ums_csw_t& csw, uint32_t* out_residue);

  zx_status_t ReadSync(void* out_data, size_t transfer_length, size_t* out_actual = nullptr);

  zx_status_t DataTransfer(zx_handle_t vmo_handle, zx_off_t offset, size_t length,
                           uint8_t ep_address);
  zx_status_t DataTransferImmediate(std::span<const uint8_t> data);

  zx_status_t DoTransaction(scsi::ScsiRequest& req, uint8_t lun, std::string_view action);

  void WorkerLoop();

  zx_status_t SyncTransfer(
      EndpointState& ep, fit::inline_function<zx::result<>(usb::FidlRequest&), 64> prepare,
      fit::inline_function<zx_status_t(usb::FidlRequest&, size_t), 64> on_complete);
  void BulkInComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void BulkOutComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  static void HandleEndpointComplete(
      EndpointState& ep, std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  static void HandleEndpointUnbind(EndpointState& ep);
  void CancelEndpoints();
  void CloseEndpoints();
  void ShutdownDevicesAndEndpoints();

  fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_;

  uint32_t tag_send_ = 0;  // next tag to send in CBW

  uint32_t tag_receive_ = 0;  // next tag we expect to receive in CSW

  uint8_t max_lun_ = 0;  // index of last logical unit

  uint32_t max_transfer_bytes_ =
      0;  // maximum transfer size reported by fuchsia.hardware.usb/Usb.GetMaxTransferSize()

  uint8_t interface_number_ = 0;

  // Dispatcher for processing queued block requests.
  fdf::Dispatcher worker_dispatcher_;
  // Signaled when worker_dispatcher_ is shut down.
  libsync::Completion worker_shutdown_completion_;

  // Dedicated dispatcher for USB EndpointClient callbacks so synchronous transfers on the
  // default dispatcher (Init / CheckLunsReady) and worker_dispatcher_ never deadlock.
  fdf::Dispatcher ep_dispatcher_;
  libsync::Completion ep_shutdown_completion_;

  uint8_t bulk_in_addr_ = 0;

  uint8_t bulk_out_addr_ = 0;

  size_t bulk_in_max_packet_ = 0;

  size_t bulk_out_max_packet_ = 0;

  size_t bulk_buf_size_ = 0;

  EndpointState bulk_in_{this, std::mem_fn(&UsbMassStorageDevice::BulkInComplete)};
  EndpointState bulk_out_{this, std::mem_fn(&UsbMassStorageDevice::BulkOutComplete)};

  fbl::RefPtr<WaiterInterface> waiter_;

  bool dead_ TA_GUARDED(queue_lock_) = false;

  // list of queued transactions
  std::deque<Transaction> queued_txns_ TA_GUARDED(queue_lock_);

  // Per-LUN flag indicating whether new requests for this LUN should be failed immediately
  // (e.g. while the LUN is shutting down or being torn down).
  std::vector<bool> fail_new_requests_ TA_GUARDED(queue_lock_);

  sync_completion_t txn_completion_;  // signals WorkerLoop when new txns are available
                                      // and when device is dead
  std::mutex queue_lock_;
  std::mutex luns_lock_;  // Synchronizes LUN lifecycle and guards block_devs_ against WorkerLoop.

  fit::function<void(uint8_t lun)> on_pre_shutdown_;

  std::shared_ptr<fdf::Namespace> incoming_;
  std::optional<std::string> node_name_;
  fidl::WireSyncClient<fuchsia_driver_framework::Node> parent_node_;
  fidl::WireSyncClient<fuchsia_driver_framework::Node> root_node_;
  fidl::WireSyncClient<fuchsia_driver_framework::NodeController> node_controller_;

  std::vector<std::unique_ptr<scsi::BlockDevice>> block_devs_ TA_GUARDED(luns_lock_);
};

}  // namespace ums

#endif  // SRC_DEVICES_BLOCK_DRIVERS_USB_MASS_STORAGE_USB_MASS_STORAGE_H_
