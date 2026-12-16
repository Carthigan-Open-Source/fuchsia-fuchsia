// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_BUS_USB_BUS_H_
#define SRC_DEVICES_USB_DRIVERS_USB_BUS_USB_BUS_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/fidl.h>
#include <fuchsia/hardware/usb/bus/cpp/banjo.h>
#include <fuchsia/hardware/usb/hci/cpp/banjo.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/incoming/cpp/namespace.h>
#include <lib/inspect/component/cpp/component.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/trace/event.h>

#include <map>
#include <memory>
#include <optional>

#include <fbl/array.h>
#include <fbl/macros.h>
#include <fbl/ref_ptr.h>
#include <usb/usb-request.h>
#include <usb/usb.h>

namespace usb_bus {

class UsbDevice;

// The USB bus driver binds to a USB host controller (HCI) and publishes a child node for each USB
// device the HCI reports, under a "usb-bus" node owned by this driver.
class UsbBus : public fdf::DriverBase2,
               public ddk::UsbBusInterfaceProtocol<UsbBus>,
               public fidl::Server<fuchsia_hardware_usb_hci::UsbHciInterface> {
 public:
  static constexpr std::string_view kDriverName = "usb-bus";
  static constexpr std::string_view kBusNodeName = "usb-bus";

  // Defined out of line because UsbDevice is incomplete here.
  UsbBus();
  ~UsbBus() override;

  // fdf::DriverBase2 implementation.
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // USB Bus interface implementation.
  zx_status_t UsbBusInterfaceAddDevice(uint32_t device_id, uint32_t hub_id, usb_speed_t speed);
  zx_status_t UsbBusInterfaceRemoveDevice(uint32_t device_id);
  zx_status_t UsbBusInterfaceResetPort(uint32_t hub_id, uint32_t port, bool enumerating);
  zx_status_t UsbBusInterfaceReinitializeDevice(uint32_t device_id);

  // fuchsia_hardware_usb_hci.UsbHciInterface methods.
  void AddDevice(AddDeviceRequest& request, AddDeviceCompleter::Sync& completer) override;
  void RemoveDevice(RemoveDeviceRequest& request, RemoveDeviceCompleter::Sync& completer) override;
  void ResetPort(ResetPortRequest& request, ResetPortCompleter::Sync& completer) override;
  void ReinitializeDevice(ReinitializeDeviceRequest& request,
                          ReinitializeDeviceCompleter::Sync& completer) override;

  const inspect::Inspector& inspector() const { return inspector_->inspector(); }

 private:
  friend class BusTest;

  DISALLOW_COPY_ASSIGN_AND_MOVE(UsbBus);

  // Called on the driver dispatcher once |device|'s child node has been removed. Releases the
  // bus's reference to |device|, which may destroy it.
  void OnDeviceRemoved(UsbDevice* device);

  // Destroys all devices, which removes their child nodes and services. Must be called on the
  // driver dispatcher.
  void RemoveAllDevices();

  // Runs |task| on the driver dispatcher and returns its result. Runs |task| inline if called on
  // the driver dispatcher.
  zx_status_t RunOnDispatcher(fit::function<zx_status_t()> task);

  // The driver's incoming namespace.
  std::shared_ptr<fdf::Namespace> incoming_;

  // Our parent's HCI protocol.
  ddk::UsbHciProtocolClient hci_;

  // Declared before |devices_| so child device Inspect nodes and lazy callbacks are destroyed
  // before the bus's ComponentInspector.
  std::optional<inspect::ComponentInspector> inspector_;
  inspect::Node root_node_;
  inspect::Node devices_node_;
  inspect::UintProperty total_devices_;
  inspect::UintProperty enumeration_failures_;
  inspect::UintProperty descriptor_errors_;
  inspect::UintProperty reinitialization_count_;
  inspect::UintProperty hub_port_resets_;

  // Array of all our USB devices.
  fbl::Array<fbl::RefPtr<UsbDevice>> devices_;

  // The "usb-bus" node that all USB device nodes are parented to.
  fidl::ClientEnd<fuchsia_driver_framework::Node> bus_node_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> bus_node_controller_;

  std::map<uint32_t, RemoveDeviceCompleter::Async> remove_completers_;

  struct PendingReinitialize {
    uint32_t hub_id;
    usb_speed_t speed;
    std::optional<ReinitializeDeviceCompleter::Async> completer;
  };
  std::map<uint32_t, PendingReinitialize> pending_reinitializes_;

  fidl::ServerBindingGroup<fuchsia_hardware_usb_hci::UsbHciInterface> bindings_;

  // Set by Stop(). Only accessed on the driver dispatcher.
  bool stopping_ = false;
};

}  // namespace usb_bus

#endif  // SRC_DEVICES_USB_DRIVERS_USB_BUS_USB_BUS_H_
