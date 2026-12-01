// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_AML_USB_PHY_AML_USB_PHY_DEVICE_H_
#define SRC_DEVICES_USB_DRIVERS_AML_USB_PHY_AML_USB_PHY_DEVICE_H_

#include <fidl/fuchsia.driver.framework/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.phy/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/driver/platform-device/cpp/pdev.h>

#include <mutex>
#include <optional>

#include "src/devices/usb/drivers/aml-usb-phy/aml-usb-phy.h"

namespace aml_usb_phy {

class AmlUsbPhyDevice : public fdf::DriverBase2 {
 public:
  class ChildNode : public fidl::WireAsyncEventHandler<fuchsia_driver_framework::NodeController>,
                    public fidl::Server<fuchsia_hardware_usb_phy::UsbPhy> {
   public:
    explicit ChildNode(AmlUsbPhyDevice* parent, std::string_view name)
        : parent_(parent), name_(name) {}

    zx::result<> Publish();
    using UnPublishCompleter = fit::callback<void(zx::result<>)>;
    void UnPublish(UnPublishCompleter completer);
    std::string_view name() const { return name_; }

    // Sets the DML global ID to publish as the child's `fuchsia.ID`. Must be called before the
    // child is first published.
    void set_global_id(uint32_t global_id) {
      std::lock_guard<std::mutex> _(lock_);
      global_id_ = global_id;
    }

    // fidl::WireAsyncEventHandler<fuchsia_driver_framework::NodeController>
    void on_fidl_error(fidl::UnbindInfo info) override;
    void handle_unknown_event(
        fidl::UnknownEventMetadata<fuchsia_driver_framework::NodeController> metadata) override {}

    // fidl::Server<fuchsia_hardware_usb_phy::UsbPhy>
    void ConnectStatusChanged(ConnectStatusChangedRequest& request,
                              ConnectStatusChangedCompleter::Sync& completer) override;
    void handle_unknown_method(
        fidl::UnknownMethodMetadata<fuchsia_hardware_usb_phy::UsbPhy> metadata,
        fidl::UnknownMethodCompleter::Sync& completer) override {
      fdf::error("Unknown method {}", metadata.method_ordinal);
    }

    UnPublishCompleter completer_ __TA_GUARDED(lock_);

   private:
    AmlUsbPhyDevice* parent_;
    const std::string_view name_;

    std::mutex lock_;
    fidl::WireClient<fuchsia_driver_framework::NodeController> child_controller_
        __TA_GUARDED(lock_);
    std::atomic_uint32_t count_ __TA_GUARDED(lock_) = 0;
    std::optional<uint32_t> global_id_ __TA_GUARDED(lock_);
  };

  static constexpr std::string_view kDeviceName = "aml_usb_phy";

  AmlUsbPhyDevice() : fdf::DriverBase2(kDeviceName) {}

  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // Unbind from parent node when a fatal failure occurs.
  void UnbindOnFailure();

  ChildNode xhci_{this, "xhci"};
  ChildNode dwc2_{this, "dwc2-phy"};

  // For testing.
  std::unique_ptr<AmlUsbPhy>& device() { return device_; }

 private:
  zx::result<> CreateNode();

  // Virtual for testing.
  virtual zx::result<fdf::MmioBuffer> MapMmio(fdf::PDev& pdev, uint32_t idx);

  std::unique_ptr<AmlUsbPhy> device_;

  // Declared after xhci_, dwc2_, and device_ so bindings close before they die.
  fidl::ServerBindingGroup<fuchsia_hardware_usb_phy::UsbPhy> bindings_;
  fidl::ClientEnd<fuchsia_driver_framework::Node> node_client_;
  fidl::WireClient<fuchsia_driver_framework::NodeController> controller_;
};

}  // namespace aml_usb_phy

#endif  // SRC_DEVICES_USB_DRIVERS_AML_USB_PHY_AML_USB_PHY_DEVICE_H_
