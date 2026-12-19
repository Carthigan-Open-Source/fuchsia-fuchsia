// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file

#ifndef SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_H_
#define SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/operation/ethernet.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <span>
#include <vector>

#include <fbl/condition_variable.h>
#include <fbl/mutex.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/request-fidl.h>

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm-lib.h"

namespace usb_cdc_ecm {

class UsbCdcEcm : public fdf::DriverBase2, public ddk::EthernetImplProtocol<UsbCdcEcm> {
 public:
  // Cap per-endpoint USB request counts at 64 to match usb::EndpointServer::kMaxRegisteredVmos
  // and Zircon's ZX_CHANNEL_MAX_MSG_HANDLES limit (and prevent small MTUs from exhausting VMO
  // handles or VMAR space).
  static constexpr size_t kMaxTxRequests = 64;
  static constexpr size_t kMaxRxRequests = 64;
  static_assert(kMaxTxRequests <= ZX_CHANNEL_MAX_MSG_HANDLES);
  static_assert(kMaxRxRequests <= ZX_CHANNEL_MAX_MSG_HANDLES);
  static_assert(kMaxTxRequests <= fuchsia_hardware_usb_endpoint::kVmoVectorMax);
  static_assert(kMaxTxRequests <= fuchsia_hardware_usb_endpoint::kRequestMax);
  static_assert(kMaxRxRequests <= fuchsia_hardware_usb_endpoint::kVmoVectorMax);
  static_assert(kMaxRxRequests <= fuchsia_hardware_usb_endpoint::kRequestMax);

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

  // Parses the USB descriptors, selects the data interface, and initializes FIDL endpoints and
  // request pools.
  zx_status_t Init();

  zx_status_t ControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index);
  zx_status_t ResetEndpoint(uint8_t ep_addr);
  zx_status_t SetInterface(uint8_t interface_number, uint8_t alt_setting);

  // Queues all available interrupt IN requests.
  void QueueInterruptRequests() __TA_EXCLUDES(mutex_, ethernet_mutex_);

  // Parses a completed CDC interrupt notification payload.
  void HandleInterrupt(std::span<const uint8_t> data) __TA_EXCLUDES(mutex_, ethernet_mutex_);

  // Resets the bulk TX endpoint, returning true on ZX_OK or ZX_ERR_INVALID_ARGS (when xHCI has
  // not marked it stalled).
  bool ResetTxEndpoint() __TA_EXCLUDES(mutex_, ethernet_mutex_);

  // Called when an EndpointClient channel unbinds.
  void OnEndpointUnbind(const char* name, fidl::UnbindInfo info)
      __TA_EXCLUDES(mutex_, ethernet_mutex_);

  zx_status_t SetPacketFilterMode(uint16_t mode, bool on)
      __TA_EXCLUDES(&mutex_, &ethernet_mutex_, &packet_filter_mutex_);

  zx_status_t PrepareTxRequest(usb::FidlRequest& request, const ethernet_netbuf_t* netbuf);

  // Prepares and queues |request| on |tx_ep_| under |mutex_|, preserving strict FIFO TX order
  // and preventing submissions from racing with ResetTxEndpoint() or Stop().
  zx_status_t SendRequestLocked(usb::FidlRequest request, const ethernet_netbuf_t* netbuf)
      __TA_REQUIRES(mutex_);

  // EndpointClient completion handlers (serialized on dispatcher()).
  void InterruptComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void ReadComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void WriteComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  // Pops all free RX requests from rx_ep_ into `out`, accounting for them in
  // rx_requests_in_flight_.
  void TakeRxRequestsLocked(std::vector<usb::FidlRequest>& out) __TA_REQUIRES(mutex_);

  // Marks link offline if all RX requests have been parked while still bound.
  void MarkOfflineIfRxExhaustedLocked(zx_status_t reason) __TA_REQUIRES(mutex_);

  void UpdateOnlineStatus(bool is_online) __TA_EXCLUDES(mutex_, ethernet_mutex_);

  // Prepares and queues `rx_to_queue` on dispatcher().
  void SubmitRxQueue(std::vector<usb::FidlRequest> rx_to_queue)
      __TA_EXCLUDES(mutex_, ethernet_mutex_);

  // Drains `pending_tx_queue_` using free requests from `tx_ep_` under `mutex_`, then invokes
  // netbuf completion callbacks outside locks, or completes pending TX operations with
  // ZX_ERR_UNAVAILABLE if `tx_aborted_` is set.
  void DrainPendingTx() __TA_EXCLUDES(mutex_, ethernet_mutex_);

  fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_;

  // Declare banjo_server_ before device_server_ so device_server_ tears down first in reverse
  // destruction order while banjo_server_ is still alive.
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_ETHERNET_IMPL, this, &ethernet_impl_protocol_ops_};
  compat::DeviceServer device_server_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> child_;

  // Driver/TX lock -- must be acquired before ethernet_mutex_ when both held.
  fbl::Mutex mutex_;

  // Ethernet lock -- must be acquired after mutex_ when both locks are held.
  fbl::Mutex ethernet_mutex_ __TA_ACQUIRED_AFTER(mutex_);
  ethernet_ifc_protocol_t ethernet_ifc_ __TA_GUARDED(ethernet_mutex_) = {};

  // Device attributes.
  MacAddress mac_addr_ = {};
  uint16_t mtu_ = 0;

  // Connection attributes.
  bool online_ __TA_GUARDED(ethernet_mutex_) = false;
  std::atomic<uint32_t> ds_bps_{0};
  std::atomic<uint32_t> us_bps_{0};

  // Endpoint metadata (populated during Init() before any transfers or EthernetImpl ops).
  uint8_t int_ep_addr_ = 0;
  uint16_t int_ep_max_packet_size_ = 0;
  uint8_t tx_ep_addr_ = 0;
  uint8_t rx_ep_addr_ = 0;

  // TX/RX/teardown state.
  eth::BorrowedOperationQueue<> pending_tx_queue_ __TA_GUARDED(mutex_);
  bool unbound_ __TA_GUARDED(mutex_) = false;
  bool endpoints_unbound_ __TA_GUARDED(mutex_) = false;
  // Latched once for the remaining driver lifetime on unrecoverable TX or reset errors; carrier
  // `online_` remains governed by RX and notifications.
  bool tx_aborted_ __TA_GUARDED(mutex_) = false;
  bool tx_reset_in_progress_ __TA_GUARDED(mutex_) = false;
  size_t rx_requests_in_flight_ __TA_GUARDED(mutex_) = 0;
  size_t tx_completions_in_progress_ __TA_GUARDED(mutex_) = 0;
  fbl::ConditionVariable tx_completions_done_;
  std::atomic<uint64_t> tx_endpoint_delay_{0};  // microseconds between transmit requests
  std::atomic<uint64_t> rx_endpoint_delay_{0};  // microseconds between recv requests
  // Serializes SetPacketFilterMode() ControlOut() calls and rx_packet_filter_
  // updates; never acquired together with mutex_ or ethernet_mutex_.
  mutable fbl::Mutex packet_filter_mutex_;
  uint16_t rx_packet_filter_ __TA_GUARDED(packet_filter_mutex_) = 0;
  uint8_t comm_intf_num_ = 0;

  // Declare EndpointClients last so their destructors disable and drain callbacks before driver
  // state (mutexes, queues, and counters) is destroyed.
  usb::EndpointClient<UsbCdcEcm> int_ep_{usb::EndpointType::INTERRUPT, this,
                                         std::mem_fn(&UsbCdcEcm::InterruptComplete)};
  usb::EndpointClient<UsbCdcEcm> rx_ep_{usb::EndpointType::BULK, this,
                                        std::mem_fn(&UsbCdcEcm::ReadComplete)};
  usb::EndpointClient<UsbCdcEcm> tx_ep_{usb::EndpointType::BULK, this,
                                        std::mem_fn(&UsbCdcEcm::WriteComplete)};
};

}  // namespace usb_cdc_ecm

#endif  // SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_H_
