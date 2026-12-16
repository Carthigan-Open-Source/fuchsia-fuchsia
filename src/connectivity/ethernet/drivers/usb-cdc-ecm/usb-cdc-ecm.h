// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file

#ifndef SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_H_
#define SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/request/c/banjo.h>
#include <lib/async/cpp/wait.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/operation/ethernet.h>
#include <lib/zx/event.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <optional>

#include <fbl/condition_variable.h>
#include <fbl/mutex.h>
#include <usb/usb.h>

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm-lib.h"
#include "usb/request-cpp.h"

namespace usb_cdc_ecm {

class UsbCdcEcm : public fdf::DriverBase2, public ddk::EthernetImplProtocol<UsbCdcEcm> {
 public:
  UsbCdcEcm() : fdf::DriverBase2("usb-cdc-ecm") {}
  ~UsbCdcEcm() override = default;

  // fdf::DriverBase2 implementation.
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // ZX_PROTOCOL_ETHERNET_IMPL ops.
  zx_status_t EthernetImplQuery(uint32_t options, ethernet_info_t* info);
  void EthernetImplStop();
  zx_status_t EthernetImplStart(const ethernet_ifc_protocol_t* ifc);
  void EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                           ethernet_impl_queue_tx_callback completion_cb, void* cookie);
  zx_status_t EthernetImplSetParam(uint32_t param, int32_t value, const uint8_t* data,
                                   size_t data_size)
      __TA_EXCLUDES(&mutex_, &ethernet_mutex_, &packet_filter_mutex_);
  void EthernetImplGetBti(zx::bti* bti) { bti->reset(); }

  uint32_t us_bps() const { return us_bps_.load(std::memory_order_relaxed); }
  uint32_t ds_bps() const { return ds_bps_.load(std::memory_order_relaxed); }
  // Returns the current RX/TX endpoint backoff delay in microseconds.
  uint64_t rx_endpoint_delay_for_testing() const {
    return rx_endpoint_delay_.load(std::memory_order_relaxed);
  }
  uint64_t tx_endpoint_delay_for_testing() const {
    return tx_endpoint_delay_.load(std::memory_order_relaxed);
  }

  // Thread-safe test hook.
  uint16_t rx_packet_filter_for_testing() const __TA_EXCLUDES(&packet_filter_mutex_);

 private:
  // Name of the child node this driver publishes the EthernetImpl protocol on.
  static constexpr std::string_view kChildNodeName = "usb-cdc-ecm";

  // Parses the USB descriptors and allocates the transfer buffers. Invoked from Start(), which
  // starts the interrupt handler only after everything else has succeeded.
  zx_status_t Init();

  // The scheduled interrupt task re-schedules itself unless canceled or other terminal error.
  void ScheduleInterruptTask(async_dispatcher_t* dispatcher);
  void TaskHandler(async_dispatcher_t* dispatcher, async::WaitBase* wait, zx_status_t status,
                   const zx_packet_signal_t* signal);
  zx::event int_event_;
  async::WaitMethod<UsbCdcEcm, &UsbCdcEcm::TaskHandler> int_wait_{this};

  // Interrupt handler function invoked by the interrupt handler thread. It receives the usb_request
  // it has to work on. If the response is less than the size of (usb_cdc_notification_t) the
  // interrupt is ignored.
  void HandleInterrupt(usb::Request<void>& request);

  // Resets the bulk TX endpoint, returning true on ZX_OK or
  // ZX_ERR_INVALID_ARGS (when xHCI has not marked it stalled).
  bool ResetTxEndpoint() __TA_EXCLUDES(mutex_, ethernet_mutex_);
  void InterruptComplete(usb_request_t* request);
  // Decrements in_flight_requests_ and returns stop_completer_ once the count reaches zero.
  std::optional<fdf::StopCompleter> TakeStopCompleterOnLastRequestLocked() __TA_REQUIRES(mutex_);

  zx_status_t SetPacketFilterMode(uint16_t mode, bool on)
      __TA_EXCLUDES(&mutex_, &ethernet_mutex_, &packet_filter_mutex_);

  // Returns with ZX_OK if its able to set the completion callback and queues the request
  // successfully. It returns with the appropriate error status otherwise.
  zx_status_t SendLocked(const eth::BorrowedOperation<void>& op) __TA_REQUIRES(mutex_);

  void UsbReadComplete(usb_request_t* request);
  void UsbWriteComplete(usb_request_t* request);

  // Moves all pooled RX requests into `out`, accounting for them as in-flight.
  void TakeRxRequestsLocked(usb::RequestQueue<void>* out) __TA_REQUIRES(mutex_);

  void UpdateOnlineStatus(bool is_online) __TA_EXCLUDES(mutex_, ethernet_mutex_);

  // Queues `rx_to_queue` outside locks and clears the
  // `rx_requeues_in_progress_` hold added when populating a non-empty queue.
  void SubmitRxQueue(usb::RequestQueue<void> rx_to_queue) __TA_EXCLUDES(mutex_, ethernet_mutex_);

  usb::UsbDevice usb_;

  // Serves the fuchsia.driver.compat/Device protocol so that the child node can retrieve the
  // EthernetImpl banjo protocol below.
  compat::DeviceServer device_server_;
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_ETHERNET_IMPL, this, &ethernet_impl_protocol_ops_};
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> child_;

  // Driver/TX lock -- must be acquired before ethernet_mutex_ when both held.
  fbl::Mutex mutex_;

  // Ethernet lock -- must be acquired after mutex_ when both locks are held.
  fbl::Mutex ethernet_mutex_ __TA_ACQUIRED_AFTER(mutex_);
  ethernet_ifc_protocol_t ethernet_ifc_ __TA_GUARDED(ethernet_mutex_) = {};

  // Device attributes
  MacAddress mac_addr_;
  uint16_t mtu_;

  // Connection attributes
  bool online_ __TA_GUARDED(ethernet_mutex_) = false;
  std::atomic<uint32_t> ds_bps_ = 0;
  std::atomic<uint32_t> us_bps_ = 0;

  // Interrupt handling
  std::optional<EcmEndpoint> int_endpoint_;
  std::optional<usb::Request<void>> interrupt_request_;
  sync_completion_t completion_;

  // Send context
  enum class TxResetState : uint8_t {
    kIdle,
    // Reset triggered by a TX stall (ZX_ERR_IO_REFUSED), or a sequential
    // follow-up stall reset promoted from kStallQueued.
    kInProgress,
    // Reset triggered only by ZX_ERR_IO_INVALID (endpoint not marked stalled
    // by xHCI).
    kNonStallInProgress,
    // ZX_ERR_IO_REFUSED arrived during kNonStallInProgress; run one sequential
    // stall reset before returning to kIdle and draining pending TX.
    kStallQueued,
  };

  std::optional<EcmEndpoint> tx_endpoint_;
  usb::RequestPool<void> tx_request_pool_ __TA_GUARDED(mutex_);
  eth::BorrowedOperationQueue<> pending_tx_queue_ __TA_GUARDED(mutex_);
  bool unbound_ __TA_GUARDED(mutex_) = false;
  // Latched once for the remaining driver lifetime on unrecoverable TX or reset
  // errors; carrier `online_` remains governed by RX and notifications.
  bool tx_aborted_ __TA_GUARDED(mutex_) = false;
  TxResetState tx_reset_state_ __TA_GUARDED(mutex_) = TxResetState::kIdle;
  size_t in_flight_requests_ __TA_GUARDED(mutex_) = 0;
  size_t rx_requests_in_flight_ __TA_GUARDED(mutex_) = 0;
  size_t rx_requeues_in_progress_ __TA_GUARDED(mutex_) = 0;
  fbl::ConditionVariable rx_requeues_done_;
  size_t tx_completions_in_progress_ __TA_GUARDED(mutex_) = 0;
  fbl::ConditionVariable tx_completions_done_;
  std::optional<fdf::StopCompleter> stop_completer_ __TA_GUARDED(mutex_);
  std::atomic<uint64_t> tx_endpoint_delay_ = 0;  // microseconds between transmit requests

  size_t parent_req_size_;

  // Receive context
  std::optional<EcmEndpoint> rx_endpoint_;
  usb::RequestPool<void> rx_request_pool_ __TA_GUARDED(mutex_);
  std::atomic<uint64_t> rx_endpoint_delay_ = 0;  // microseconds between recv requests
  // Serializes SetPacketFilterMode() ControlOut() calls and rx_packet_filter_
  // updates; never acquired together with mutex_ or ethernet_mutex_.
  mutable fbl::Mutex packet_filter_mutex_;
  uint16_t rx_packet_filter_ __TA_GUARDED(packet_filter_mutex_) = 0;
  uint8_t comm_intf_num_ = 0;
};

}  // namespace usb_cdc_ecm

#endif  // SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_H_
