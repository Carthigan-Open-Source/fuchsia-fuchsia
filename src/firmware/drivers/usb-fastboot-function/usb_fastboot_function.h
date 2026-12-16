// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_FIRMWARE_DRIVERS_USB_FASTBOOT_FUNCTION_USB_FASTBOOT_FUNCTION_H_
#define SRC_FIRMWARE_DRIVERS_USB_FASTBOOT_FUNCTION_USB_FASTBOOT_FUNCTION_H_

#include <fidl/fuchsia.hardware.fastboot/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/fzl/owned-vmo-mapper.h>
#include <lib/inspect/cpp/inspect.h>
#include <zircon/compiler.h>

#include <usb-endpoint/usb-endpoint-client.h>
#include <usb-inspect/usb-inspect.h>
#include <usb/descriptors.h>

namespace usb_fastboot_function {
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

// Bulk request buffer size for endpoints without scatter-gather DMA support.
constexpr size_t kBulkRequestSize = 4ul * 1024;
// Multi-page bulk request buffer size for endpoints that advertise scatter-gather DMA support.
constexpr size_t kScatterGatherBulkRequestSize = 64ul * 1024;
constexpr size_t kPacketSize = 512;
constexpr size_t kMaxRequestCount = 16;

static_assert(kBulkRequestSize % kPacketSize == 0);
static_assert(kScatterGatherBulkRequestSize % kPacketSize == 0);

class UsbFastbootFunction
    : public fdf::DriverBase2,
      public fidl::WireServer<fuchsia_hardware_fastboot::FastbootImpl>,
      public fidl::Server<fuchsia_hardware_usb_function::UsbFunctionInterface> {
 public:
  UsbFastbootFunction() : fdf::DriverBase2("usb_fastboot") {}

  virtual ~UsbFastbootFunction() = default;

  // Driver lifecycle methods.
  inspect::ComponentInspector& inspector() { return *inspector_; }

  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // For inspect test.
  zx::vmo inspect_vmo() { return inspector().inspector().DuplicateVmo(); }
  usb_inspect::ThroughputTracker& GetThroughputTrackerForTesting() { return *throughput_tracker_; }

  // UsbFunctionInterface methods.
  void Control(ControlRequest& request, ControlCompleter::Sync& completer) override;
  void SetConfigured(SetConfiguredRequest& request,
                     SetConfiguredCompleter::Sync& completer) override;
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override;
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_usb_function::UsbFunctionInterface> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override;

  void Send(::fuchsia_hardware_fastboot::wire::FastbootImplSendRequest* request,
            SendCompleter::Sync& completer) override;
  void Receive(::fuchsia_hardware_fastboot::wire::FastbootImplReceiveRequest* request,
               ReceiveCompleter::Sync& completer) override;

  uint8_t bulk_out_addr() const { return descriptors_.bulk_out_ep.b_endpoint_address; }
  uint8_t bulk_in_addr() const { return descriptors_.bulk_in_ep.b_endpoint_address; }
  size_t bulk_out_request_size() const { return bulk_out_request_size_; }
  size_t bulk_in_request_size() const { return bulk_in_request_size_; }

 private:
  zx_status_t ConfigureEndpoints();
  zx_status_t DisableEndpoints();

  bool endpoints_enabled_ = false;
  std::atomic<bool> configured_ = false;

  std::optional<inspect::ComponentInspector> inspector_;
  inspect::Node inspect_node_;
  usb_inspect::EndpointInspect bulk_in_inspect_;
  usb_inspect::EndpointInspect bulk_out_inspect_;
  std::optional<usb_inspect::ThroughputTracker> throughput_tracker_;

  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunction> function_;

  size_t total_to_send_ = 0;
  size_t sent_size_ = 0;
  size_t queued_tx_size_ = 0;
  fzl::OwnedVmoMapper send_vmo_;
  std::optional<SendCompleter::Async> send_completer_;
  // In-direction (TX to host).
  usb::EndpointClient<UsbFastbootFunction> bulk_in_ep_{
      usb::EndpointType::BULK, this, std::mem_fn(&UsbFastbootFunction::TxBatchComplete)};
  size_t bulk_in_request_size_ = kBulkRequestSize;

  fzl::OwnedVmoMapper receive_vmo_;
  size_t received_size_ = 0;
  size_t requested_size_ = 0;
  size_t queued_rx_size_ = 0;
  std::optional<ReceiveCompleter::Async> receive_completer_;
  // Out-direction (RX from host).
  usb::EndpointClient<UsbFastbootFunction> bulk_out_ep_{
      usb::EndpointType::BULK, this, std::mem_fn(&UsbFastbootFunction::RxBatchComplete)};
  size_t bulk_out_request_size_ = kBulkRequestSize;

  fidl::ServerBindingGroup<fuchsia_hardware_fastboot::FastbootImpl> bindings_;

  // USB request completion callback methods.
  void RxComplete(fuchsia_hardware_usb_endpoint::Completion completion);
  void TxComplete(fuchsia_hardware_usb_endpoint::Completion completion);
  void RxBatchComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void TxBatchComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void CleanUpRx(zx_status_t status, usb::FidlRequest req);
  void CleanUpTx(zx_status_t status, usb::FidlRequest req);
  void QueueTx();
  void QueueRx();

  void CheckTeardownComplete();
  void CancelActiveTransfers();
  void CancelEndpointRequests();

  std::optional<fdf::StopCompleter> stop_completer_;
  std::optional<SetConfiguredCompleter::Async> set_configured_completer_;
  std::optional<SetConfiguredCompleter::Async> pending_configure_completer_;
  bool stopping_ = false;
  bool bulk_in_cancelled_ = false;
  bool bulk_out_cancelled_ = false;
  bool bulk_in_endpoint_dead_ = false;
  bool bulk_out_endpoint_dead_ = false;

  // USB Fastboot interface descriptor.
  struct {
    usb_interface_info_descriptor_t fastboot_intf;
    usb_endpoint_info_descriptor_t bulk_out_ep;
    usb_endpoint_info_descriptor_t bulk_in_ep;

    // Fastboot tool checks only up to `bNumInterfaces` of interfaces in each USB device's
    // descriptor to see if it supports fastboot. One issue is that `alternate` interfaces don't
    // count in  `bNumInterfaces`. But it will still be listed in device descriptors. That is, when
    // device has `alternate` interfaces, total number of interfaces in device descriptor is
    // greater than `bNumInterfaces`. Fastboot tool doesn't know to skip them and therefore might
    // miss some of the interfaces.
    //
    // This is the case when fastboot is used with CDC Ethernet, which has an `alternate` interface
    // causing the fastboot tool to miss the fastboot interface. Therefore, we add a placeholder
    // interface as a workaround to increase `bNumInterfaces` by 1 so that it can cover right
    // at `fastboot_intf`.
    //
    // This should be changed if/when the fastboot CLI logic (ffx and upstream fastboot tool) knows
    // how to handle interface alt-configs.
    usb_interface_info_descriptor_t placeholder_intf;
  } descriptors_ [[maybe_unused]] = {
      .fastboot_intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 0,  // set later
          .b_alternate_setting = 0,
          .b_num_endpoints = 2,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVendor),
          .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VendorSubclass::kAdbFastboot),
          .b_interface_protocol = fidl::ToUnderlying(fdescriptor::AdbFastbootProtocol::kFastboot),
          .i_interface = 0,
      },
      .bulk_out_ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0,  // set later during AllocEp
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = htole16(uint16_t{kPacketSize}),
          .b_interval = 0,
      },
      .bulk_in_ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0,  // set later during AllocEp
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = htole16(uint16_t{kPacketSize}),
          .b_interval = 0,
      },
      .placeholder_intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 0,
          .b_alternate_setting = 0,
          .b_num_endpoints = 0,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVendor),
          .b_interface_sub_class = 0,
          .b_interface_protocol = 0,
          .i_interface = 0,
      },
  };
};

}  // namespace usb_fastboot_function

#endif  // SRC_FIRMWARE_DRIVERS_USB_FASTBOOT_FUNCTION_USB_FASTBOOT_FUNCTION_H_
