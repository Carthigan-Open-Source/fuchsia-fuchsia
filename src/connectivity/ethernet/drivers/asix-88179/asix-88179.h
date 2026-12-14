// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_ETHERNET_DRIVERS_ASIX_88179_ASIX_88179_H_
#define SRC_CONNECTIVITY_ETHERNET_DRIVERS_ASIX_88179_ASIX_88179_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/operation/ethernet.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <zircon/types.h>

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <string_view>

#include <fbl/condition_variable.h>
#include <fbl/mutex.h>
#include <usb/request-cpp.h>
#include <usb/usb-request.h>
#include <usb/usb.h>

namespace eth {

constexpr size_t kReadRequestCount = 8;
constexpr size_t kWriteRequestCount = 8;
constexpr size_t kInterruptRequestCount = 1;
constexpr size_t kUsbBufferSize = 24576;
constexpr size_t kInterruptRequestSize = 8;
constexpr uint32_t kMtu = 1500;
constexpr size_t kMaxEthernetHeaderSize = 26;
constexpr int32_t kMaxMulticastFilterAddress = 32;
constexpr size_t kMulticastFilterNBytes = 8;

/*
 * The constants are determined based on Pluggable gigabit Ethernet adapter(Model: USBC-E1000),
 * connected on pixelbook. At times, the device returns NRDY token when it is unable to match the
 * pace of the client driver but does not recover by sending a ERDY token within the controller's
 * time limit. kEthernetInitialTransmitDelay helps us avoid getting into this situation by adding
 * a delay at the beginning.
 */
constexpr uint64_t kEthernetMaxTransmitDelay = 100;
constexpr uint64_t kEthernetMaxReceiveDelay = 100;
constexpr uint64_t kEthernetTransmitDelay = 10;
constexpr uint64_t kEthernetReceiveDelay = 10;
constexpr uint64_t kEthernetInitialTransmitDelay = 15;
constexpr uint64_t kEthernetInitialReceiveDelay = 0;

class Asix88179Ethernet : public fdf::DriverBase2,
                          public ddk::EthernetImplProtocol<Asix88179Ethernet> {
 public:
  static constexpr std::string_view kDriverName = "asix-88179";
  static constexpr std::string_view kChildNodeName = "ax88179";

  Asix88179Ethernet() : fdf::DriverBase2(kDriverName) {}
  ~Asix88179Ethernet() override = default;

  Asix88179Ethernet(const Asix88179Ethernet&) = delete;
  Asix88179Ethernet(Asix88179Ethernet&&) = delete;
  Asix88179Ethernet& operator=(const Asix88179Ethernet&) = delete;
  Asix88179Ethernet& operator=(Asix88179Ethernet&&) = delete;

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
                                   size_t data_size);
  void EthernetImplGetBti(zx::bti* bti) { bti->reset(); }

  uint64_t rx_endpoint_delay() const { return rx_endpoint_delay_.load(std::memory_order_relaxed); }
  uint64_t tx_endpoint_delay() const { return tx_endpoint_delay_.load(std::memory_order_relaxed); }

 private:
  zx_status_t InitializeRegisters();

  template <typename T>
  zx_status_t ReadMac(uint8_t register_address, T* data) TA_REQ(control_mutex_);

  template <typename T>
  zx_status_t WriteMac(uint8_t register_address, const T& data) TA_REQ(control_mutex_);

  zx_status_t ReadPhy(uint8_t register_address, uint16_t* data) TA_REQ(control_mutex_);

  zx_status_t WritePhy(uint8_t register_address, uint16_t data) TA_REQ(control_mutex_);

  zx_status_t ConfigureBulkIn(uint8_t usb_mode, uint8_t link_speed) TA_REQ(control_mutex_);

  zx_status_t ConfigureMediumMode() TA_REQ(control_mutex_);

  void Receive(usb::Request<>& request);

  void NotifyOfflineOnTerminalInterrupt();

  bool HandleRecoverableTransferError(const char* tag, uint8_t ep_addr, zx_status_t response_status,
                                      std::atomic<uint64_t>* delay_us = nullptr,
                                      uint64_t delay_step = 0, uint64_t max_delay = 0);

  zx_status_t RequestAppend(usb::Request<>& request, const eth::BorrowedOperation<>& netbuf);

  void QueueInterruptRequests();

  void ReadComplete(usb_request_t* usb_request);

  void WriteComplete(usb_request_t* usb_request);

  void InterruptComplete(usb_request_t* usb_request);

  void TakeStopCompleterIfDrainedLocked(std::optional<fdf::StopCompleter>& out) TA_REQ(lock_);

  zx_status_t TwiddleRcrBit(uint16_t bit, bool on) TA_REQ(control_mutex_);

  zx_status_t SetPromisc(bool on) TA_REQ(control_mutex_);

  zx_status_t SetMulticastPromisc(bool on) TA_REQ(control_mutex_);

  static void SetFilterBit(const uint8_t* mac, uint8_t* filter);

  zx_status_t SetMulticastFilter(int32_t n_addresses, const uint8_t* address_bytes,
                                 size_t address_size) TA_REQ(control_mutex_);

  template <uint8_t N>
  void DumpRegister(const char* name, uint8_t register_address) TA_REQ(control_mutex_);

  void DumpRegs() TA_REQ(control_mutex_);

  usb::UsbDevice usb_;
  size_t parent_req_size_ = 0;

  std::array<uint8_t, ETH_MAC_SIZE> mac_addr_ = {};
  uint8_t bulk_in_address_ = 0;
  uint8_t bulk_out_address_ = 0;
  uint8_t interrupt_address_ = 0;

  // Declare banjo_server_ before device_server_ so device_server_ tears down first in reverse
  // destruction order while banjo_server_ is still alive.
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_ETHERNET_IMPL, this, &ethernet_impl_protocol_ops_};
  compat::DeviceServer device_server_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> child_;

  // Serializes blocking USB control transfers (ConfigureMediumMode, SetParam, DumpRegs) outside
  // the data-path mutex.
  // Lock ordering: ethernet_mutex_ -> control_mutex_ -> lock_.
  fbl::Mutex control_mutex_;
  bool multicast_filter_overflow_ TA_GUARDED(control_mutex_) = false;

  // Intentionally held across ifc_.Recv/ifc_.Status upcalls so EthernetImplStop synchronizes with
  // active upcalls; EthernetImplQueueTx and EthernetImplSetParam never acquire ethernet_mutex_,
  // allowing re-entrant TX from RX callbacks without deadlock.
  fbl::Mutex ethernet_mutex_;
  ddk::EthernetIfcProtocolClient ifc_ TA_GUARDED(ethernet_mutex_);

  fbl::Mutex lock_;
  bool online_ TA_GUARDED(lock_) = false;
  bool unbound_ TA_GUARDED(lock_) = false;

  usb::RequestPool<> free_read_pool_ TA_GUARDED(lock_);
  usb::RequestPool<> free_write_pool_ TA_GUARDED(lock_);
  usb::RequestPool<> free_interrupt_pool_ TA_GUARDED(lock_);

  // List of requests that have pending data. Used to buffer data if a USB transaction is in
  // flight. Additional data must be appended to the tail of the list, or if that's full, a
  // request from free_write_pool_ must be added to the list.
  usb::RequestQueue<> pending_usb_transmit_queue_ TA_GUARDED(lock_);
  eth::BorrowedOperationQueue<> pending_netbuf_queue_ TA_GUARDED(lock_);

  size_t in_flight_requests_ TA_GUARDED(lock_) = 0;
  size_t write_requests_in_flight_ TA_GUARDED(lock_) = 0;
  size_t requeues_in_progress_ TA_GUARDED(lock_) = 0;
  fbl::ConditionVariable requeues_done_;
  size_t tx_completions_in_progress_ TA_GUARDED(lock_) = 0;
  fbl::ConditionVariable tx_completions_done_;
  std::optional<fdf::StopCompleter> stop_completer_ TA_GUARDED(lock_);

  // Wait time in microseconds between consecutive recv/transmit requests.
  std::atomic<uint64_t> rx_endpoint_delay_{kEthernetInitialReceiveDelay};
  std::atomic<uint64_t> tx_endpoint_delay_{kEthernetInitialTransmitDelay};
};

}  // namespace eth

#endif  // SRC_CONNECTIVITY_ETHERNET_DRIVERS_ASIX_88179_ASIX_88179_H_
