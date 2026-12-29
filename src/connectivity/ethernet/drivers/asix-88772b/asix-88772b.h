// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_ETHERNET_DRIVERS_ASIX_88772B_ASIX_88772B_H_
#define SRC_CONNECTIVITY_ETHERNET_DRIVERS_ASIX_88772B_ASIX_88772B_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/operation/ethernet.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <lib/zx/result.h>
#include <zircon/types.h>

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <optional>
#include <span>
#include <vector>

#include <fbl/condition_variable.h>
#include <fbl/mutex.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/request-fidl.h>

// clang-format off

#define ASIX_VID 0x0B95
#define ASIX_PID 0x772B

// Vendor control requests
#define ASIX_REQ_SRAM_READ              0x02
#define ASIX_REQ_SRAM_WRITE             0x03
#define ASIX_REQ_SW_SERIAL_MGMT_CTRL    0x06
#define ASIX_REQ_PHY_READ               0x07
#define ASIX_REQ_PHY_WRITE              0x08
#define ASIX_REQ_SW_SERIAL_MGMT_STATUS  0x09
#define ASIX_REQ_HW_SERIAL_MGMT_CTRL    0x0A
#define ASIX_REQ_SROM_READ              0x0B
#define ASIX_REQ_SROM_WRITE             0x0C
#define ASIX_REQ_SROM_WRITE_ENABLE      0x0D
#define ASIX_REQ_SROM_WRITE_DISABLE     0x0E
#define ASIX_REQ_RX_CONTROL_READ        0x0F
#define ASIX_REQ_RX_CONTROL_WRITE       0x10
#define ASIX_REQ_IPG_READ               0x11
#define ASIX_REQ_IPG_WRITE              0x12
#define ASIX_REQ_NODE_ID_READ           0x13
#define ASIX_REQ_NODE_ID_WRITE          0x14
#define ASIX_REQ_MULTI_FIBER_READ       0x15
#define ASIX_REQ_MULTI_FIBER_WRITE      0x16
#define ASIX_REQ_TEST                   0x17
#define ASIX_REQ_PHY_ADDR               0x19
#define ASIX_REQ_MEDIUM_STATUS          0x1A
#define ASIX_REQ_MEDIUM_MODE            0x1B
#define ASIX_REQ_MONITOR_MODE_STATUS    0x1C
#define ASIX_REQ_MONITOR_MODE           0x1D
#define ASIX_REQ_GPIOS_STATUS           0x1E
#define ASIX_REQ_GPIOS                  0x1F
#define ASIX_REQ_SW_RESET               0x20
#define ASIX_REQ_SW_PHY_SELECT_STATUS   0x21
#define ASIX_REQ_SW_PHY_SELECT          0x22

// GPIOs
#define ASIX_GPIO_GPO0EN    0x01
#define ASIX_GPIO_GPO_0     0x02
#define ASIX_GPIO_GPO1EN    0x04
#define ASIX_GPIO_GPO_1     0x08
#define ASIX_GPIO_GPO2EN    0x10
#define ASIX_GPIO_GPO_2     0x20
#define ASIX_GPIO_RSE       0x80

// PHY registers
#define ASIX_PHY_BMCR       0
#define ASIX_PHY_BMSR       1
#define ASIX_PHY_PHYIDR1    2
#define ASIX_PHY_PHYIDR2    3
#define ASIX_PHY_ANAR       4
#define ASIX_PHY_ANLPAR     5
#define ASIX_PHY_ANER       6

// Reset register bits
#define ASIX_RESET_RR       0x01
#define ASIX_RESET_RT       0x02
#define ASIX_RESET_PRTE     0x04
#define ASIX_RESET_PRL      0x08
#define ASIX_RESET_BZ       0x10
#define ASIX_RESET_IPRL     0x20
#define ASIX_RESET_IPPD     0x40

// RX control bits
#define ASIX_RX_CTRL_PRO        0x01
#define ASIX_RX_CTRL_AMALL      0x02
#define ASIX_RX_CTRL_SEP        0x04
#define ASIX_RX_CTRL_AB         0x08
#define ASIX_RX_CTRL_AM         0x10
#define ASIX_RX_CTRL_AP         0x20
#define ASIX_RX_CTRL_S0         0x80

// IPG register defaults
#define ASIX_IPG_DEFAULT        0x15
#define ASIX_IPG1_DEFAULT       0x0C
#define ASIX_IPG2_DEFAULT       0x12

// Medium mode bits
#define ASIX_MEDIUM_MODE_GM     (1 << 0)
#define ASIX_MEDIUM_MODE_FD     (1 << 1)
#define ASIX_MEDIUM_MODE_AC     (1 << 2)
#define ASIX_MEDIUM_MODE_EN125  (1 << 3)
#define ASIX_MEDIUM_MODE_RFC    (1 << 4)
#define ASIX_MEDIUM_MODE_TFC    (1 << 5)
#define ASIX_MEDIUM_MODE_JFE    (1 << 6)
#define ASIX_MEDIUM_MODE_PF     (1 << 7)
#define ASIX_MEDIUM_MODE_RE     (1 << 8)
#define ASIX_MEDIUM_MODE_PS     (1 << 9)
#define ASIX_MEDIUM_MODE_JE     (1 << 10)
#define ASIX_MEDIUM_MODE_SBP    (1 << 11)
#define ASIX_MEDIUM_MODE_SM     (1 << 12)

// clang-format on

namespace asix_88772b {

constexpr size_t kReadReqCount = 8;
constexpr size_t kWriteReqCount = 4;
constexpr size_t kIntrReqCount = 4;
constexpr size_t kUsbBufInSize = 16384;
constexpr size_t kUsbBufOutSize = 2048;
constexpr size_t kIntrReqSize = 8;
constexpr size_t kEthHeaderSize = 4;
constexpr uint32_t kEthMtu = 1500;

constexpr uint64_t kEthernetMaxTransmitDelay = 100;
constexpr uint64_t kEthernetMaxRecvDelay = 100;
constexpr uint64_t kEthernetTransmitDelay = 10;
constexpr uint64_t kEthernetRecvDelay = 10;
constexpr uint64_t kEthernetInitialTransmitDelay = 0;
constexpr uint64_t kEthernetInitialRecvDelay = 0;

class Ax88772b : public fdf::DriverBase2, public ddk::EthernetImplProtocol<Ax88772b> {
 public:
  static constexpr std::string_view kDriverName = "asix-88772b";
  static constexpr std::string_view kChildNodeName = "ax88772b";

  Ax88772b() : fdf::DriverBase2(kDriverName) {}
  ~Ax88772b() override = default;

  // fdf::DriverBase2 implementation.
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // ZX_PROTOCOL_ETHERNET_IMPL ops.
  [[nodiscard]] zx_status_t EthernetImplQuery(uint32_t options, ethernet_info_t* info);
  void EthernetImplStop();
  [[nodiscard]] zx_status_t EthernetImplStart(const ethernet_ifc_protocol_t* ifc);
  void EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                           ethernet_impl_queue_tx_callback completion_cb, void* cookie);
  [[nodiscard]] zx_status_t EthernetImplSetParam(uint32_t param, int32_t value, const uint8_t* data,
                                                 size_t data_size);
  void EthernetImplGetBti(zx::bti* bti) { bti->reset(); }

  uint64_t rx_endpoint_delay() const { return rx_endpoint_delay_.load(std::memory_order_relaxed); }
  uint64_t tx_endpoint_delay() const { return tx_endpoint_delay_.load(std::memory_order_relaxed); }

 private:
  [[nodiscard]] zx_status_t ControlOut(uint8_t request, uint16_t value, uint16_t index);
  [[nodiscard]] zx_status_t ControlIn(uint8_t request, uint16_t value, uint16_t index,
                                      std::span<uint8_t> read_buffer);
  [[nodiscard]] zx_status_t ResetEndpoint(uint8_t ep_addr);
  [[nodiscard]] zx_status_t SetValue(uint8_t request, uint16_t value);
  [[nodiscard]] zx_status_t GetValue(uint8_t request, uint16_t* value_addr);
  [[nodiscard]] zx_status_t MdioRead(uint8_t offset, uint16_t* value);
  [[nodiscard]] zx_status_t WaitForPhy();
  [[nodiscard]] zx_status_t InitHardware();
  [[nodiscard]] zx_status_t SetPromisc(bool on) __TA_REQUIRES(control_mutex_);

  zx::result<> PrepareInRequest(usb::FidlRequest& request, usb::EndpointClient<Ax88772b>& ep,
                                size_t expected_size);
  [[nodiscard]] zx_status_t PrepareTxRequest(usb::FidlRequest& request,
                                             const ethernet_netbuf_t* netbuf);
  void TransmitAndDrain(usb::FidlRequest request, eth::BorrowedOperation<> op);
  void Recv(const usb::FidlRequest& request, size_t transfer_size);
  void QueueInterruptRequests();
  void OnEndpointUnbind(const char* name, fidl::UnbindInfo info);

  void HandleReadCompletion(fuchsia_hardware_usb_endpoint::Completion completion);
  void HandleWriteCompletion(fuchsia_hardware_usb_endpoint::Completion completion);
  void HandleInterruptCompletion(fuchsia_hardware_usb_endpoint::Completion completion);

  void ReadComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void WriteComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void InterruptComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  void FinishRequeue(size_t count);
  void TakeStopCompleterIfDrainedLocked(std::optional<fdf::StopCompleter>& out)
      __TA_REQUIRES(mutex_);

  fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_;

  uint8_t phy_id_ = 0;
  std::array<uint8_t, ETH_MAC_SIZE> mac_addr_ = {};
  uint8_t bulk_in_addr_ = 0;
  uint8_t bulk_out_addr_ = 0;
  uint8_t intr_addr_ = 0;

  // Declare banjo_server_ before device_server_ so device_server_ tears down first in reverse
  // destruction order while banjo_server_ is still alive.
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_ETHERNET_IMPL, this, &ethernet_impl_protocol_ops_};
  compat::DeviceServer device_server_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> child_;

  // Serializes blocking USB control transfers (such as SetPromisc) outside the data-path mutex.
  fbl::Mutex control_mutex_;

  // Intentionally held across ethernet_ifc_recv/ethernet_ifc_status upcalls so EthernetImplStop
  // synchronizes with active upcalls; EthernetImplQueueTx and EthernetImplSetParam never acquire
  // ethernet_mutex_, allowing re-entrant TX from RX callbacks without deadlock.
  // Lock ordering: ethernet_mutex_ must be acquired before mutex_ when both are held.
  fbl::Mutex ethernet_mutex_;
  ethernet_ifc_protocol_t ethernet_ifc_ __TA_GUARDED(ethernet_mutex_) = {};

  fbl::Mutex mutex_;
  std::array<uint8_t, kIntrReqSize> status_ __TA_GUARDED(mutex_) = {};
  bool online_ __TA_GUARDED(mutex_) = false;
  bool started_ __TA_GUARDED(mutex_) = false;
  bool unbound_ __TA_GUARDED(mutex_) = false;
  bool tx_submitting_ __TA_GUARDED(mutex_) = false;
  bool endpoints_unbound_ __TA_GUARDED(mutex_) = false;
  bool tx_aborted_ __TA_GUARDED(mutex_) = false;

  eth::BorrowedOperationQueue<> pending_tx_queue_ __TA_GUARDED(mutex_);

  size_t requeues_in_progress_ __TA_GUARDED(mutex_) = 0;
  fbl::ConditionVariable requeues_done_;
  size_t tx_completions_in_progress_ __TA_GUARDED(mutex_) = 0;
  fbl::ConditionVariable tx_completions_done_;
  size_t control_ops_in_progress_ __TA_GUARDED(mutex_) = 0;
  std::optional<fdf::StopCompleter> stop_completer_ __TA_GUARDED(mutex_);

  std::atomic<uint64_t> rx_endpoint_delay_{kEthernetInitialRecvDelay};
  std::atomic<uint64_t> tx_endpoint_delay_{kEthernetInitialTransmitDelay};

  // Declare EndpointClients last so their destructors disable and drain callbacks before driver
  // state (mutexes, queues, and counters) is destroyed.
  usb::EndpointClient<Ax88772b> bulk_in_ep_{usb::EndpointType::BULK, this,
                                            std::mem_fn(&Ax88772b::ReadComplete)};
  usb::EndpointClient<Ax88772b> bulk_out_ep_{usb::EndpointType::BULK, this,
                                             std::mem_fn(&Ax88772b::WriteComplete)};
  usb::EndpointClient<Ax88772b> intr_ep_{usb::EndpointType::INTERRUPT, this,
                                         std::mem_fn(&Ax88772b::InterruptComplete)};
};

}  // namespace asix_88772b

#endif  // SRC_CONNECTIVITY_ETHERNET_DRIVERS_ASIX_88772B_ASIX_88772B_H_
