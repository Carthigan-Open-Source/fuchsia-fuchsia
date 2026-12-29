// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_BUS_USB_DEVICE_H_
#define SRC_DEVICES_USB_DRIVERS_USB_BUS_USB_DEVICE_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.device/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/usb/bus/cpp/banjo.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <fuchsia/hardware/usb/hci/cpp/banjo.h>
#include <fuchsia/hardware/usb/hub/cpp/banjo.h>
#include <lib/async/cpp/wait.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/devfs/cpp/connector.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/sync/completion.h>
#include <lib/trace/event.h>

#include <atomic>
#include <format>
#include <memory>
#include <optional>
#include <string>
#include <string_view>

#include <fbl/array.h>
#include <fbl/macros.h>
#include <fbl/mutex.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <usb/descriptors.h>
#include <usb/request-cpp.h>
#include <usb/usb-request.h>
#include <usb/usb.h>

namespace usb_bus {

// Abstract waiter class for waiting on a sync_completion_t.
// This is necessary to allow injection of a timer by a test
// into the UsbDevice class, allowing for a simulated clock.
class UsbWaiterInterface : public fbl::RefCounted<UsbWaiterInterface> {
 public:
  virtual zx_status_t Wait(sync_completion_t* completion, zx_duration_t duration) = 0;
  virtual ~UsbWaiterInterface() = default;
};

// This class represents a USB device attached to the bus. It is published as a child node of the
// bus and serves the Banjo usb and usb-bus protocols (through compat), the fuchsia.hardware.usb/Usb
// FIDL protocol and, through devfs, the fuchsia.hardware.usb.device/Device FIDL protocol.
//
// Instances are owned by UsbBus. All lifecycle methods (Init, AddChild, AsyncRemove, the
// destructor and the node removal notification) run on the bus's driver dispatcher. The Banjo
// protocol methods are called directly on the threads of the bound (colocated) child driver.
class UsbDevice : public ddk::UsbProtocol<UsbDevice>,
                  public ddk::UsbBusProtocol<UsbDevice>,
                  public fbl::RefCounted<UsbDevice>,
                  public fidl::WireServer<fuchsia_hardware_usb_device::Device> {
 public:
  // Serves the fuchsia.hardware.usb/Usb protocol. This is a separate class because some of its
  // methods have the same names as those of fuchsia.hardware.usb.device/Device.
  class UsbProtocolServer : public fidl::Server<fuchsia_hardware_usb::Usb> {
   public:
    explicit UsbProtocolServer(UsbDevice* owner) : owner_(owner) {}
    void ConnectToEndpoint(ConnectToEndpointRequest& request,
                           ConnectToEndpointCompleter::Sync& completer) override;
    void GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) override;
    void GetDeviceId(GetDeviceIdCompleter::Sync& completer) override;
    void GetDeviceDescriptor(GetDeviceDescriptorCompleter::Sync& completer) override;
    void GetConfigurationDescriptor(GetConfigurationDescriptorRequest& request,
                                    GetConfigurationDescriptorCompleter::Sync& completer) override;
    void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override;
    void GetStringDescriptor(GetStringDescriptorRequest& request,
                             GetStringDescriptorCompleter::Sync& completer) override;
    void GetConfiguration(GetConfigurationCompleter::Sync& completer) override;
    void SetConfiguration(SetConfigurationRequest& request,
                          SetConfigurationCompleter::Sync& completer) override;
    void SetInterface(SetInterfaceRequest& request,
                      SetInterfaceCompleter::Sync& completer) override;
    void ControlTransfer(ControlTransferRequest& request,
                         ControlTransferCompleter::Sync& completer) override;
    void EnableEndpoint(EnableEndpointRequest& request,
                        EnableEndpointCompleter::Sync& completer) override;
    void ResetEndpoint(ResetEndpointRequest& request,
                       ResetEndpointCompleter::Sync& completer) override;
    void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override;
    void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                            GetMaxTransferSizeCompleter::Sync& completer) override;
    void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
                               fidl::UnknownMethodCompleter::Sync& completer) override;

    void Bind(async_dispatcher_t* dispatcher,
              fidl::ServerEnd<fuchsia_hardware_usb::Usb> server_end) {
      bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
    }

    fidl::ProtocolHandler<fuchsia_hardware_usb::Usb> CreateHandler(async_dispatcher_t* dispatcher) {
      return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
    }

   private:
    UsbDevice* const owner_;
    fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> bindings_;
  };

  // Called on the driver dispatcher once the device's child node has been removed.
  using RemovedCallback = fit::callback<void(UsbDevice*)>;

  UsbDevice(const ddk::UsbHciProtocolClient& hci,
            fidl::ClientEnd<fuchsia_hardware_usb_hci::UsbHci> hci_new, uint32_t device_id,
            uint32_t hub_id, usb_speed_t speed, fbl::RefPtr<UsbWaiterInterface> waiter,
            async_dispatcher_t* dispatcher, inspect::Node inspect_node = inspect::Node{})
      : device_id_(device_id),
        hub_id_(hub_id),
        speed_(speed),
        hci_(hci),
        waiter_(std::move(waiter)),
        usb_server_(this),
        dispatcher_(dispatcher),
        inspect_node_(std::move(inspect_node)) {
    ZX_ASSERT(hci_new.is_valid());
    zx::result hci_dispatcher = fdf::SynchronizedDispatcher::Create(
        {}, "usb-device-hci",
        [this](fdf_dispatcher_t*) { sync_completion_signal(&hci_dispatcher_shutdown_); });
    ZX_ASSERT_MSG(hci_dispatcher.is_ok(), "Failed to create HCI dispatcher: %s",
                  hci_dispatcher.status_string());
    hci_dispatcher_ = std::move(*hci_dispatcher);
    hci_event_handler_.SetChannel(hci_new.channel().borrow());
    hci_new_.Bind(std::move(hci_new), hci_dispatcher_.async_dispatcher(), &hci_event_handler_);
  }
  ~UsbDevice() override;

  // Creates and initializes a device. The caller must then publish it with AddChild().
  static zx::result<fbl::RefPtr<UsbDevice>> Create(
      const ddk::UsbHciProtocolClient& hci,
      fidl::ClientEnd<fuchsia_hardware_usb_hci::UsbHci> hci_new, uint32_t device_id,
      uint32_t hub_id, usb_speed_t speed, async_dispatcher_t* dispatcher,
      inspect::Node inspect_node = inspect::Node{},
      inspect::UintProperty* descriptor_errors = nullptr);

  // Reads the device's descriptors, selects its configuration and creates the callback dispatcher.
  zx_status_t Init(inspect::UintProperty* descriptor_errors = nullptr)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);

  // Serves this device's protocols in |outgoing| and adds a child node for it to |parent|.
  // |on_removed| is called once the node has been removed.
  zx_status_t AddChild(fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
                       const std::shared_ptr<fdf::OutgoingDirectory>& outgoing,
                       RemovedCallback on_removed);

  // Asynchronously removes the child node. Once the node is gone, the callback passed to
  // AddChild() is called.
  void AsyncRemove();

  // USB protocol implementation.
  zx_status_t UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                            int64_t timeout, const uint8_t* write_buffer, size_t write_size)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                           int64_t timeout, uint8_t* out_read_buffer, size_t read_size,
                           size_t* out_read_actual)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  void UsbRequestQueue(usb_request_t* usb_request,
                       const usb_request_complete_callback_t* complete_cb)
      __TA_EXCLUDES(callback_lock_);
  usb_speed_t UsbGetSpeed();
  zx_status_t UsbSetInterface(uint8_t interface_number, uint8_t alt_setting)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  uint8_t UsbGetConfiguration() __TA_EXCLUDES(state_lock_);
  zx_status_t UsbSetConfiguration(uint8_t configuration)
      __TA_EXCLUDES(set_config_lock_, state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable);
  zx_status_t UsbResetEndpoint(uint8_t ep_address)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t UsbResetDevice() __TA_EXCLUDES(state_lock_);
  size_t UsbGetMaxTransferSize(uint8_t ep_address);
  uint32_t UsbGetDeviceId();
  void UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc);
  zx_status_t UsbGetConfigurationDescriptorLength(uint8_t configuration, size_t* out_length);
  zx_status_t UsbGetConfigurationDescriptor(uint8_t configuration, uint8_t* out_desc_buffer,
                                            size_t desc_size, size_t* out_desc_actual);
  size_t UsbGetDescriptorsLength() __TA_EXCLUDES(state_lock_);
  void UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual)
      __TA_EXCLUDES(state_lock_);
  zx_status_t UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id, uint16_t* out_lang_id,
                                     uint8_t* out_string_buffer, size_t string_size,
                                     size_t* out_string_actual)
      __TA_EXCLUDES(lang_ids_lock_, state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t UsbCancelAll(uint8_t ep_address)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  uint64_t UsbGetCurrentFrame();
  size_t UsbGetRequestSize();

  // USB Bus protocol implementation. These operate on this device (as a hub).
  zx_status_t UsbBusConfigureHub(usb_speed_t speed, const usb_hub_descriptor_t* desc,
                                 bool multi_tt);
  zx_status_t UsbBusDeviceAdded(uint32_t port, usb_speed_t speed);
  zx_status_t UsbBusDeviceRemoved(uint32_t port);
  zx_status_t UsbBusSetHubInterface(const usb_hub_interface_protocol_t* hub);
  void UsbBusRequestQueue(usb_request_t* usb_request,
                          const usb_request_complete_callback_t* complete_cb) {
    usb_request_complete(usb_request, ZX_ERR_NOT_SUPPORTED, 0, complete_cb);
  }

  // FIDL messages (fuchsia.hardware.usb.device.Device).
  void GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) override;
  void GetDeviceDescriptor(GetDeviceDescriptorCompleter::Sync& completer) override;
  void GetConfigurationDescriptorSize(
      GetConfigurationDescriptorSizeRequestView request,
      GetConfigurationDescriptorSizeCompleter::Sync& completer) override;
  void GetConfigurationDescriptor(GetConfigurationDescriptorRequestView request,
                                  GetConfigurationDescriptorCompleter::Sync& completer) override;
  void GetStringDescriptor(GetStringDescriptorRequestView request,
                           GetStringDescriptorCompleter::Sync& completer) override
      __TA_EXCLUDES(lang_ids_lock_, state_lock_, callback_lock_, ep0_cancel_lock_);
  void SetInterface(SetInterfaceRequestView request,
                    SetInterfaceCompleter::Sync& completer) override
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  void GetDeviceId(GetDeviceIdCompleter::Sync& completer) override;
  void GetHubDeviceId(GetHubDeviceIdCompleter::Sync& completer) override;
  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override
      __TA_EXCLUDES(state_lock_);
  void SetConfiguration(SetConfigurationRequestView request,
                        SetConfigurationCompleter::Sync& completer) override
      __TA_EXCLUDES(set_config_lock_, state_lock_, callback_lock_, ep0_cancel_lock_);

  // Hub support.
  void SetHubInterface(const usb_hub_interface_protocol_t* hub_intf);
  zx_status_t HubResetPort(uint32_t port);

  zx_status_t GetDescriptor(uint16_t type, uint8_t index, uint16_t language, void* data,
                            size_t length, size_t* out_actual)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t GetDescriptor(fuchsia_hardware_usb_descriptor::DescriptorType desc_type,
                            uint8_t index, uint16_t language, void* data, size_t length,
                            size_t* out_actual)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_) {
    return GetDescriptor(static_cast<uint16_t>(fidl::ToUnderlying(desc_type)), index, language,
                         data, length, out_actual);
  }
  zx_status_t ClearFeature(uint8_t request_type, uint16_t feature, uint16_t index,
                           zx_duration_t timeout)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_) {
    return UsbControlOut(
        request_type,
        fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::StandardRequest::kClearFeature),
        feature, index, timeout, nullptr, 0);
  }
  zx_status_t ClearFeature(uint8_t request_type,
                           fuchsia_hardware_usb_descriptor::FeatureSelector feature, uint16_t index,
                           zx_duration_t timeout)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_) {
    return ClearFeature(request_type, static_cast<uint16_t>(fidl::ToUnderlying(feature)), index,
                        timeout);
  }
  zx_status_t SetFeature(uint8_t request_type, uint16_t feature, uint16_t index,
                         zx_duration_t timeout)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_) {
    return UsbControlOut(
        request_type,
        fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::StandardRequest::kSetFeature), feature,
        index, timeout, nullptr, 0);
  }
  zx_status_t SetFeature(uint8_t request_type,
                         fuchsia_hardware_usb_descriptor::FeatureSelector feature, uint16_t index,
                         zx_duration_t timeout)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_) {
    return SetFeature(request_type, static_cast<uint16_t>(fidl::ToUnderlying(feature)), index,
                      timeout);
  }
  zx_status_t Reinitialize()
      __TA_EXCLUDES(set_config_lock_, state_lock_, callback_lock_, ep0_cancel_lock_);

  inline uint32_t GetHubId() const { return hub_id_; }
  inline usb_speed_t GetSpeed() const { return speed_; }

  uint32_t device_id() const { return device_id_; }

  void BindUsbServer(async_dispatcher_t* dispatcher,
                     fidl::ServerEnd<fuchsia_hardware_usb::Usb> server_end) {
    usb_server_.Bind(dispatcher, std::move(server_end));
  }

 private:
  friend class DeviceTest;

  DISALLOW_COPY_ASSIGN_AND_MOVE(UsbDevice);

  // Maximum number of attempts for each descriptor read issued during Init().
  static constexpr size_t kGetDescriptorMaxAttempts = 3;

  struct RequestData {
    // True if the request is ready to be processed by the client during the next callback.
    bool ready_for_client;
    bool require_callback;
    size_t silent_completions_count;
  };

  using UnownedRequest = usb::BorrowedRequest<RequestData>;
  using UnownedRequestList = usb::BorrowedRequestList<RequestData>;
  using UnownedRequestQueue = usb::BorrowedRequestQueue<RequestData>;

  struct Endpoint {
    // Requests that have not yet had an associated callback to the client.
    UnownedRequestList pending_reqs __TA_GUARDED(lock);
    fbl::Mutex lock;
  };

  struct ControlCompletion;

  zx_status_t CancelEp0InHci() __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t CancelControlTransfer(ControlCompletion& control)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);

  zx_status_t StartCallbackDispatcher();
  void StopCallbackDispatcher() __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  void StopHciDispatcher();
  zx_status_t DrainHciDispatcher();

  // Calls the client's completion callback for every request in |completed_reqs_|.
  void CompleteQueuedRequests() __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);

  Endpoint* GetEndpoint(uint8_t ep_address);

  // Updates the endpoint state with the completed request.
  // As erroneous requests may complete out of order, the request queued prior to it will also
  // get a callback. If that prior request has also already completed,
  // |out_additional_callback| will be populated.
  // Returns true if a callback is required.
  bool UpdateEndpoint(Endpoint* ep, usb_request_t* completed_req);

  void RequestComplete(usb_request_t* req) __TA_EXCLUDES(callback_lock_);
  void QueueCallback(usb_request_t* req) __TA_EXCLUDES(callback_lock_);
  void ControlRequestQueue(usb_request_t* req, const usb_request_complete_callback_t* complete_cb)
      __TA_EXCLUDES(callback_lock_);
  // Issues a synchronous control transfer on endpoint 0. On `ZX_ERR_IO_REFUSED` or
  // `ZX_ERR_IO_INVALID`, resets EP0 via `UsbResetEndpoint(0)`: `ZX_OK`, `ZX_ERR_INVALID_ARGS`
  // (not stalled), and `ZX_ERR_NOT_SUPPORTED` preserve the transfer status, while
  // `ZX_ERR_IO_NOT_PRESENT` and other reset errors overwrite it so STALL-probing callers (e.g.
  // `UsbDevice::Init()`, `usb-mass-storage` `GetMaxLun`, and `UsbGetStringDescriptor()`) observe
  // unrecovered EP0 resets rather than treating them as a device STALL.
  //
  // On timeout, cancels EP0 (retrying `ZX_ERR_IO` with bounded backoff) and abandons unreturned
  // transfers: always preserves a concurrent `ZX_OK` completion or `ZX_ERR_IO_REFUSED` STALL;
  // otherwise reports `ZX_ERR_IO_NOT_PRESENT` on disconnect, `ZX_ERR_TIMED_OUT` when cancel
  // succeeds, the failing `CancelAll` status if abandoned or completed with `ZX_ERR_CANCELED`, or
  // the non-`ZX_ERR_CANCELED` hardware status (including EP0 reset on `ZX_ERR_IO_INVALID`) when
  // cancel did not succeed.
  zx_status_t Control(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                      zx_duration_t timeout, const void* write_buffer, size_t write_size,
                      void* out_read_buffer, size_t read_size, size_t* out_read_actual)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t SetInterface(uint8_t interface_number, uint8_t alt_setting, zx_duration_t timeout)
      __TA_EXCLUDES(state_lock_, callback_lock_, ep0_cancel_lock_);
  zx_status_t SetConfiguration(uint8_t configuration, zx_duration_t timeout)
      __TA_EXCLUDES(set_config_lock_, state_lock_, callback_lock_, ep0_cancel_lock_);
  const usb_configuration_descriptor_t* GetConfigDesc(uint8_t config);

  // Serves the fuchsia.hardware.usb.device/Device protocol to a devfs client.
  void ServeDevfs(fidl::ServerEnd<fuchsia_hardware_usb_device::Device> server);

  // Stops serving this device's protocols from the outgoing directory.
  void StopServing();

  // Called when |controller_| is closed by the driver framework.
  void OnControllerClosed(async_dispatcher_t* dispatcher, async::WaitBase* wait, zx_status_t status,
                          const zx_packet_signal_t* signal);

  // ID assigned by host controller driver.
  const uint32_t device_id_;

  // device_id of the hub we are attached to (or zero for root hub).
  const uint32_t hub_id_;
  const usb_speed_t speed_;

  // Parent's HCI protocol.
  ddk::UsbHciProtocolClient hci_;

  // Tracks the underlying |hci_new_| channel handle on |hci_dispatcher_| so DrainHciDispatcher()
  // can tell when all cancelled FIDL UsbHci.Control replies have been read. A single
  // async::PostTask barrier on |hci_dispatcher_| is not sufficient on its own because immediate
  // driver-runtime tasks bypass the shared port thread servicing FIDL's ChannelWaiter (which also
  // reads only one message per wait dispatch). Binding this event handler ensures on_fidl_error()
  // clears |channel_| synchronously on |hci_dispatcher_| whenever |hci_new_| unbinds and closes
  // the handle, preventing HasUnreadMessages() from ever polling a closed or recycled handle.
  class HciEventHandler : public fidl::AsyncEventHandler<fuchsia_hardware_usb_hci::UsbHci> {
   public:
    void SetChannel(zx::unowned_channel channel) { channel_ = channel; }
    void on_fidl_error(fidl::UnbindInfo error) override { channel_ = zx::unowned_channel(); }
    void handle_unknown_event(
        fidl::UnknownEventMetadata<fuchsia_hardware_usb_hci::UsbHci> metadata) override {}
    bool HasUnreadMessages() const {
      if (!channel_->is_valid()) {
        return false;
      }
      zx_signals_t observed = 0;
      return channel_->wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), &observed) ==
                 ZX_OK &&
             (observed & ZX_CHANNEL_READABLE);
    }

   private:
    zx::unowned_channel channel_;
  };

  // Dedicated dispatcher for async FIDL UsbHci calls so replies never deadlock with synchronous
  // Control() callers running on |dispatcher_| or |callback_dispatcher_|.
  fdf::SynchronizedDispatcher hci_dispatcher_;
  sync_completion_t hci_dispatcher_shutdown_;
  HciEventHandler hci_event_handler_;
  fidl::SharedClient<fuchsia_hardware_usb_hci::UsbHci> hci_new_;

  // Hub interface, for devices that are hubs.
  ddk::UsbHubInterfaceProtocolClient hub_intf_;

  usb_device_descriptor_t device_desc_;

  // list of all configuration descriptors
  fbl::Array<fbl::Array<uint8_t>> config_descs_;
  uint8_t current_config_index_ __TA_GUARDED(state_lock_) = 0;

  std::optional<usb_langid_desc_t> lang_ids_ __TA_GUARDED(lang_ids_lock_);

  // Lock ordering:
  //   set_config_lock_ -> state_lock_
  //   set_config_lock_ / lang_ids_lock_ -> ep0_cancel_lock_
  //   ep0_cancel_lock_ -> eps_[i].lock / callback_lock_ (via HCI completions)
  //   Leaf locks: state_lock_, callback_lock_, eps_[i].lock.

  // Serializes SET_CONFIGURATION / Reinitialize EP0 transfers so fast
  // GetConfiguration() queries never stall behind EP0 I/O.
  fbl::Mutex set_config_lock_;
  // Serializes `lang_ids_` discovery without holding `state_lock_` across EP0.
  fbl::Mutex lang_ids_lock_;

  bool resetting_ __TA_GUARDED(state_lock_) = false;
  // Protects current_config_index_ and resetting_.
  fbl::Mutex state_lock_ __TA_ACQUIRED_AFTER(set_config_lock_);
  // Serializes EP0 reset and cancel (`UsbResetEndpoint(0)`, `CancelEp0InHci()`,
  // `CancelControlTransfer()`). HCI reset/cancel may complete requests before
  // returning (or wait on an interrupter thread that acquires `eps_[i].lock`
  // / `callback_lock_`), but must not re-enter anything that acquires
  // `ep0_cancel_lock_` (and `ep0_cancel_lock_` must never be acquired under
  // `eps_[i].lock` or `callback_lock_`).
  fbl::Mutex ep0_cancel_lock_ __TA_ACQUIRED_AFTER(set_config_lock_, lang_ids_lock_);

  Endpoint eps_[USB_MAX_EPS];

  // Dispatcher for calling the client's usb request complete callback. Created by Init().
  fdf::SynchronizedDispatcher callback_dispatcher_;

  // Signaled once |callback_dispatcher_| has completed shutting down.
  sync_completion_t callback_dispatcher_shutdown_;

  // Set once StopCallbackDispatcher() begins tearing down |callback_dispatcher_|.
  bool callback_stopped_ __TA_GUARDED(callback_lock_) = false;

  // Whether a task to drain |completed_reqs_| has been posted to |callback_dispatcher_| and has
  // not yet started running.
  bool callback_task_pending_ __TA_GUARDED(callback_lock_) = false;

  // list of requests that need to have client's completion callback called
  UnownedRequestQueue completed_reqs_ __TA_GUARDED(callback_lock_);

  // Updated only while holding |callback_lock_|; read lock-free from |callback_queue_lazy_values_|.
  std::atomic<size_t> callback_queue_depth_{0};
  size_t max_callback_queue_depth_ __TA_GUARDED(callback_lock_) = 0;

  // mutex that protects the callback_* members above
  fbl::Mutex callback_lock_ __TA_ACQUIRED_AFTER(ep0_cancel_lock_);

  // Set when `Control()` abandons an unreturned EP0 transfer so teardown cancels EP0 even if
  // `eps_[0].pending_reqs` is empty.
  std::atomic<bool> has_abandoned_control_{false};

  // Number of in-flight `req->direct` EP0 transfers queued via `ControlRequestQueue()` so teardown
  // cancels EP0 even though direct requests bypass `eps_[0].pending_reqs`.
  std::atomic<size_t> active_direct_ep0_reqs_{0};

  size_t parent_req_size_;

  fbl::RefPtr<UsbWaiterInterface> waiter_;

  UsbProtocolServer usb_server_;
  async_dispatcher_t* const dispatcher_;
  fidl::ServerBindingGroup<fuchsia_hardware_usb_device::Device> device_bindings_;

  // Banjo protocols served to the child driver through |compat_server_|.
  compat::BanjoServer usb_banjo_server_{ZX_PROTOCOL_USB, this, &usb_protocol_ops_};
  compat::BanjoServer usb_bus_banjo_server_{ZX_PROTOCOL_USB_BUS, this, &usb_bus_protocol_ops_};
  std::optional<compat::DeviceServer> compat_server_;

  driver_devfs::Connector<fuchsia_hardware_usb_device::Device> devfs_connector_{
      fit::bind_member<&UsbDevice::ServeDevfs>(this)};

  // Set by AddChild().
  std::string name_;
  std::shared_ptr<fdf::OutgoingDirectory> outgoing_;
  RemovedCallback on_removed_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> controller_;

  // Signaled when the node controller channel is closed, which means the child node was removed.
  // Declared after |controller_| so the wait is cancelled before the channel is closed.
  async::WaitMethod<UsbDevice, &UsbDevice::OnControllerClosed> controller_wait_{this};
  bool node_removed_ = false;

  inspect::Node inspect_node_;
  inspect::UintProperty hub_id_property_;
  inspect::StringProperty speed_property_;
  inspect::UintProperty vid_property_;
  inspect::UintProperty pid_property_;
  inspect::UintProperty device_class_property_;
  inspect::UintProperty device_subclass_property_;
  inspect::UintProperty device_protocol_property_;
  inspect::UintProperty current_config_property_;
  inspect::UintProperty endpoint_resets_property_;
  inspect::UintProperty control_transfer_errors_property_;
  inspect::UintProperty reinit_without_reset_errors_property_;
  inspect::UintProperty descriptor_retries_property_;
  inspect::UintProperty max_callback_queue_depth_property_;
  // Declared last so the lazy link is unregistered before |callback_queue_depth_| is destroyed.
  inspect::LazyNode callback_queue_lazy_values_;
};

}  // namespace usb_bus

template <>
struct std::formatter<fuchsia_hardware_usb_descriptor::UsbSpeed>
    : std::formatter<std::string_view> {
  auto format(const fuchsia_hardware_usb_descriptor::UsbSpeed speed, format_context& ctx) const {
    std::string_view fmt = "unknown";
    switch (speed) {
      case fuchsia_hardware_usb_descriptor::UsbSpeed::kFull:
        fmt = "full";
        break;
      case fuchsia_hardware_usb_descriptor::UsbSpeed::kLow:
        fmt = "low";
        break;
      case fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh:
        fmt = "high";
        break;
      case fuchsia_hardware_usb_descriptor::UsbSpeed::kSuper:
        fmt = "super";
        break;
      case fuchsia_hardware_usb_descriptor::UsbSpeed::kEnhancedSuper:
        fmt = "enhanced_super";
        break;
      default:
        break;
    }
    return std::formatter<std::string_view>::format(fmt, ctx);
  }
};

#endif  // SRC_DEVICES_USB_DRIVERS_USB_BUS_USB_DEVICE_H_
