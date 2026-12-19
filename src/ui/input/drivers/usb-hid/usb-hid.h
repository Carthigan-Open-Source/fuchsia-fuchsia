// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_INPUT_DRIVERS_USB_HID_USB_HID_H_
#define SRC_UI_INPUT_DRIVERS_USB_HID_USB_HID_H_

#include <fidl/fuchsia.hardware.hidbus/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/fit/function.h>
#include <lib/stdcompat/span.h>
#include <lib/sync/completion.h>
#include <lib/zx/result.h>

#include <cstdint>
#include <optional>
#include <string>
#include <string_view>

#include <fbl/condition_variable.h>
#include <fbl/mutex.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/descriptors.h>
#include <usb/hid.h>
#include <usb/interface-list.h>

namespace usb_hid {

class UsbHidbus : public fdf::DriverBase2,
                  public fidl::WireServer<fuchsia_hardware_hidbus::Hidbus> {
 public:
  static constexpr std::string_view kDriverName = "usb_hid";
  static constexpr std::string_view kChildNodeName = "usb-hid";

  explicit UsbHidbus();
  ~UsbHidbus() override = default;

  // fdf::DriverBase2 implementation.
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  using fdf::DriverBase2::Start;

  // fidl::WireServer<fuchsia_hardware_hidbus::Hidbus> implementation.
  void Query(QueryCompleter::Sync& completer) override;
  void Start(
      fidl::WireServer<fuchsia_hardware_hidbus::Hidbus>::StartCompleter::Sync& completer) override;
  void Stop(StopCompleter::Sync& completer) override;
  void GetDescriptor(fuchsia_hardware_hidbus::wire::HidbusGetDescriptorRequest* request,
                     GetDescriptorCompleter::Sync& completer) override;
  void SetDescriptor(fuchsia_hardware_hidbus::wire::HidbusSetDescriptorRequest* request,
                     SetDescriptorCompleter::Sync& completer) override {
    completer.ReplyError(ZX_ERR_NOT_SUPPORTED);
  }
  void GetReport(fuchsia_hardware_hidbus::wire::HidbusGetReportRequest* request,
                 GetReportCompleter::Sync& completer) override;
  void SetReport(fuchsia_hardware_hidbus::wire::HidbusSetReportRequest* request,
                 SetReportCompleter::Sync& completer) override;
  void GetIdle(fuchsia_hardware_hidbus::wire::HidbusGetIdleRequest* request,
               GetIdleCompleter::Sync& completer) override;
  void SetIdle(fuchsia_hardware_hidbus::wire::HidbusSetIdleRequest* request,
               SetIdleCompleter::Sync& completer) override;
  void GetProtocol(GetProtocolCompleter::Sync& completer) override;
  void SetProtocol(fuchsia_hardware_hidbus::wire::HidbusSetProtocolRequest* request,
                   SetProtocolCompleter::Sync& completer) override;
  zx_status_t UsbHidControl(uint8_t req_type, uint8_t request, uint16_t value, uint16_t index,
                            void* data, size_t length, size_t* out_length);
  // Issue synchronous control IN/OUT transfers and return the underlying
  // fuchsia.hardware.usb/Usb.ControlTransfer() status unchanged. Endpoint 0
  // STALL/error recovery is performed by UsbDevice::Control() in usb-bus.
  zx_status_t UsbHidControlIn(uint8_t req_type, uint8_t request, uint16_t value, uint16_t index,
                              void* data, size_t length, size_t* out_length);
  zx_status_t UsbHidControlOut(uint8_t req_type, uint8_t request, uint16_t value, uint16_t index,
                               const void* data, size_t length, size_t* out_length);

  void UsbHidRelease();
  static void FindDescriptors(const usb_descriptors::Interface& interface,
                              const usb_hid_descriptor_t** hid_desc,
                              const usb_endpoint_info_descriptor_t** endptin,
                              const usb_endpoint_info_descriptor_t** endptout);
  static bool IsFidoAllianceReportDescriptor(cpp20::span<const uint8_t> report_desc);

  // Per USB 2.0 Sections 9.5 and 9.6.7, a string-descriptor reference of 0
  // indicates no string is provided; returns std::nullopt without querying the
  // device. For non-zero IDs, `usb` must be valid; returns ZX_ERR_UNAVAILABLE
  // for an empty string, ZX_ERR_BUFFER_TOO_SMALL if the returned string
  // exceeds kMaxNameLength, or any underlying USB transport error.
  static zx::result<std::optional<std::string>> GetUsbStringDescriptor(
      fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb, uint8_t descriptor_id);

  // Populates optional manufacturer, product, and serial-number strings from
  // |device_desc| into |info_builder| (backed by |arena|, which must outlive
  // the built HidInfo), skipping absent (index 0) references and invoking the
  // non-null |on_error| callback only when fetching a declared string fails.
  static void PopulateOptionalStringDescriptors(
      fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb,
      const fuchsia_hardware_usb_descriptor::wire::UsbDeviceDescriptor& device_desc,
      fidl::AnyArena& arena,
      fidl::WireTableBuilder<fuchsia_hardware_hidbus::wire::HidInfo>& info_builder,
      fit::function<void(std::string_view, zx_status_t)> on_error);

 private:
  void StopHidbus();

  void HandleInterrupt(fuchsia_hardware_usb_endpoint::Completion completion);
  void HandleBatchInterrupt(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void SetReportComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  std::optional<fidl::ServerBinding<fuchsia_hardware_hidbus::Hidbus>> binding_;
  bool started_ = false;

  std::optional<usb_descriptors::InterfaceList> usb_interface_list_;

  // These pointers are valid as long as usb_interface_list_ is valid.
  const usb_hid_descriptor_t* hid_desc_ = nullptr;

  fidl::Arena<> arena_;
  fuchsia_hardware_hidbus::wire::HidInfo info_;

  fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_;

  uint8_t interface_ = 0;

  std::optional<SetReportCompleter::Async> set_report_completer_;

  // Interrupt endpoint
  usb::EndpointClient<UsbHidbus> ep_in_{usb::EndpointType::INTERRUPT, this,
                                        std::mem_fn(&UsbHidbus::HandleBatchInterrupt)};
  std::optional<usb::EndpointClient<UsbHidbus>> ep_out_;

  fidl::ClientEnd<fuchsia_driver_framework::NodeController> child_;
};

}  // namespace usb_hid

#endif  // SRC_UI_INPUT_DRIVERS_USB_HID_USB_HID_H_
