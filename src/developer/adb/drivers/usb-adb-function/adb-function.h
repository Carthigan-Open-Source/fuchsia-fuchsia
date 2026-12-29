// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_ADB_DRIVERS_USB_ADB_FUNCTION_ADB_FUNCTION_H_
#define SRC_DEVELOPER_ADB_DRIVERS_USB_ADB_FUNCTION_ADB_FUNCTION_H_

#include <endian.h>
#include <fidl/fuchsia.hardware.adb/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/driver/compat/cpp/logging.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/inspect/cpp/inspect.h>

#include <optional>
#include <string>
#include <string_view>
#include <vector>

#include <usb-inspect/usb-inspect.h>
#include <usb/descriptors.h>

namespace usb_adb_function {

class UsbAdbTestHelper;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

constexpr uint16_t kBulkMaxPacket = 512;

constexpr char kDeviceName[] = "usb-adb-function";

namespace fadb = fuchsia_hardware_adb;

// The driver's internal state machine. Begins in kAwaitingUsbConnection.
enum class State : uint8_t {
  // In kAwaitingUsbConnection, we have called function_.Configure(), and
  // are waiting for usb-peripheral to call SetConfigured(true). Calls to
  // SetConfigured(false) complete immediately with ZX_OK unless a prior
  // endpoint disable failed and still needs to be retried.
  //
  // Once SetConfigured(true) has been called, we:
  // - Configure and enable the bulk endpoints,
  // - Tell any connected UsbAdbImpl clients that the device is online, and
  // - Move to kOnline.
  //
  // If Stop is called, we move to kStoppingForUnbind.
  kAwaitingUsbConnection,

  // In kOnline, the USB connection is live and bulk endpoints are configured.
  //
  // If any of the following happen:
  // - A fadb::Device client calls StopAdb().
  // - A UsbAdbImpl client closes their channel.
  // - usb-peripheral calls SetConfigured(false).
  // - Stop gets called.
  //
  // ... we disable endpoints and move to kStoppingForReconnect or kStoppingForUnbind.
  kOnline,

  // In kStoppingForUnbind, we wait for endpoint disable calls to complete.
  // Once they have, we close any UsbAdbImpl connection, disconnect any
  // connected bulk endpoints, reply to any pending SetConfigured(false)
  // completers, deconfigure the USB function, reply to any pending StopAdb()
  // completers, fail any queued StartAdb() call, and complete the driver Stop
  // callback.
  kStoppingForUnbind,

  // In kStoppingForReconnect, we wait for endpoint disable calls to complete.
  // When entering from kOnline while adb_binding_ is still active, we notify
  // adb_binding_ that the device is offline before issuing DisableEndpoint.
  // Once endpoint disable calls have completed:
  // - If the stop was initiated by ADB while online (post_stop_action_ is kResetUsb),
  //   we disconnect any connected bulk endpoints, call function_.Deconfigure()
  //   and StartUsb() (function_.Configure()) to bounce the USB connection for
  //   adbd re-enumeration, move to kAwaitingUsbConnection, and then reply to
  //   StopAdb() and complete any queued StartAdb() call (failing it if StartUsb()
  //   fails).
  // - If the stop was initiated by SetConfigured(false) (host reset or physical unplug),
  //   we keep usb_function_binding_, adb_binding_, and connected bulk endpoints
  //   intact (unless adb_binding_ closed or StopAdb() was called), reply to
  //   set_configured_completers_, move back to kAwaitingUsbConnection, complete
  //   any queued StartAdb() call, and apply any queued reconfiguration.
  kStoppingForReconnect,
};

// Implements the USB ADB function driver.
class UsbAdbDevice : public fdf::DriverBase2,
                     public fidl::Server<fuchsia_hardware_usb_function::UsbFunctionInterface>,
                     public fidl::WireServer<fadb::Device>,
                     public fidl::Server<fadb::UsbAdbImpl> {
 public:
  friend class UsbAdbTestHelper;
  UsbAdbDevice() : fdf::DriverBase2("usb_adb") {}

  // Driver lifecycle methods.
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // UsbFunctionInterface methods.
  void Control(ControlRequest& request, ControlCompleter::Sync& completer) override;
  void SetConfigured(SetConfiguredRequest& request,
                     SetConfiguredCompleter::Sync& completer) override;
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override;
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_usb_function::UsbFunctionInterface> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override;

  // fadb::Device methods.
  void StartAdb(StartAdbRequestView request, StartAdbCompleter::Sync& completer) override;
  void StopAdb(StopAdbCompleter::Sync& completer) override;

  uint8_t bulk_out_addr() const { return descriptors_.bulk_out_ep.b_endpoint_address; }
  uint8_t bulk_in_addr() const { return descriptors_.bulk_in_ep.b_endpoint_address; }
  inspect::Inspector GetInspectorForTesting() {
    if (component_inspector_.has_value()) {
      return component_inspector_->inspector();
    }
    return {};
  }

 private:
  struct PendingStartAdb {
    fidl::ServerEnd<fadb::UsbAdbImpl> interface;
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out;
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in;
    StartAdbCompleter::Async completer;
  };

  State state_ = State::kAwaitingUsbConnection;

  // State transition helpers.
  void CompleteStartAdb(PendingStartAdb pending);
  zx::result<> DisconnectEndpointSync(uint8_t ep_addr, const char* context);
  zx::result<> ConnectEndpoints(fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out,
                                fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in);
  void DisconnectEndpoints();
  void SetEndpointConnected(bool& field, inspect::BoolProperty& prop, std::string_view ep_name,
                            bool connected);
  void ResetAdbBinding();
  bool RetireIfAdbPeerClosed(const char* context);
  void SendAdbStatusChanged(fadb::StatusFlags status, const char* context);
  void OnAdbClientUnbound();
  void SetState(State new_state);
  zx::result<> StartUsb();
  zx::result<> EnableEndpoints();
  void ResetUsbAndStop();
  void ResetOrStopUsb(State stop_state);
  void CheckUsbStopComplete();

  fidl::ServerBindingGroup<fadb::Device> device_bindings_;

  fidl::Client<fuchsia_hardware_usb_function::UsbFunction> function_;
  // Owning ServerBinding for USB function interface.
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_function::UsbFunctionInterface>>
      usb_function_binding_;

  // UsbAdbImpl service binding. ServerEnds passed into StartAdb() end up here.
  std::optional<fidl::ServerBinding<fadb::UsbAdbImpl>> adb_binding_;
  zx::unowned_channel adb_channel_;
  // StartAdb() call queued while kStoppingForReconnect drains in-flight USB state.
  std::optional<PendingStartAdb> pending_start_adb_;

  // Callbacks to call when the USB stack has been brought down and it's safe to
  // call StartAdb().
  std::vector<StopAdbCompleter::Async> stop_completers_;
  // Completers for SetConfigured(false) held until DisableEndpoint calls finish.
  std::vector<SetConfiguredCompleter::Async> set_configured_completers_;
  // Holds Stop callback to be invoked once shutdown is complete.
  std::optional<fdf::StopCompleter> shutdown_callback_;

  // USB ADB interface descriptor.
  struct {
    usb_interface_info_descriptor_t adb_intf;
    usb_endpoint_info_descriptor_t bulk_out_ep;
    usb_endpoint_info_descriptor_t bulk_in_ep;
  } descriptors_ = {
      .adb_intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 0,  // set later during AllocInterface
          .b_alternate_setting = 0,
          .b_num_endpoints = 2,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVendor),
          .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VendorSubclass::kAdbFastboot),
          .b_interface_protocol = fidl::ToUnderlying(fdescriptor::AdbFastbootProtocol::kAdb),
          .i_interface = 0,  // This is set in adb
      },
      .bulk_out_ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0,  // set later during AllocEp
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = htole16(kBulkMaxPacket),
          .b_interval = 0,
      },
      .bulk_in_ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0,  // set later during AllocEp
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = htole16(kBulkMaxPacket),
          .b_interval = 0,
      },
  };

  enum class PostStopAction : uint8_t {
    // Wait in kAwaitingUsbConnection for the host to configure the interface.
    kNone,
    // Re-enable endpoints immediately because the host sent SetConfigured(true) while stopping.
    kReconfigure,
    // Call Deconfigure() + StartUsb() to force host re-enumeration for a new ADB session.
    kResetUsb,
  };

  bool pending_endpoint_disable_ = false;
  zx_status_t disable_endpoints_status_ = ZX_OK;
  uint32_t pending_disable_endpoints_ = 0;
  PostStopAction post_stop_action_ = PostStopAction::kNone;
  // Track each endpoint's UsbFunction connection state independently so partial disconnect or
  // rollback failures can be retried cleanly on the next StartAdb() or teardown.
  bool bulk_out_connected_ = false;
  bool bulk_in_connected_ = false;

  bool DisableEndpointsCompleted() const { return pending_disable_endpoints_ == 0; }

  // Inspect diagnostics
  std::optional<inspect::ComponentInspector> component_inspector_;
  inspect::Node inspect_node_;
  inspect::BoolProperty bulk_out_connected_prop_;
  inspect::BoolProperty bulk_in_connected_prop_;
  usb_inspect::FunctionDriverInspect function_inspect_;

  void RecordEvent(std::string_view event_name) { function_inspect_.RecordEvent(event_name); }

  static std::string StateToString(State state) {
    switch (state) {
      case State::kAwaitingUsbConnection:
        return "kAwaitingUsbConnection";
      case State::kOnline:
        return "kOnline";
      case State::kStoppingForUnbind:
        return "kStoppingForUnbind";
      case State::kStoppingForReconnect:
        return "kStoppingForReconnect";
    }
    return "unknown";
  }
};

}  // namespace usb_adb_function

#endif  // SRC_DEVELOPER_ADB_DRIVERS_USB_ADB_FUNCTION_ADB_FUNCTION_H_
