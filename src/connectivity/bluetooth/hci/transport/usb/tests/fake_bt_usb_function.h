// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_TESTS_FAKE_BT_USB_FUNCTION_H_
#define SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_TESTS_FAKE_BT_USB_FUNCTION_H_

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/fit/function.h>
#include <lib/zx/result.h>

#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <optional>
#include <span>
#include <vector>

#include <usb-endpoint/usb-endpoint-client.h>

#include "src/connectivity/bluetooth/hci/transport/usb/tests/fake_bt_usb_constants.h"

namespace bt_transport_usb {

// Fake Bluetooth HCI USB peripheral function driver for usb-virtual-bus integration tests.
// Exposes Bluetooth Core Spec Vol 4 Part B Section 2.1.1 interfaces:
//   - Interface 0: Interrupt IN (HCI events), Bulk IN (ACL RX), Bulk OUT (ACL TX)
//   - Interface 1: Alt 0 (MPS=0) and Alt 1..4 with Isochronous IN/OUT (SCO RX/TX)
// Echoes EP0 HCI commands as Interrupt IN events, Bulk OUT ACL packets onto Bulk IN, and
// Isochronous OUT SCO packets onto Isochronous IN.
class FakeBtUsbFunction : public fdf::DriverBase2,
                          public fidl::Server<fuchsia_hardware_usb_function::UsbFunctionInterface> {
 public:
  static constexpr std::string_view kDriverName = "fake_bt_usb_function";

  FakeBtUsbFunction() : fdf::DriverBase2(kDriverName) {}

  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // fuchsia_hardware_usb_function::UsbFunctionInterface overrides.
  void Control(ControlRequest& request, ControlCompleter::Sync& completer) override;
  void SetConfigured(SetConfiguredRequest& request,
                     SetConfiguredCompleter::Sync& completer) override;
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override;
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_usb_function::UsbFunctionInterface> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override;

 private:
  std::vector<uint8_t> BuildDescriptors() const;
  zx::result<> ConfigureEndpoint(uint8_t addr, fuchsia_hardware_usb_descriptor::EndpointType type,
                                 uint16_t max_packet_size, uint8_t interval);
  zx::result<> DisableEndpoint(uint8_t addr, bool ignore_disconnect);
  void EnqueueTransition(fit::callback<void()> op);
  void FinishTransition();
  static void CancelEndpointsAsync(
      std::span<usb::EndpointClient<FakeBtUsbFunction>* const> endpoints,
      fit::callback<void()> on_done);
  static void QueueOutReads(usb::EndpointClient<FakeBtUsbFunction>& ep, size_t transfer_size);
  static void DrainPendingTx(usb::EndpointClient<FakeBtUsbFunction>& ep,
                             std::deque<std::vector<uint8_t>>& queue, size_t max_size);
  static void EnqueueTx(usb::EndpointClient<FakeBtUsbFunction>& ep,
                        std::deque<std::vector<uint8_t>>& queue, std::vector<uint8_t> data,
                        size_t max_size);
  void HandleInComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions,
                        usb::EndpointClient<FakeBtUsbFunction>& ep,
                        std::deque<std::vector<uint8_t>>& tx_queue, size_t max_size,
                        bool active) const;
  void HandleOutComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions,
                         usb::EndpointClient<FakeBtUsbFunction>& out_ep,
                         usb::EndpointClient<FakeBtUsbFunction>& echo_in_ep,
                         std::deque<std::vector<uint8_t>>& echo_tx_queue, size_t max_size,
                         bool active) const;

  void IntrInComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void BulkInComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void BulkOutComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void IsocInComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void IsocOutComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  // All unlocked mutable fields below are accessed exclusively on the driver's default
  // synchronized dispatcher (Start, Stop, UsbFunctionInterface handlers, EndpointClient
  // completions, and async CancelAll continuations all run on dispatcher()).
  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunction> function_;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_function::UsbFunctionInterface>> binding_;

  bool endpoints_initialized_ = false;
  bool stopping_ = false;
  bool transition_in_progress_ = false;
  std::deque<fit::callback<void()>> pending_transitions_;

  uint8_t hci_iface_ = 0;
  uint8_t sco_iface_ = 0;
  uint8_t intr_in_addr_ = 0;
  uint8_t bulk_in_addr_ = 0;
  uint8_t bulk_out_addr_ = 0;
  uint8_t isoc_in_addr_ = 0;
  uint8_t isoc_out_addr_ = 0;

  bool configured_ = false;
  bool sco_configured_ = false;
  uint8_t sco_alt_setting_ = 0;

  std::deque<std::vector<uint8_t>> pending_intr_tx_;
  std::deque<std::vector<uint8_t>> pending_bulk_tx_;
  std::deque<std::vector<uint8_t>> pending_isoc_tx_;

  // Declare EndpointClients last so destructors drain callbacks before driver state.
  usb::EndpointClient<FakeBtUsbFunction> intr_in_ep_{
      usb::EndpointType::INTERRUPT, this, std::mem_fn(&FakeBtUsbFunction::IntrInComplete)};
  usb::EndpointClient<FakeBtUsbFunction> bulk_in_ep_{
      usb::EndpointType::BULK, this, std::mem_fn(&FakeBtUsbFunction::BulkInComplete)};
  usb::EndpointClient<FakeBtUsbFunction> bulk_out_ep_{
      usb::EndpointType::BULK, this, std::mem_fn(&FakeBtUsbFunction::BulkOutComplete)};
  usb::EndpointClient<FakeBtUsbFunction> isoc_in_ep_{
      usb::EndpointType::ISOCHRONOUS, this, std::mem_fn(&FakeBtUsbFunction::IsocInComplete)};
  usb::EndpointClient<FakeBtUsbFunction> isoc_out_ep_{
      usb::EndpointType::ISOCHRONOUS, this, std::mem_fn(&FakeBtUsbFunction::IsocOutComplete)};
};

}  // namespace bt_transport_usb

#endif  // SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_TESTS_FAKE_BT_USB_FUNCTION_H_
