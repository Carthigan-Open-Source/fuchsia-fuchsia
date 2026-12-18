// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_PERIPHERAL_USB_PERIPHERAL_H_
#define SRC_DEVICES_USB_DRIVERS_USB_PERIPHERAL_USB_PERIPHERAL_H_

#include <fidl/fuchsia.boot.metadata/cpp/fidl.h>
#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.driver.metadata/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.dci/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.peripheral/cpp/wire.h>
#include <lib/async/cpp/executor.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/fit/function.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/fpromise/scope.h>
#include <lib/trace/event.h>
#include <lib/zx/channel.h>
#include <zircon/errors.h>

#include <algorithm>
#include <array>
#include <format>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string_view>
#include <utility>

#include <usb-inspect/usb-inspect.h>
#include <usb/descriptors.h>

#include "src/devices/usb/drivers/usb-peripheral/usb-dci-interface-server.h"
#include "src/devices/usb/drivers/usb-peripheral/usb-function.h"
#include "src/devices/usb/drivers/usb-peripheral/usb_peripheral_config.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

/*
    THEORY OF OPERATION

    This driver is responsible for USB in the peripheral role, that is,
    acting as a USB device to a USB host.
    It serves as the central point of coordination for the peripheral role.
    It is configured via the fuchsia.hardware.usb.peripheral.Device FIDL protocol
    (or via structured configuration in Start()). Based on this configuration,
    it creates child nodes that serve fuchsia.hardware.usb.function.UsbFunction.
    These child nodes are bind points for USB function drivers, which implement
    USB interfaces for particular functions (such as USB ethernet, ADB, or VSOCK).

    This driver binds to a parent Device Controller Interface (DCI) driver via the
    fuchsia.hardware.usb.dci.UsbDci FIDL service and registers a
    fuchsia.hardware.usb.dci.UsbDciInterface server (hosted on the driver's
    single synchronized dispatcher by UsbDciInterfaceServer) to receive host
    connection, speed, and control transfer events.

    Lifecycle and state coordination are governed by two explicit state machines:
    - UsbPeripheral::DeviceState tracks the controller and configuration lifecycle
      (from kNoConfiguration and kWaitForFunctionBind through kStarting,
      kPeripheralReady, and kHostConnected, as well as the teardown states
      kUnregisteringFunction, kClearingFunctions, and kStoppingDriver).
    - UsbFunction::FunctionState tracks each function's binding and
      UsbFunctionInterface::SetConfigured RPC state, coalescing concurrent
      unconfiguration requests across host disconnects, function unregistrations,
      and configuration teardowns before stopping the DCI controller or removing
      child nodes.
*/

namespace usb_peripheral {

class UsbFunction;

using ConfigurationDescriptor =
    ::fidl::VectorView<fuchsia_hardware_usb_peripheral::wire::FunctionDescriptor>;
using fuchsia_hardware_usb_peripheral::wire::DeviceDescriptor;
using fuchsia_hardware_usb_peripheral::wire::FunctionDescriptor;

struct UsbConfiguration {
  explicit UsbConfiguration(uint8_t index) : index(index) {}

  static constexpr uint8_t MAX_INTERFACES = 32;
  // Indices of the functions associated with this configuration
  std::vector<size_t> functions;
  // USB configuration descriptor, synthesized from our functions' descriptors.
  std::vector<uint8_t> config_desc;

  // Map from interface number to function index.
  std::optional<size_t> interface_map[MAX_INTERFACES];
  // Map from interface number to current alternate setting (USB 2.0 § 9.4.4).
  uint8_t alternate_setting[MAX_INTERFACES] = {0};
  const uint8_t index;
};

// This is the main class for the USB peripheral role driver.
// It binds against the USB DCI driver device and manages a list of UsbFunction devices,
// one for each USB function in the peripheral role configuration.
class UsbPeripheral : public fdf::DriverBase2,
                      public fidl::WireServer<fuchsia_hardware_usb_peripheral::Device> {
 public:
  // The driver uses a formal state machine to manage the lifecycle of configurations
  // and host connections. This ensures that resources (child nodes, DCI mode) are
  // handled safely during asynchronous events like host (dis)connects or driver
  // teardown.
  //
  // State Machine:
  //
  // kNoConfiguration:
  //   Initial state. No active configuration. Functions can be added to the staging area.
  //   Transitions:
  //     -> kWaitForFunctionBind: Occurs when a configuration is committed (SetConfiguration()
  //        or SetDefaultConfig()). Child nodes are published.
  //     -> kClearingFunctions: Occurs on ClearFunctions().
  //     -> kStoppingDriver: Occurs on Stop().
  //
  // kWaitForFunctionBind:
  //   Configuration committed. Child nodes are published. Waiting for function drivers to bind.
  //   Transitions:
  //     -> kStarting: Occurs when all functions have registered.
  //     -> kClearingFunctions: Occurs on ClearFunctions().
  //     -> kStoppingDriver: Occurs on Stop().
  //
  // kStarting:
  //   All functions have registered. Starting the DCI controller.
  //   Transitions:
  //     -> kPeripheralReady: Occurs when StartController() succeeds.
  //     -> kHostConnected: Occurs if the host connects (SetConnected(true)) while
  //        StartController() is in flight.
  //     -> kWaitForFunctionBind: Occurs if StartController() fails.
  //     -> kUnregisteringFunction: Occurs if a function unregisters while starting.
  //     -> kClearingFunctions: Occurs on ClearFunctions().
  //     -> kStoppingDriver: Occurs on Stop().
  //
  // kPeripheralReady:
  //   All functions have registered. DCI is active. Ready for a USB host to connect.
  //   Transitions:
  //     -> kHostConnected: Occurs when a USB host connects.
  //     -> kUnregisteringFunction: Occurs if a function is unregistered (`Deconfigure` / unbind).
  //     -> kClearingFunctions: Occurs on ClearFunctions().
  //     -> kStoppingDriver: Occurs on Stop().
  //
  // kHostConnected:
  //   USB host has performed enumeration and selected a configuration. Data paths are active.
  //   Transitions:
  //     -> kPeripheralReady: Occurs when the host disconnects and all functions finish
  //     unconfiguring.
  //     -> kUnregisteringFunction: Occurs if a function is unregistered (`Deconfigure` / unbind).
  //     -> kClearingFunctions: Occurs on ClearFunctions().
  //     -> kStoppingDriver: Occurs on Stop().
  //
  // kUnregisteringFunction:
  //   A single function unregistered while the controller was active. Unconfiguring remaining
  //   functions and stopping the controller before returning to `kWaitForFunctionBind`.
  //   Transitions:
  //     -> kWaitForFunctionBind: Once remaining functions finish unconfiguring and DCI stops.
  //     -> kClearingFunctions: Occurs if ClearFunctions() is called during unregistration.
  //     -> kStoppingDriver: Occurs if Stop() is called during unregistration.
  //
  // kClearingFunctions:
  //   Configuration clear in progress (`ClearFunctions()`). Unconfiguring all functions, stopping
  //   the controller, and removing child nodes.
  //   Transitions:
  //     -> kNoConfiguration: When all functions are cleared.
  //     -> kStoppingDriver: Occurs if Stop() is called while clearing functions.
  //
  // kStoppingDriver:
  //   Terminal driver shutdown in progress (`Stop()`).
  enum class DeviceState : uint8_t {
    kNoConfiguration,
    kWaitForFunctionBind,
    kStarting,
    kPeripheralReady,
    kHostConnected,
    kUnregisteringFunction,
    kClearingFunctions,
    kStoppingDriver,
  };

  // Records why an EP0 session ended so late FIDL replies can choose log severity after teardown
  // has already returned to an idle state.
  enum class Ep0EndReason : uint8_t {
    kActive,
    kReconfigured,
    kDisconnected,
    kUnexpectedUnbind,
    kIntentionalTeardown,
  };

  static constexpr std::string_view kDriverName = "usb_device";
  static constexpr std::string_view kChildNodeName = "usb-peripheral";

  UsbPeripheral() : fdf::DriverBase2(kDriverName) {}
  ~UsbPeripheral() override;

  static constexpr uint8_t kMaxInterfaces = UsbConfiguration::MAX_INTERFACES;
  static constexpr uint8_t kMaxStrings = 255;
  static constexpr uint8_t kMaxStringLength = 126;

  // OUT endpoints are in range 1 - 15, IN endpoints are in range 17 - 31.
  static constexpr uint8_t kOutEpStart = 1;
  static constexpr uint8_t kOutEpEnd = 15;
  static constexpr uint8_t kInEpStart = 17;
  static constexpr uint8_t kInEpEnd = 31;

  // fdf::DriverBase2 implementation.
  void Start(fdf::DriverContext context, fdf::StartCompleter completer) override;
  void Stop(fdf::StopCompleter completer) override;

  void UsbDciCancelAll(uint8_t ep_address, fit::callback<void(zx_status_t)> callback = {});
  void UsbDciEndpointSetStall(uint8_t ep_address, fit::callback<void(zx_status_t)> callback = {});
  void UsbDciEndpointClearStall(uint8_t ep_address, fit::callback<void(zx_status_t)> callback = {});
  void UsbDciDisableEndpoint(uint8_t ep_address, fit::callback<void(zx_status_t)> callback = {});

  void UsbDciConfigureEndpoint(
      const fuchsia_hardware_usb_descriptor::wire::UsbEndpointDescriptor& ep_desc,
      const fuchsia_hardware_usb_descriptor::wire::UsbSsEpCompDescriptor& ss_comp_desc,
      fit::callback<void(zx_status_t)> callback = {});

  // fuchsia_hardware_usb_peripheral::Device protocol implementation.
  void SetConfiguration(SetConfigurationRequestView request,
                        SetConfigurationCompleter::Sync& completer) override;
  void ClearFunctions(ClearFunctionsCompleter::Sync& completer) override;
  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override;
  void SetStateChangeListener(SetStateChangeListenerRequestView request,
                              SetStateChangeListenerCompleter::Sync& completer) override;
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_usb_peripheral::Device> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override;

  zx_status_t SetDeviceDescriptor(DeviceDescriptor desc);
  // Validates a function and returns the number of interfaces it uses on
  // success.
  zx::result<uint8_t> ValidateFunction(size_t function_index, void* descriptors, size_t length);
  void FunctionRegistered(fit::callback<void(zx_status_t)> callback);
  void CheckAndStartController(fit::callback<void(zx_status_t)> callback);
  void StartController(fit::callback<void(zx_status_t)> callback);
  void StopController(fit::callback<void(zx_status_t)> callback);
  // Handles unregistration of a single USB function (`Deconfigure` or channel closure).
  //
  // `intentional` is true only when triggered by an explicit `UsbFunction::Deconfigure()` call.
  //
  // Callback Semantics (`on_complete`, optional):
  // - Invocation: If non-null, invoked on `dispatcher()` exactly once after remaining functions
  //   have finished unconfiguring and the DCI controller has stopped (or synchronously if the
  //   controller was not active).
  void FunctionUnregistered(size_t function_index, bool intentional,
                            fit::callback<void()> on_complete = nullptr);
  void FunctionCleared(size_t function_index, uint64_t config_generation);

  DeviceState SnapshotState() const { return state_; }

  size_t active_functions_count() const { return active_functions_count_; }

  void IncrementActiveFunctions() { active_functions_count_++; }

  void DecrementActiveFunctions(uint64_t config_generation) {
    if (config_generation < config_generation_) {
      fdf::info(
          "UsbPeripheral: Discarding DecrementActiveFunctions from old config generation {} (current {})",
          config_generation, config_generation_);
      return;
    }
    if (active_functions_count_ > 0) {
      active_functions_count_--;
    } else {
      fdf::warn("DecrementActiveFunctions called when active_functions_count_ is already 0.");
    }
  }

  bool IsPeripheralStopping() const;
  // Returns true while an intentional teardown (`Deconfigure()`, `ClearFunctions()`, or `Stop()`)
  // is active or deferred behind `AddFunctionDevices()`.
  bool IsIntentionalTeardown() const {
    return state_ == DeviceState::kClearingFunctions || state_ == DeviceState::kStoppingDriver ||
           (state_ == DeviceState::kUnregisteringFunction && intentional_unregister_) ||
           pending_clear_after_add_.has_value();
  }
  // Returns the current EP0 session's end-reason token for late-reply log-severity checks only.
  std::shared_ptr<const Ep0EndReason> ep0_session_end_reason() const {
    return ep0_session_.end_reason();
  }
  // Returns true if intentional teardown is currently active or `end_reason` is
  // `kIntentionalTeardown`. Used only to select log severity for late replies.
  bool IsIntentionalTeardownFor(Ep0EndReason end_reason) const {
    return IsIntentionalTeardown() || end_reason == Ep0EndReason::kIntentionalTeardown;
  }

  void SetState(DeviceState state);

  bool HasPendingSetConfiguration() const { return pending_set_configuration_.has_value(); }

  fdescriptor::UsbMode SnapshotUsbMode() const { return cur_usb_mode_; }

  void SetUsbMode(fdescriptor::UsbMode mode) {
    cur_usb_mode_ = mode;
    dci_inspect_.UpdateUsbMode(mode);
  }

  struct StringDescriptor {
    std::string text;
    std::optional<size_t> function_index;
    bool allocated = false;
  };

  struct ResourceAllocations {
    std::vector<uint8_t> interface_nums;
    std::vector<uint8_t> endpoint_addrs;
    std::vector<uint8_t> string_indices;
  };

  void AllocResources(size_t function_index, uint8_t interface_count,
                      std::vector<fuchsia_hardware_usb_function::EndpointResource> endpoints,
                      std::vector<std::string> strings,
                      fit::callback<void(zx::result<ResourceAllocations>)> callback);

  bool ValidateEndpoint(size_t function_index, uint8_t ep_address) const;

  void ReleaseResources(size_t function_index);

  // Returns currently allocated resources for the given function.
  // For testing purposes only.
  ResourceAllocations GetResourceAllocations(size_t function_index);

  inline const fidl::WireClient<fuchsia_hardware_usb_dci::UsbDci>& dci() const { return dci_; }

  void ConnectToEndpoint(uint8_t ep_address,
                         fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> ep,
                         fit::callback<void(zx_status_t)> callback);
  void DisconnectEndpoint(uint8_t ep_address, fit::callback<void(zx_status_t)> callback);
  void DisconnectFunctionEndpoint(size_t function_index, uint8_t ep_address,
                                  fit::callback<void(zx_status_t)> callback);

  const usb_device_descriptor_info_t& device_desc() { return device_desc_; }
  void SetBcdUsbForTesting(uint16_t bcd_usb) { device_desc_.bcd_usb = htole16(bcd_usb); }
  bool HasActiveFunctionsForTesting() const { return HasActiveFunctions(); }
  size_t functions_count_for_testing() const { return functions_.size(); }
  size_t allocated_strings_count_for_testing() const {
    return std::ranges::count_if(strings_, [](const StringDescriptor& s) { return s.allocated; });
  }

  // Updates host connection status and, on disconnect, drains `UsbFunction::Unconfigure()` across
  // all functions before transitioning back to `kPeripheralReady`.
  //
  // Callback Semantics (`on_complete`, optional):
  // - Invocation: If non-null, invoked on `dispatcher()` exactly once: synchronously on connect
  //   (or if no functions need unconfiguring), or asynchronously after all functions finish
  //   unconfiguring (or clearing) on disconnect.
  void OnHostConnectionChanged(bool connected, fit::callback<void()> on_complete = nullptr);
  inspect::Node& inspect_node() { return usb_peripheral_node_; }
  const inspect::Inspector& inspector() const { return inspector_->inspector(); }

  inline usb_inspect::DciInspect& dci_inspect() { return dci_inspect_; }

 private:
  DISALLOW_COPY_ASSIGN_AND_MOVE(UsbPeripheral);

  // Considered part of the private impl.
  friend class UsbDciInterfaceServer;

  // Owns in-flight EP0 control completers for one active session on the driver's synchronized
  // dispatcher. Uses tracked handles instead of `fpromise::scope` because raw FIDL `.Then()`
  // callbacks are not `fpromise` promises and `SetConfiguration()` resets the session from inside
  // its own join continuation, where `fpromise::scope::exit()` is non-reentrant.
  class Ep0Session {
    struct State;

   public:
    using EndReason = Ep0EndReason;
    using Completer = fit::callback<void(zx::result<std::vector<uint8_t>>)>;

    class Handle {
     public:
      Handle() = default;
      Handle(Handle&&) = default;
      Handle& operator=(Handle&&) = default;
      Handle(const Handle&) = delete;
      Handle& operator=(const Handle&) = delete;

      // Returns true while the tracked completer is still pending in its originating session.
      bool is_active() const;
      // Removes and returns the tracked completer, or an empty callback if already completed or
      // aborted by `Reset()`.
      Completer Take();
      // Completes the tracked request if it is still pending; otherwise does nothing.
      void Complete(zx::result<std::vector<uint8_t>> result);
      void Complete(zx_status_t status);

      EndReason end_reason() const;

     private:
      friend class Ep0Session;
      Handle(std::shared_ptr<State> state, uint64_t id) : state_(std::move(state)), id_(id) {}

      // `Reset()` drains `State::pending` immediately (and `~UsbPeripheral()` resets before
      // destruction), so retaining `State` keeps only the empty map and `end_reason` alive.
      std::shared_ptr<State> state_;
      uint64_t id_ = 0;
    };

    Ep0Session() = default;
    ~Ep0Session();
    Ep0Session(const Ep0Session&) = delete;
    Ep0Session& operator=(const Ep0Session&) = delete;
    Ep0Session(Ep0Session&&) = delete;
    Ep0Session& operator=(Ep0Session&&) = delete;

    Handle Track(Completer completer);
    Handle Track(fit::callback<void(zx_status_t)> completer);

    // Marks the current session with `reason`, swaps in a fresh active session (expiring all
    // existing `Handle`s), and returns pending completers ordered by monotonic insertion ID.
    std::map<uint64_t, Completer> Reset(EndReason reason);

    std::shared_ptr<const EndReason> end_reason() const { return {state_, &state_->end_reason}; }

   private:
    struct State {
      EndReason end_reason = EndReason::kActive;
      uint64_t next_id = 0;
      std::map<uint64_t, Completer> pending;
    };

    std::shared_ptr<State> state_ = std::make_shared<State>();
  };

  // Resets `ep0_session_` with `reason` and synchronously aborts all pending EP0 completers with
  // `ZX_ERR_NOT_SUPPORTED` for `kIntentionalTeardown` or `ZX_ERR_CANCELED` otherwise. Does not
  // clear `pending_set_configuration_`.
  void ResetEp0Session(Ep0EndReason reason);

  // Clears tracked stall and enabled state (advancing per-endpoint sequence fences) for all
  // endpoints currently mapped to `function_index`.
  void ClearFunctionEndpoints(size_t function_index);

  // Sequentially dispatches a control request to `functions` starting at `index`. When
  // `is_device_recipient` is true, advances to the next function if the current function fails
  // without a fatal FIDL transport error. Completes `handle` once unless the session resets first.
  void DispatchControlToFunctions(const fdescriptor::wire::UsbSetup& setup,
                                  std::vector<uint8_t> write_data,
                                  std::vector<std::weak_ptr<UsbFunction>> functions, size_t index,
                                  bool is_device_recipient, Ep0Session::Handle handle);

  // Handles a USB control transfer from the DCI driver. `completer` is invoked exactly once
  // (synchronously for immediate descriptor/status replies, or asynchronously on `dispatcher()`
  // when delegated to `SetConfiguration`, `SetInterface`, or function drivers).
  void CommonControl(const fdescriptor::wire::UsbSetup& setup,
                     std::span<const uint8_t> write_buffer,
                     fit::callback<void(zx::result<std::vector<uint8_t>>)> completer);
  void InitializeDciAsync(usb_peripheral_config::Config config);
  void CompleteInit(usb_peripheral_config::Config config);
  void FinishInit(const usb_peripheral_config::Config& config);
  void CompleteStart(zx::result<> status);
  void CompleteStop(zx::result<> status);
  void ClearEndpointStalls(std::vector<uint8_t> eps_to_clear,
                           std::set<uint8_t> previously_stalled_eps,
                           fit::callback<void()> on_complete);

  // For mapping b_endpoint_address value to/from index in range 0 - 31.
  static_assert(USB_MAX_EPS == 32);
  static inline uint8_t EpAddressToIndex(uint8_t addr) {
    return static_cast<uint8_t>(((addr) & 0xF) | (((addr) & 0x80) >> 3));
  }
  static std::optional<uint8_t> TryEndpointAddressToIndex(uint8_t addr) {
    if ((addr & ~0x8Fu) != 0) {
      return std::nullopt;
    }
    return EpAddressToIndex(addr);
  }
  static inline uint8_t EpIndexToAddress(uint8_t index) {
    return static_cast<uint8_t>(((index) & 0xF) | (((index) & 0x10) << 3));
  }

  // Returns the index of the function that was added.
  zx::result<size_t> AddFunction(UsbConfiguration& config, FunctionDescriptor desc);
  // Begins the process of clearing the functions. If provided, `callback` is invoked once all
  // function child nodes have been removed and `functions_` is empty. If `stopping_driver` is true,
  // transitions to `kStoppingDriver`.
  void ClearFunctions(std::optional<fit::callback<void()>> callback = std::nullopt,
                      bool stopping_driver = false);
  void CheckAllFunctionsCleared();
  // Completes controller stop and child node removal after function teardown.
  void CompleteFunctionsTeardown(std::vector<std::weak_ptr<UsbFunction>> to_teardown);

  template <typename FidlType>
  void FetchMetadataIfExistsAsync(fidl::WireClient<fuchsia_driver_metadata::Metadata>& client,
                                  fit::callback<void(zx::result<std::optional<FidlType>>)> cb);
  void FetchBootMetadataAsync(fit::callback<void(zx::result<>)> callback);
  zx::result<std::string> ResolveSerialNumber() const;
  void UsbDciEndpointClearStallInternal(uint8_t ep_address, bool record_inspect_event,
                                        fit::callback<void(zx_status_t)> callback);
  void ClearStalledEp(uint8_t ep_address) {
    stalled_eps_.erase(ep_address);
    if (std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address)) {
      ep_stall_clear_seq_[*ep_index] = ++ep_stall_next_seq_[*ep_index];
    }
  }
  void ClearAllStalledEps() {
    stalled_eps_.clear();
    for (size_t i = 0; i < ep_stall_next_seq_.size(); ++i) {
      ep_stall_clear_seq_[i] = ++ep_stall_next_seq_[i];
    }
  }
  void CompleteAsyncClearStall(uint8_t ep_address, std::optional<uint8_t> ep_index, uint64_t seq) {
    if (!ep_index.has_value()) {
      stalled_eps_.erase(ep_address);
      return;
    }
    if (seq > ep_stall_clear_seq_[*ep_index]) {
      ep_stall_clear_seq_[*ep_index] = seq;
    }
    if (seq > ep_stall_set_seq_[*ep_index]) {
      stalled_eps_.erase(ep_address);
    }
  }
  void ClearEnabledEp(uint8_t ep_address) {
    if (std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address)) {
      enabled_eps_[*ep_index] = false;
      ep_enable_clear_seq_[*ep_index] = ++ep_enable_next_seq_[*ep_index];
    }
  }
  void ClearAllEnabledEps() {
    enabled_eps_.fill(false);
    for (size_t i = 0; i < ep_enable_next_seq_.size(); ++i) {
      ep_enable_clear_seq_[i] = ++ep_enable_next_seq_[i];
    }
  }
  void CompleteAsyncDisableEndpoint(std::optional<uint8_t> ep_index, uint64_t seq) {
    if (!ep_index.has_value()) {
      return;
    }
    if (seq > ep_enable_clear_seq_[*ep_index]) {
      ep_enable_clear_seq_[*ep_index] = seq;
    }
    if (seq > ep_enable_set_seq_[*ep_index]) {
      enabled_eps_[*ep_index] = false;
    }
  }

  void AddFunctionDevices(fit::callback<void(zx_status_t)> on_complete);
  void FinishAddFunctionDevices();
  zx_status_t GetDescriptor(uint8_t request_type, uint16_t value, uint16_t index, void* buffer,
                            size_t length, size_t* out_actual);
  zx_status_t ValidateDualSpeedSupport(std::string_view descriptor_name) const;
  zx_status_t GetConfigurationDescriptor(fdescriptor::DescriptorType desc_type,
                                         uint8_t config_index, void* buffer, size_t length,
                                         size_t* out_actual) const;
  zx_status_t GetStringDescriptor(uint8_t string_index, uint16_t lang_id, void* buffer,
                                  size_t length, size_t* out_actual) const;
  zx_status_t GetDeviceQualifierDescriptor(void* buffer, size_t length, size_t* out_actual) const;
  // Selects `alt_setting` for `interface`. `completer` is invoked exactly once on `dispatcher()`:
  // on completion, on rejection, or immediately when the EP0 session resets.
  void SetInterface(uint8_t interface, uint8_t alt_setting,
                    fit::callback<void(zx_status_t)> completer);
  // Applies `configuration` across all functions. `completer` is invoked exactly once (on
  // `dispatcher()`, or synchronously if rejected/canceled) with ZX_OK, ZX_ERR_NOT_SUPPORTED if
  // rejected or aborted by intentional teardown (`Deconfigure`, `ClearFunctions`, or `Stop`),
  // ZX_ERR_CANCELED if superseded or interrupted by host disconnect or unexpected function
  // unbind, or the first function error encountered.
  void SetConfiguration(uint8_t configuration, fit::callback<void(zx_status_t)> completer);
  void SetDefaultConfig(const std::vector<FunctionDescriptor>& functions,
                        fit::callback<void(zx_status_t)> on_complete);

  zx_status_t AllocInterface(size_t function_index, uint8_t* out_intf_num);
  struct AllocContext {
    size_t function_index = 0;
    uint64_t config_generation = 0;
    uint64_t release_generation = 0;
    std::vector<fuchsia_hardware_usb_function::EndpointResource> endpoints;
    ResourceAllocations allocations;
    std::vector<uint8_t> allocated_strings;
    static_assert(USB_MAX_EPS <= 32, "connected_endpoints_mask assumes at most 32 endpoints");
    uint32_t connected_endpoints_mask = 0;
    size_t endpoint_index = 0;
    size_t connect_index = 0;
    fit::callback<void(zx::result<ResourceAllocations>)> callback;
  };

  uint64_t GetReleaseGeneration(size_t function_index) const {
    return function_index < resource_release_generations_.size()
               ? resource_release_generations_[function_index]
               : 0;
  }
  bool IsAllocCanceled(size_t function_index, uint64_t config_generation,
                       uint64_t release_generation) const {
    return IsStoppingOrClearing() || config_generation_ != config_generation ||
           function_index >= functions_.size() || functions_[function_index] == nullptr ||
           GetReleaseGeneration(function_index) != release_generation;
  }

  void AllocNextEndpoint(std::shared_ptr<AllocContext> ctx);
  void AllocEndpointAsync(size_t function_index, uint64_t config_generation,
                          uint64_t release_generation, fdescriptor::EndpointDirection direction,
                          fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info,
                          uint32_t max_packet_size,
                          fit::callback<void(zx::result<uint8_t>)> callback);
  void AllocEndpointDynamicAsync(size_t function_index, uint64_t config_generation,
                                 uint64_t release_generation,
                                 fdescriptor::EndpointDirection direction,
                                 fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info,
                                 uint32_t max_packet_size,
                                 fit::callback<void(zx::result<uint8_t>)> callback);
  void ConnectEndpoints(std::shared_ptr<AllocContext> ctx);
  void ConnectNextEndpoint(std::shared_ptr<AllocContext> ctx);
  struct EndpointTeardownTarget {
    uint8_t ep_index;
    uint8_t ep_address;
    std::optional<size_t> owner_function;
    bool disconnect = true;
    bool cancel_on_not_supported = false;
  };
  void RollbackAllocations(std::shared_ptr<AllocContext> ctx,
                           fit::callback<void()> on_complete = {});
  std::vector<EndpointTeardownTarget> RollbackLocalAllocations(
      const std::shared_ptr<AllocContext>& ctx);

  // Allocates an endpoint by choosing the best fit from the static list of endpoints
  // reported by the DCI driver via GetHardwareInfo.
  // Used when DCI does not support dynamic sizing but provides hardware info.
  zx_status_t AllocEndpointBestFit(size_t function_index, fdescriptor::EndpointDirection direction,
                                   fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info,
                                   uint32_t max_packet_size, uint8_t* out_address);

  // Legacy sequential allocation. Assigns the next available endpoint number.
  // Used when DCI does not support GetHardwareInfo.
  zx_status_t AllocEndpointLegacy(size_t function_index, fdescriptor::EndpointDirection direction,
                                  uint8_t* out_address);
  zx_status_t AllocStringDesc(std::optional<size_t> function_index, std::string desc,
                              uint8_t* out_index);
  void DisconnectEndpointForTeardown(uint8_t ep_address,
                                     fit::callback<void(zx_status_t)> on_complete = {});
  void FreeEndpointInternal(uint8_t ep_addr, std::string_view context,
                            fit::callback<void()> on_complete = {});
  void TeardownEndpoints(const std::vector<EndpointTeardownTarget>& targets,
                         std::string_view context, fit::callback<void()> on_batch_complete = {});
  void OnEndpointDisconnectedForTeardown(uint8_t ep_index, zx_status_t status);
  void OnEndpointTeardownComplete(uint8_t ep_index, fit::callback<void()> on_batch_complete = {});

  bool HasActiveFunctions() const;
  bool AllFunctionsRegistered() const;

  UsbFunction& GetFunction(size_t index);
  const UsbFunction& GetFunction(size_t index) const;

  void Connect(fidl::ServerEnd<fuchsia_hardware_usb_peripheral::Device> request) {
    TRACE_DURATION("usb-peripheral", __func__);
    bindings_.AddBinding(driver_dispatcher()->async_dispatcher(), std::move(request), this,
                         fidl::kIgnoreBindingClosure);
  }

  struct DciSupportedEndpointInfo {
    fdescriptor::wire::EndpointType endpoint_type = fdescriptor::wire::EndpointType::kBulk;
    uint16_t max_packet_size_limit = 0;
    uint64_t min_lead_time = 0;
  };
  struct DciEndpointInfo {
    uint8_t ep_address = 0;
    std::vector<DciSupportedEndpointInfo> supported_types;
  };
  bool supports_dynamic_ep_sizing_ = false;
  std::vector<DciEndpointInfo> dci_endpoints_;
  bool has_dci_hardware_info_ = false;
  // USB device descriptor set via SetConfiguration()
  usb_device_descriptor_info_t device_desc_ = {};
  // Map from endpoint index to function index.
  std::optional<size_t> endpoint_map_[USB_MAX_EPS];
  enum class EndpointTeardownState : uint8_t {
    kIdle,
    kDisconnecting,
    kDisconnected,
  };
  struct EndpointTeardownEntry {
    EndpointTeardownState state = EndpointTeardownState::kIdle;
    std::optional<size_t> owner_function;
    zx_status_t disconnect_status = ZX_OK;
    std::vector<fit::callback<void(zx_status_t)>> disconnect_waiters;
  };
  std::array<EndpointTeardownEntry, USB_MAX_EPS> endpoint_teardown_ = {};
  size_t pending_endpoint_teardowns_ = 0;
  std::vector<fit::callback<void()>> pending_endpoint_teardown_callbacks_;
  bool check_all_functions_cleared_pending_ = false;
  // Strings for USB string descriptors.
  std::vector<StringDescriptor> strings_;
  // List of usb_function_t.
  std::vector<UsbConfiguration> configurations_;
  // Current USB mode.
  fdescriptor::UsbMode cur_usb_mode_ = fdescriptor::UsbMode::kNone;
  // True if we are connected to a host.
  bool connected_ = false;
  // Current configuration number selected via StandardRequest::SET_CONFIGURATION
  // (will be 0 or 1 since we currently do not support multiple configurations).
  // 0 indicates that the device is unconfigured and should not accept USB requests
  // other than StandardRequest::SET_CONFIGURATION or requests targeting descriptors
  uint8_t configuration_ = 0;
  // USB connection speed.
  fdescriptor::UsbSpeed speed_ = fdescriptor::UsbSpeed::kUndefined;

  // Registered listener
  fidl::WireSharedClient<fuchsia_hardware_usb_peripheral::Events> listener_;

  DeviceState state_ = DeviceState::kNoConfiguration;
  bool start_in_progress_ = false;
  bool stop_in_progress_ = false;
  std::vector<fit::callback<void(zx_status_t)>> pending_stop_callbacks_;

  // Returns true if the peripheral is undergoing teardown or stopping.
  //
  // Includes `kUnregisteringFunction` because when a single function unbinds or calls
  // `Deconfigure()`, the peripheral takes the controller offline: it unconfigures remaining
  // functions cleanly while hardware is live, stops the DCI controller, and returns to
  // `kWaitForFunctionBind`. While this hardware teardown is in flight, the peripheral is actively
  // decommissioning endpoints and must reject incoming `SetConfiguration()` or `SetInterface()`
  // requests from the host.
  bool IsStoppingOrClearing() const {
    return IsIntentionalTeardown() || state_ == DeviceState::kUnregisteringFunction;
  }

  // Returns true if `status` is a DCI cancellation or endpoint-disabled error expected when
  // intentional teardown interrupts an in-flight DCI command (such as `CancelAll`,
  // `EndpointSetStall`, or `EndpointClearStall`).
  static bool IsDciTeardownError(zx_status_t status) {
    return status == ZX_ERR_CANCELED || status == ZX_ERR_IO_NOT_PRESENT ||
           status == ZX_ERR_BAD_STATE;
  }

  // Returns ZX_ERR_NOT_SUPPORTED when an EP0 control request is aborted by intentional teardown
  // (Deconfigure, ClearFunctions, or Stop), or ZX_ERR_CANCELED for host disconnects and unexpected
  // runtime failures.
  zx_status_t TeardownCancelStatus() const {
    return IsIntentionalTeardown() ? ZX_ERR_NOT_SUPPORTED : ZX_ERR_CANCELED;
  }

  // Registers `on_complete` with the active or newly-started unconfigure batch.
  //
  // - If `prioritize_callback` is true (used by `OnHostConnectionChanged(false)`), `on_complete`
  //   is queued in `pending_disconnect_callbacks_` ahead of teardown callbacks so that incoming
  //   `UsbDciInterface::SetConnected(false)` FIDL calls are replied to before the peripheral
  //   issues an outgoing `UsbDci::StopController()` call to the DCI driver.
  // - If a batch is already in flight (`unconfiguring_functions_ == true`), returns an empty
  //   vector (`on_complete` will be invoked when the in-flight batch finishes).
  // - If no functions are present in `functions_`, moves all queued callbacks into
  //   `*out_immediate_callbacks` to be invoked immediately, and returns an empty vector.
  // - Otherwise, sets `unconfiguring_functions_ = true` and returns the active functions to pass
  //   to `ScheduleUnconfigureBatch()`.
  std::vector<std::shared_ptr<UsbFunction>> BeginUnconfigureFunctions(
      fit::callback<void()> on_complete, bool prioritize_callback,
      std::vector<fit::callback<void()>>* out_immediate_callbacks);

  // Dispatches `UsbFunction::Unconfigure()` across `functions_to_unconfigure` (if non-empty) or
  // invokes `immediate_callbacks` (if non-empty).
  void ScheduleUnconfigureBatch(std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure,
                                std::vector<fit::callback<void()>> immediate_callbacks);

  // Takes all queued callbacks from `pending_disconnect_callbacks_` followed by
  // `pending_unconfigure_callbacks_`.
  std::vector<fit::callback<void()>> TakePendingUnconfigureCallbacks();
  // Finalizes disconnect state transitions once all functions finish unconfiguring and invokes
  // `on_complete` (which replies to the held `SetConnected(false)` FIDL completer).
  void OnDisconnectUnconfigureComplete(fit::callback<void()> on_complete);

  void InitInspect();

  std::vector<fit::callback<void()>> on_all_functions_cleared_;
  std::set<uint8_t> stalled_eps_;
  // Per-endpoint issue/commit sequence numbers so async stall/clear/disable completions preserve
  // issue-order semantics and stale in-flight completions never clobber newer operations.
  std::array<uint64_t, USB_MAX_EPS> ep_stall_next_seq_ = {};
  std::array<uint64_t, USB_MAX_EPS> ep_stall_set_seq_ = {};
  std::array<uint64_t, USB_MAX_EPS> ep_stall_clear_seq_ = {};
  // Tracks which physical endpoints are currently enabled via `ConfigureEndpoint`, guarded by
  // issue-order enable/disable sequence numbers so stale async completions never corrupt state.
  std::array<bool, USB_MAX_EPS> enabled_eps_ = {};
  std::array<uint64_t, USB_MAX_EPS> ep_enable_next_seq_ = {};
  std::array<uint64_t, USB_MAX_EPS> ep_enable_set_seq_ = {};
  std::array<uint64_t, USB_MAX_EPS> ep_enable_clear_seq_ = {};
  // Monotonic per-endpoint generation counter incremented whenever an endpoint's
  // hardware data toggle and halt state are reset (transitioning from disabled to
  // configured via `ConfigureEndpoint`, or via `EndpointClearStall`).
  std::array<uint64_t, USB_MAX_EPS> ep_reset_gen_ = {};

  UsbDciInterfaceServer intf_srv_{this};

  fidl::ServerBindingGroup<fuchsia_hardware_usb_peripheral::Device> bindings_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> child_controller_;
  std::shared_ptr<fdf::Namespace> incoming_;
  std::optional<fuchsia_boot_metadata::SerialNumberMetadata> serial_number_metadata_;
  std::optional<fuchsia_boot_metadata::MacAddressMetadata> mac_address_metadata_;

  uint64_t unconfigure_all_count_ = 0;
  uint64_t unconfigure_all_error_count_ = 0;
  int64_t last_unconfigure_all_duration_ns_ = 0;
  int64_t max_unconfigure_all_duration_ns_ = 0;

  size_t active_functions_count_ = 0;
  uint64_t config_generation_ = 0;
  // Per-function generation bumped by `ReleaseResources()` so in-flight `AllocResources`
  // chains abort and roll back cleanly when a `UsbFunction` client disconnects mid-allocation.
  std::vector<uint64_t> resource_release_generations_;
  // True while a batch of parallel `UsbFunction::Unconfigure()` FIDL calls is in flight.
  // Prevents re-entrant unconfiguration batches during disconnect storms or concurrent teardowns.
  bool unconfiguring_functions_ = false;
  // True while a `SetConfiguration()` batch is actively configuring/unconfiguring functions.
  // Serializes overlapping `SET_CONFIGURATION` requests from the host.
  bool configuring_functions_ = false;
  // Disconnect completion callbacks from `OnHostConnectionChanged(false)` waiting for the
  // in-flight unconfiguration batch to finish. Drained before `pending_unconfigure_callbacks_` so
  // `UsbDciInterface::SetConnected(false)` replies before `StopController()` is called.
  std::vector<fit::callback<void()>> pending_disconnect_callbacks_;
  // Teardown completion callbacks from `FunctionUnregistered()` and `ClearFunctions()` waiting for
  // the in-flight unconfiguration batch to finish before stopping DCI or removing child nodes.
  std::vector<fit::callback<void()>> pending_unconfigure_callbacks_;

  struct PendingSetConfiguration {
    uint8_t configuration;
    fit::callback<void(zx_status_t)> completer;
  };
  std::optional<PendingSetConfiguration> pending_set_configuration_;
  bool clear_in_progress_ = false;
  bool adding_functions_ = false;
  bool check_functions_cleared_after_add_ = false;
  size_t pending_add_children_ = 0;
  fit::callback<void(zx_status_t)> pending_add_functions_completer_;
  struct PendingClearFunctions {
    std::vector<fit::callback<void()>> callbacks;
    bool stopping_driver = false;
  };
  std::optional<PendingClearFunctions> pending_clear_after_add_;
  // True while `state_ == kUnregisteringFunction` was entered or joined by `Deconfigure()`.
  // Cleared automatically in `SetState()` when leaving `kUnregisteringFunction`.
  bool intentional_unregister_ = false;

  // Declare Inspect members after all driver state fields so lazy callbacks unregister during
  // destruction before any state member is destroyed.
  std::optional<inspect::ComponentInspector> inspector_;
  inspect::Node usb_peripheral_node_;
  usb_inspect::DciInspect dci_inspect_;
  inspect::LazyNode hardware_info_node_;
  inspect::LazyNode peripheral_state_node_;
  inspect::LazyNode functions_node_;

  std::optional<fdf::StartCompleter> start_completer_;
  std::optional<fdf::StopCompleter> stop_completer_;

  // Declared after `intf_srv_` and `dci_inspect_` and before `functions_` and the async clients.
  // Explicitly reset in `~UsbPeripheral()` while `intf_srv_` and `dci_inspect_` are still alive.
  Ep0Session ep0_session_;

  // `UsbFunction` is wrapped in `shared_ptr` so weak pointers can guard callbacks from its FIDL
  // clients. Declared after Inspect and state members, and before `dci_`, `executor_`, and
  // `scope_`, so all in-flight promises and DCI callbacks are canceled first and `functions_`
  // destroys every `UsbFunction` while `UsbPeripheral` state and Inspect are valid. Note that
  // `~dci_()` synchronously passivates `.Then()` lambda bodies, but reclaims `ResponseContext`
  // storage asynchronously on a teardown task; therefore `dci_` `.Then()` callbacks must not
  // capture owning `std::shared_ptr<UsbFunction>` handles.
  std::vector<std::shared_ptr<UsbFunction>> functions_;

  // Must be declared last so that `scope_`, `executor_`, and async FIDL clients are destroyed
  // first, synchronously destroying in-flight `fpromise` continuations and passivating async
  // `.Then()` callbacks before `functions_`, Inspect, or any driver state is destroyed.
  fidl::WireClient<fuchsia_hardware_usb_dci::UsbDci> dci_;
  fidl::Client<fuchsia_driver_framework::Node> parent_node_;
  fidl::Client<fuchsia_driver_framework::Node> child_node_;
  fidl::WireClient<fuchsia_driver_metadata::Metadata> serial_metadata_client_;
  fidl::WireClient<fuchsia_driver_metadata::Metadata> mac_metadata_client_;
  std::unique_ptr<async::Executor> executor_;
  fpromise::scope scope_;
};

}  // namespace usb_peripheral

template <>
struct std::formatter<usb_peripheral::UsbPeripheral::DeviceState>
    : std::formatter<std::string_view> {
  auto format(usb_peripheral::UsbPeripheral::DeviceState state, std::format_context& ctx) const {
    std::string_view name = "<unknown>";
    switch (state) {
      case usb_peripheral::UsbPeripheral::DeviceState::kNoConfiguration:
        name = "kNoConfiguration";
        break;
      case usb_peripheral::UsbPeripheral::DeviceState::kWaitForFunctionBind:
        name = "kWaitForFunctionBind";
        break;
      case usb_peripheral::UsbPeripheral::DeviceState::kStarting:
        name = "kStarting";
        break;
      case usb_peripheral::UsbPeripheral::DeviceState::kPeripheralReady:
        name = "kPeripheralReady";
        break;
      case usb_peripheral::UsbPeripheral::DeviceState::kHostConnected:
        name = "kHostConnected";
        break;
      case usb_peripheral::UsbPeripheral::DeviceState::kUnregisteringFunction:
        name = "kUnregisteringFunction";
        break;
      case usb_peripheral::UsbPeripheral::DeviceState::kClearingFunctions:
        name = "kClearingFunctions";
        break;
      case usb_peripheral::UsbPeripheral::DeviceState::kStoppingDriver:
        name = "kStoppingDriver";
        break;
    }
    return std::formatter<std::string_view>::format(name, ctx);
  }
};

#endif  // SRC_DEVICES_USB_DRIVERS_USB_PERIPHERAL_USB_PERIPHERAL_H_
