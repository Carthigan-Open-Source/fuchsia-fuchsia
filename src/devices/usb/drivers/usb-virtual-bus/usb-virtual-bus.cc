// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-virtual-bus/usb-virtual-bus.h"

#include <assert.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <utility>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/alloc_checker.h>
#include <fbl/auto_lock.h>
#include <usb/usb.h>

namespace usb_virtual_bus {

namespace fvirt = fuchsia_hardware_usb_virtual_bus;
namespace fhci = fuchsia_hardware_usb_hci;
namespace fdci = fuchsia_hardware_usb_dci;
namespace fusb = fuchsia_hardware_usb_descriptor;
namespace fdfw = fuchsia_driver_framework;
namespace fdfs = fuchsia_device_fs;

const uint32_t kDeviceSlotId = 0;
const uint32_t kDeviceHubId = 0;
const fusb::UsbSpeed kDeviceSpeed = fusb::UsbSpeed::kHigh;

zx::result<std::unique_ptr<UsbVirtualHost>> UsbVirtualBus::CreateHost() {
  fbl::AllocChecker ac;
  auto child = fbl::make_unique_checked<UsbVirtualHost>(&ac, this);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  {
    zx::result result =
        outgoing()->AddService<UsbVirtualHost::Service>(child->GetInstanceHandler());
    if (result.is_error()) {
      fdf::error("Failed to add service {}", result);
      return result.take_error();
    }
  }

  {
    zx::result result = child->compat_server().Initialize(
        incoming(), outgoing(), node_name(), UsbVirtualHost::kName.c_str(),
        compat::ForwardMetadata::None(), child->GetBanjoConfig());
    if (result.is_error()) {
      return result.take_error();
    }
  }

  std::vector offers = child->compat_server().CreateOffers2();
  offers.push_back(fdf::MakeOffer2<UsbVirtualHost::Service>());
  auto properties = UsbVirtualHost::GetProperties();

  {
    zx::result result = AddChild(UsbVirtualHost::kName.c_str(), properties, offers);
    if (result.is_error()) {
      fdf::error("Failed to add child: {}", result);
      return result.take_error();
    }
    child->controller().Bind(std::move(*result), dispatcher(), child.get());
  }
  return zx::ok(std::move(child));
}

zx::result<std::unique_ptr<UsbVirtualDevice>> UsbVirtualBus::CreateDevice() {
  fbl::AllocChecker ac;
  auto child = fbl::make_unique_checked<UsbVirtualDevice>(&ac, this);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  {
    zx::result result =
        outgoing()->AddService<UsbVirtualDevice::Service>(child->GetInstanceHandler());
    if (result.is_error()) {
      fdf::error("Failed to add service {}", result);
      return result.take_error();
    }
  }

  std::vector<fdfw::Offer> offers;
  offers.push_back(fdf::MakeOffer2<UsbVirtualDevice::Service>());
  auto properties = UsbVirtualDevice::GetProperties();

  {
    zx::result result = AddChild(UsbVirtualDevice::kName.c_str(), properties, offers);
    if (result.is_error()) {
      fdf::error("Failed to add child: {}", result);
      return result.take_error();
    }
    child->controller().Bind(std::move(*result), dispatcher(), child.get());
  }
  return zx::ok(std::move(child));
}

template <typename T>
zx::result<> UsbVirtualBus::RemoveChild() {
  auto& child = get<T>();
  if (!child) {
    return zx::ok();
  }

  if (!child->controller().is_valid()) {
    FinishRemove<T>();
    return zx::ok();
  }

  fidl::OneWayStatus result = child->controller()->Remove();
  if (!result.ok()) {
    // If |Remove()| failed with a transport error, |SendOneWay| may have already invoked
    // |on_fidl_error| -> |FinishRemove<T>()| synchronously, resetting |child|. Clean up |child|
    // explicitly if it is still alive so |Disable()| never hangs waiting for |on_fidl_error|.
    if (child) {
      FinishRemove<T>();
    }
    fdf::error("Failed to remove child: {}", result.FormatDescription().c_str());
    return zx::error(result.status());
  }
  return zx::ok();
}

void UsbVirtualBus::Serve(fidl::ServerEnd<fvirt::Bus> request) {
  bindings_.AddBinding(dispatcher(), std::move(request), this, fidl::kIgnoreBindingClosure);
}

void UsbVirtualBus::SetConnectedState(ConnectedState state) {
  if (connected_ == state) {
    return;
  }
  fdf::debug("State transition: {} -> {}", connected_, state);
  connected_ = state;
}

zx::result<> UsbVirtualBus::Start(fdf::DriverContext context) {
  incoming_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());
  node_name_ = context.node_name().value_or("");
  for (uint8_t i = 0; i < USB_MAX_EPS; i++) {
    eps_[i].Init(this, i);
  }

  zx::result connector = devfs_connector_.Bind(dispatcher());
  if (connector.is_error()) {
    fdf::error("Error creating devfs node");
    return connector.take_error();
  }

  fdfw::DevfsAddArgs devfs_args{{
      .connector = std::move(connector.value()),
      .connector_supports = fdfs::ConnectionType::kController,
  }};

  zx::result child = AddOwnedChild(kName, devfs_args);
  if (child.is_error()) {
    fdf::error("Failed to add child {}", child);
    return child.take_error();
  }
  child_ = std::move(*child);
  return zx::ok();
}

void UsbVirtualBus::CompleteCallbacks(std::vector<fit::callback<void(zx_status_t)>>& callbacks,
                                      zx_status_t status) {
  auto moved = std::move(callbacks);
  callbacks.clear();
  for (auto& cb : moved) {
    if (cb) {
      cb(status);
    }
  }
}

void UsbVirtualBus::OnStartDci(fit::callback<void(zx_status_t)> callback) {
  // Trigger the link connection sequence asynchronously when the cable is also connected.
  // Acknowledge the DCI start immediately to avoid deadlocking the peripheral driver.
  if (host_ && device_ && disable_callbacks_.empty()) {
    dci_started_ = true;
    ReconcileLinkState();
  }
  if (callback) {
    callback(ZX_OK);
  }
}

void UsbVirtualBus::OnStopDci(fit::callback<void(zx_status_t)> callback) {
  // Drop the peripheral pull-up and tear down the link asynchronously.
  dci_started_ = false;
  if (connected_ == ConnectedState::kConnecting || connected_ == ConnectedState::kDisconnecting) {
    link_reset_pending_ = true;
  }
  ReconcileLinkState();
  if (callback) {
    callback(ZX_OK);
  }
}

void UsbVirtualBus::ReconcileLinkState() {
  if (connected_ == ConnectedState::kConnecting || connected_ == ConnectedState::kDisconnecting) {
    return;
  }

  if (!disable_callbacks_.empty()) {
    if (connected_ == ConnectedState::kConnected) {
      StartDisconnect();
    } else if (!removing_children_) {
      FinishDisableDisconnect(ZX_OK);
    }
    return;
  }

  if (ShouldBeConnected()) {
    if (connected_ == ConnectedState::kDisconnected) {
      StartConnect();
    }
    return;
  }

  if (connected_ == ConnectedState::kConnected) {
    StartDisconnect();
  }
}

void UsbVirtualBus::DisconnectEndpoints() {
  for (auto& ep : eps_) {
    ep.Disconnect(ZX_ERR_IO_NOT_PRESENT);
  }
  if (host_) {
    host_->CancelPendingControls(ZX_ERR_IO_NOT_PRESENT);
  }
}

void UsbVirtualBus::StartConnect() {
  if (connected_ != ConnectedState::kDisconnected) {
    return;
  }
  SetConnectedState(ConnectedState::kConnecting);
  // We connect phases sequentially: DCI first, then HCI.
  // This ensures the device is ready to handle requests before the host sees it.
  DciSetConnected();
}

void UsbVirtualBus::StartDisconnect() {
  if (connected_ == ConnectedState::kDisconnecting) {
    return;
  }
  SetConnectedState(ConnectedState::kDisconnecting);
  DisconnectEndpoints();
  HciSetDisconnected();
}

void UsbVirtualBus::RollbackDciOnConnectFailure(zx_status_t connect_error) {
  SetConnectedState(ConnectedState::kDisconnecting);
  DisconnectEndpoints();
  if (!dci_intf_.is_valid() || !dci_connected_) {
    dci_connected_ = false;
    FinishFailedConnect(connect_error);
    return;
  }

  dci_intf_->SetConnected(false).Then(
      [this, connect_error](fidl::Result<fdci::UsbDciInterface::SetConnected>& result) mutable {
        if (result.is_error()) {
          fdf::warn("Failed to roll back DCI connection: {}",
                    result.error_value().FormatDescription().c_str());
        }
        dci_connected_ = false;
        FinishFailedConnect(connect_error);
      });
}

void UsbVirtualBus::FinishFailedConnect(zx_status_t status) {
  const bool reset_pending = std::exchange(link_reset_pending_, false);
  SetConnectedState(ConnectedState::kDisconnected);
  DisconnectEndpoints();

  if (!disable_callbacks_.empty()) {
    CompleteCallbacks(connect_callbacks_, status);
    CompleteCallbacks(disconnect_callbacks_, ZX_OK);
    FinishDisableDisconnect(ZX_OK);
    return;
  }

  if (reset_pending && ShouldBeConnected()) {
    StartConnect();
    return;
  }

  if (reset_pending && cable_connected_) {
    CompleteCallbacks(connect_callbacks_, ZX_OK);
    return;
  }

  CompleteCallbacks(connect_callbacks_, status);
  if (!cable_connected_) {
    CompleteCallbacks(disconnect_callbacks_, ZX_OK);
  }
}

void UsbVirtualBus::HciSetDisconnected() {
  if (!hci_intf_.is_valid() || !hci_connected_) {
    OnHciDisconnectCompleted(ZX_OK);
    return;
  }
  hci_intf_->RemoveDevice({kDeviceSlotId})
      .Then([this](fidl::Result<fhci::UsbHciInterface::RemoveDevice>& result) mutable {
        zx_status_t status = ZX_OK;
        if (result.is_error()) {
          status = result.error_value().is_domain_error()
                       ? ZX_ERR_INTERNAL
                       : result.error_value().framework_error().status();
        }
        OnHciDisconnectCompleted(status);
      });
}

void UsbVirtualBus::OnHciDisconnectCompleted(zx_status_t status) {
  if (status != ZX_OK) {
    fdf::warn("Failed to remove HCI device: {}", zx_status_get_string(status));
  }
  hci_connected_ = false;
  DciSetDisconnected(status);
}

void UsbVirtualBus::DciSetDisconnected(zx_status_t previous_status) {
  if (!dci_intf_.is_valid() || !dci_connected_) {
    OnDciDisconnectCompleted(previous_status);
    return;
  }
  dci_intf_->SetConnected(false).Then(
      [this, previous_status](fidl::Result<fdci::UsbDciInterface::SetConnected>& result) mutable {
        zx_status_t status = previous_status;
        if (result.is_error()) {
          zx_status_t dci_status = result.error_value().is_domain_error()
                                       ? ZX_ERR_INTERNAL
                                       : result.error_value().framework_error().status();
          if (status == ZX_OK) {
            status = dci_status;
          }
        }
        OnDciDisconnectCompleted(status);
      });
}

void UsbVirtualBus::OnDciDisconnectCompleted(zx_status_t status) {
  if (status != ZX_OK) {
    fdf::warn("Failed to disconnect DCI: {}", zx_status_get_string(status));
  }
  dci_connected_ = false;
  link_reset_pending_ = false;
  SetConnectedState(ConnectedState::kDisconnected);

  CompleteCallbacks(disconnect_callbacks_, status);

  if (!disable_callbacks_.empty()) {
    FinishDisableDisconnect(status);
    return;
  }

  if (ShouldBeConnected()) {
    StartConnect();
    return;
  }

  // If DCI dropped while Bus.Connect() was waiting on a bounce, complete the cable connect now so
  // the caller does not wait indefinitely on the peripheral pull-up.
  if (cable_connected_) {
    CompleteCallbacks(connect_callbacks_, ZX_OK);
  }
}

void UsbVirtualBus::DciSetConnected() {
  if (!dci_intf_.is_valid()) {
    SetConnectedState(ConnectedState::kDisconnected);
    CompleteCallbacks(connect_callbacks_, ZX_ERR_BAD_STATE);
    return;
  }
  ZX_DEBUG_ASSERT(!dci_connected_);

  // Set the flag early to prevent multiple SetConnected calls if we're called concurrently.
  // If it fails, we'll reset it in OnDciConnectCompleted.
  dci_connected_ = true;

  dci_intf_->SetConnected(true).Then(
      [this](fidl::Result<fdci::UsbDciInterface::SetConnected>& result) mutable {
        if (result.is_error()) {
          fdf::error("Failed to set DCI connected: {}",
                     result.error_value().FormatDescription().c_str());
          zx_status_t status = result.error_value().is_domain_error()
                                   ? ZX_ERR_INTERNAL
                                   : result.error_value().framework_error().status();
          OnDciConnectCompleted(status);
        } else {
          OnDciConnectCompleted(ZX_OK);
        }
      });
}

void UsbVirtualBus::OnDciConnectCompleted(zx_status_t status) {
  fdf::debug(
      "OnDciConnectCompleted: status={}, connected_={}, dci_connected_={}, hci_connected_={}",
      zx_status_get_string(status), connected_, dci_connected_, hci_connected_);

  if (status != ZX_OK) {
    dci_connected_ = false;
    FinishFailedConnect(status);
    return;
  }

  dci_connected_ = true;

  if (!ShouldBeConnected() || link_reset_pending_) {
    link_reset_pending_ = false;
    StartDisconnect();
    return;
  }

  HciSetConnected();
}

void UsbVirtualBus::HciSetConnected() {
  if (!hci_intf_.is_valid() || hci_connected_) {
    OnHciConnectCompleted(ZX_OK);
    return;
  }

  // Set the flag early to prevent multiple AddDevice calls if we're called concurrently.
  // If it fails, OnHciConnectCompleted will reset it.
  hci_connected_ = true;

  hci_intf_->AddDevice({kDeviceSlotId, kDeviceHubId, kDeviceSpeed})
      .Then([this](fidl::Result<fhci::UsbHciInterface::AddDevice>& result) mutable {
        zx_status_t status = ZX_OK;
        if (result.is_error()) {
          status = result.error_value().is_domain_error()
                       ? ZX_ERR_INTERNAL
                       : result.error_value().framework_error().status();
        }
        OnHciConnectCompleted(status);
      });
}

void UsbVirtualBus::OnHciConnectCompleted(zx_status_t status) {
  if (status != ZX_OK) {
    fdf::warn("Failed to add HCI device: {}", zx_status_get_string(status));
    hci_connected_ = false;
    RollbackDciOnConnectFailure(status);
    return;
  }

  fdf::debug("HCI device added successfully");
  hci_connected_ = true;
  SetConnectedState(ConnectedState::kConnected);

  if (!ShouldBeConnected() || link_reset_pending_) {
    link_reset_pending_ = false;
    StartDisconnect();
    return;
  }

  CompleteCallbacks(connect_callbacks_, ZX_OK);
}

void UsbVirtualBus::Stop(fdf::StopCompleter completer) {
  Disable([completer = std::move(completer)](zx_status_t status) mutable {
    if (status != ZX_OK) {
      completer(zx::error(status));
      return;
    }
    completer(zx::ok());
  });
}

zx::result<> UsbVirtualBus::SetBusInterface(fidl::ClientEnd<fhci::UsbHciInterface> client_end) {
  if (hci_intf_.is_valid()) {
    return zx::error(ZX_ERR_ALREADY_BOUND);
  }

  hci_intf_.Bind(std::move(client_end), dispatcher());

  if (connected_ == ConnectedState::kConnected) {
    hci_intf_->AddDevice({kDeviceSlotId, kDeviceHubId, kDeviceSpeed})
        .Then([](fidl::Result<fhci::UsbHciInterface::AddDevice>& result) {
          if (result.is_error()) {
            fdf::error("Failed to add device");
          }
        });
  }

  return zx::ok();
}

zx::result<> UsbVirtualBus::SetDciInterface(fidl::ClientEnd<fdci::UsbDciInterface> client_end) {
  if (dci_intf_.is_valid()) {
    return zx::error(ZX_ERR_ALREADY_BOUND);
  }

  dci_intf_.Bind(std::move(client_end), dispatcher());
  return zx::ok();
}

void UsbVirtualBus::Enable(EnableCompleter::Sync& completer) {
  if (!disable_callbacks_.empty()) {
    completer.Reply(ZX_ERR_BAD_STATE);
    return;
  }
  if (host_ == nullptr) {
    zx::result result = CreateHost();
    if (result.is_error()) {
      fdf::error("Failed to create host {}", result);
      completer.Reply(result.error_value());
      return;
    }
    host_ = std::move(*result);
  }
  if (device_ == nullptr) {
    zx::result result = CreateDevice();
    if (result.is_error()) {
      fdf::error("Failed to create device {}", result);
      completer.Reply(result.error_value());
      return;
    }
    device_ = std::move(*result);
  }

  completer.Reply(ZX_OK);
}

void UsbVirtualBus::Disable(DisableCompleter::Sync& completer) {
  Disable(
      [completer = completer.ToAsync()](zx_status_t status) mutable { completer.Reply(status); });
}

void UsbVirtualBus::Disable(fit::callback<void(zx_status_t)> callback) {
  cable_connected_ = false;
  dci_started_ = false;
  link_reset_pending_ = false;

  const bool already_disabling = !disable_callbacks_.empty();
  if (callback) {
    disable_callbacks_.push_back(std::move(callback));
  }
  CompleteCallbacks(connect_callbacks_, ZX_ERR_BAD_STATE);

  if (already_disabling) {
    // Already in progress. The completion of the first request will notify us.
    return;
  }

  ReconcileLinkState();
}

void UsbVirtualBus::FinishDisableDisconnect(zx_status_t status) {
  if (removing_children_) {
    return;
  }
  DisconnectEndpoints();
  hci_intf_ = {};
  dci_intf_ = {};
  disable_status_ = status;

  zx::result host_result = RemoveChild<UsbVirtualHost>();
  if (host_result.is_error()) {
    fdf::error("Failed to remove host {}", host_result.status_string());
    if (disable_status_ == ZX_OK) {
      disable_status_ = host_result.error_value();
    }
  }

  zx::result device_result = RemoveChild<UsbVirtualDevice>();
  if (device_result.is_error()) {
    fdf::error("Failed to remove device {}", device_result.status_string());
    if (disable_status_ == ZX_OK) {
      disable_status_ = device_result.error_value();
    }
  }

  // Defer destroying |host_| and |device_| (and completing |disable_callbacks_|) until their
  // NodeController channels close in FinishRemove(), ensuring bound child drivers (e.g. usb-bus)
  // have finished Stop() before the Banjo/FIDL servers they reference are freed.
  removing_children_ = true;
  MaybeCompleteDisable();
}

void UsbVirtualBus::MaybeCompleteDisable() {
  if (!removing_children_ || host_ || device_) {
    return;
  }
  removing_children_ = false;
  zx_status_t status = disable_status_;
  disable_status_ = ZX_OK;
  CompleteCallbacks(disable_callbacks_, status);
}

void UsbVirtualBus::Connect(ConnectCompleter::Sync& completer) {
  if (!host_ || !device_ || !disable_callbacks_.empty() || !disconnect_callbacks_.empty()) {
    completer.Reply(ZX_ERR_BAD_STATE);
    return;
  }

  cable_connected_ = true;
  if (!dci_started_ && connect_callbacks_.empty()) {
    completer.Reply(ZX_OK);
    return;
  }
  if (connected_ == ConnectedState::kConnected) {
    ZX_DEBUG_ASSERT(!link_reset_pending_);
    completer.Reply(ZX_OK);
    return;
  }

  connect_callbacks_.push_back(
      [completer = completer.ToAsync()](zx_status_t status) mutable { completer.Reply(status); });
  if (connected_ == ConnectedState::kDisconnected) {
    StartConnect();
  }
}

void UsbVirtualBus::Disconnect(DisconnectCompleter::Sync& completer) {
  if (!host_ || !device_ || !disable_callbacks_.empty() || !connect_callbacks_.empty()) {
    completer.Reply(ZX_ERR_BAD_STATE);
    return;
  }

  cable_connected_ = false;
  link_reset_pending_ = false;
  if (connected_ == ConnectedState::kDisconnected) {
    completer.Reply(ZX_OK);
    return;
  }

  disconnect_callbacks_.push_back(
      [completer = completer.ToAsync()](zx_status_t status) mutable { completer.Reply(status); });
  if (connected_ == ConnectedState::kConnected) {
    StartDisconnect();
  }
}

}  // namespace usb_virtual_bus

FUCHSIA_DRIVER_EXPORT2(usb_virtual_bus::UsbVirtualBus);
