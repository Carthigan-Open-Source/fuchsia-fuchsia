// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/bluetooth/hci/transport/usb/tests/fake_bt_usb_function.h"

#include <endian.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>

#include <algorithm>
#include <array>
#include <numeric>
#include <span>

#include <usb/descriptors.h>

namespace bt_transport_usb {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace ffunction = fuchsia_hardware_usb_function;

namespace {

constexpr size_t kEndpointReqCount = 4;

template <typename T>
void AppendBytes(std::vector<uint8_t>& out, const T& value) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&value);
  out.insert(out.end(), bytes, bytes + sizeof(T));
}

zx_status_t FidlStatus(const auto& error) {
  return error.is_framework_error() ? error.framework_error().status() : error.domain_error();
}

bool IsExpectedDisconnectError(zx_status_t status) {
  return status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_IO_NOT_PRESENT;
}

ffunction::EndpointConfiguration MakeEndpointConfig(fdescriptor::EndpointType type,
                                                    uint16_t max_packet_size, uint8_t interval) {
  ffunction::EndpointDescriptor desc;
  desc.bm_attributes(fidl::ToUnderlying(type));
  desc.w_max_packet_size(max_packet_size);
  desc.b_interval(interval);
  ffunction::EndpointConfiguration config;
  config.descriptor(std::move(desc));
  return config;
}

}  // namespace

std::vector<uint8_t> FakeBtUsbFunction::BuildDescriptors() const {
  std::vector<uint8_t> descriptors;

  // Interface 0: HCI event (interrupt IN) and ACL (bulk IN/OUT).
  AppendBytes(descriptors,
              usb_interface_info_descriptor_t{
                  .b_length = sizeof(usb_interface_info_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                  .b_interface_number = hci_iface_,
                  .b_alternate_setting = 0,
                  .b_num_endpoints = 3,
                  .b_interface_class = kBtUsbClass,
                  .b_interface_sub_class = kBtUsbSubclass,
                  .b_interface_protocol = kBtUsbProtocol,
                  .i_interface = 0,
              });
  AppendBytes(descriptors,
              usb_endpoint_info_descriptor_t{
                  .b_length = sizeof(usb_endpoint_info_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                  .b_endpoint_address = intr_in_addr_,
                  .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
                  .w_max_packet_size = htole16(kIntrMaxPacketSize),
                  .b_interval = 1,
              });
  AppendBytes(descriptors,
              usb_endpoint_info_descriptor_t{
                  .b_length = sizeof(usb_endpoint_info_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                  .b_endpoint_address = bulk_in_addr_,
                  .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
                  .w_max_packet_size = htole16(kBulkMaxPacketSize),
                  .b_interval = 0,
              });
  AppendBytes(descriptors,
              usb_endpoint_info_descriptor_t{
                  .b_length = sizeof(usb_endpoint_info_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                  .b_endpoint_address = bulk_out_addr_,
                  .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
                  .w_max_packet_size = htole16(kBulkMaxPacketSize),
                  .b_interval = 0,
              });

  // Interface 1: SCO isochronous IN/OUT alternate settings 0..kMaxIsocAltSetting.
  // Alt setting 0 uses MPS=0 (inactive); active settings use kIsocMaxPacketSize.
  for (uint8_t alt = 0; alt <= kMaxIsocAltSetting; ++alt) {
    const uint16_t mps = (alt == 0) ? 0 : kIsocMaxPacketSize;
    AppendBytes(descriptors, usb_interface_info_descriptor_t{
                                 .b_length = sizeof(usb_interface_info_descriptor_t),
                                 .b_descriptor_type =
                                     fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                                 .b_interface_number = sco_iface_,
                                 .b_alternate_setting = alt,
                                 .b_num_endpoints = 2,
                                 .b_interface_class = kBtUsbClass,
                                 .b_interface_sub_class = kBtUsbSubclass,
                                 .b_interface_protocol = kBtUsbProtocol,
                                 .i_interface = 0,
                             });
    AppendBytes(descriptors,
                usb_endpoint_info_descriptor_t{
                    .b_length = sizeof(usb_endpoint_info_descriptor_t),
                    .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                    .b_endpoint_address = isoc_in_addr_,
                    .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
                    .w_max_packet_size = htole16(mps),
                    .b_interval = 1,
                });
    AppendBytes(descriptors,
                usb_endpoint_info_descriptor_t{
                    .b_length = sizeof(usb_endpoint_info_descriptor_t),
                    .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                    .b_endpoint_address = isoc_out_addr_,
                    .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
                    .w_max_packet_size = htole16(mps),
                    .b_interval = 1,
                });
  }
  return descriptors;
}

zx::result<> FakeBtUsbFunction::Start(fdf::DriverContext context) {
  zx::result client = context.incoming().Connect<ffunction::UsbFunctionService::Device>();
  if (client.is_error()) {
    fdf::error("Failed to connect to UsbFunctionService: {}", client);
    return client.take_error();
  }
  function_ = fidl::SyncClient(std::move(*client));

  zx::result intr_in = fidl::CreateEndpoints<fendpoint::Endpoint>();
  zx::result bulk_in = fidl::CreateEndpoints<fendpoint::Endpoint>();
  zx::result bulk_out = fidl::CreateEndpoints<fendpoint::Endpoint>();
  zx::result isoc_in = fidl::CreateEndpoints<fendpoint::Endpoint>();
  zx::result isoc_out = fidl::CreateEndpoints<fendpoint::Endpoint>();
  if (intr_in.is_error() || bulk_in.is_error() || bulk_out.is_error() || isoc_in.is_error() ||
      isoc_out.is_error()) {
    return zx::error(ZX_ERR_INTERNAL);
  }

  std::vector<ffunction::EndpointResource> endpoints;
  endpoints.emplace_back(fdescriptor::EndpointDirection::kIn, std::move(intr_in->server),
                         fendpoint::EndpointInfo::WithInterrupt({}), kIntrMaxPacketSize);
  endpoints.emplace_back(fdescriptor::EndpointDirection::kIn, std::move(bulk_in->server),
                         fendpoint::EndpointInfo::WithBulk({}), kBulkMaxPacketSize);
  endpoints.emplace_back(fdescriptor::EndpointDirection::kOut, std::move(bulk_out->server),
                         fendpoint::EndpointInfo::WithBulk({}), kBulkMaxPacketSize);
  endpoints.emplace_back(fdescriptor::EndpointDirection::kIn, std::move(isoc_in->server),
                         fendpoint::EndpointInfo::WithIsochronous({}), kIsocMaxPacketSize);
  endpoints.emplace_back(fdescriptor::EndpointDirection::kOut, std::move(isoc_out->server),
                         fendpoint::EndpointInfo::WithIsochronous({}), kIsocMaxPacketSize);

  ffunction::UsbFunctionAllocResourcesRequest alloc_req;
  alloc_req.interface_count(2);
  alloc_req.endpoints(std::move(endpoints));

  fidl::Result alloc_result = function_->AllocResources(std::move(alloc_req));
  if (alloc_result.is_error()) {
    fdf::error("AllocResources failed: {}", alloc_result.error_value().FormatDescription());
    return zx::error(FidlStatus(alloc_result.error_value()));
  }

  const auto& resp = alloc_result.value();
  if (resp.interface_nums().size() != 2 || resp.endpoint_addrs().size() != 5) {
    fdf::error("Unexpected AllocResources counts: {} ifaces, {} eps", resp.interface_nums().size(),
               resp.endpoint_addrs().size());
    return zx::error(ZX_ERR_INTERNAL);
  }
  hci_iface_ = resp.interface_nums()[0];
  sco_iface_ = resp.interface_nums()[1];
  intr_in_addr_ = resp.endpoint_addrs()[0];
  bulk_in_addr_ = resp.endpoint_addrs()[1];
  bulk_out_addr_ = resp.endpoint_addrs()[2];
  isoc_in_addr_ = resp.endpoint_addrs()[3];
  isoc_out_addr_ = resp.endpoint_addrs()[4];

  auto close_eps_on_error = fit::defer([this] {
    intr_in_ep_.Close();
    bulk_in_ep_.Close();
    bulk_out_ep_.Close();
    isoc_in_ep_.Close();
    isoc_out_ep_.Close();
    endpoints_initialized_ = false;
  });

  auto init_ep = [this](usb::EndpointClient<FakeBtUsbFunction>& ep,
                        fidl::ClientEnd<fendpoint::Endpoint> client_end,
                        size_t buf_size) -> zx::result<> {
    if (zx_status_t status = ep.Init(std::move(client_end), dispatcher()); status != ZX_OK) {
      return zx::error(status);
    }
    if (ep.AddRequests(kEndpointReqCount, buf_size) != kEndpointReqCount) {
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    return zx::ok();
  };

  if (zx::result res = init_ep(intr_in_ep_, std::move(intr_in->client), kIntrMaxPacketSize);
      res.is_error()) {
    return res.take_error();
  }
  if (zx::result res = init_ep(bulk_in_ep_, std::move(bulk_in->client), kBulkBufferSize);
      res.is_error()) {
    return res.take_error();
  }
  if (zx::result res = init_ep(bulk_out_ep_, std::move(bulk_out->client), kBulkBufferSize);
      res.is_error()) {
    return res.take_error();
  }
  if (zx::result res = init_ep(isoc_in_ep_, std::move(isoc_in->client), kIsocMaxPacketSize);
      res.is_error()) {
    return res.take_error();
  }
  if (zx::result res = init_ep(isoc_out_ep_, std::move(isoc_out->client), kIsocMaxPacketSize);
      res.is_error()) {
    return res.take_error();
  }
  endpoints_initialized_ = true;

  zx::result iface_endpoints = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
  if (iface_endpoints.is_error()) {
    return iface_endpoints.take_error();
  }
  binding_.emplace(dispatcher(), std::move(iface_endpoints->server), this,
                   fidl::kIgnoreBindingClosure);

  ffunction::UsbFunctionConfigureRequest config_req;
  config_req.configuration(BuildDescriptors());
  config_req.iface(std::move(iface_endpoints->client));

  fidl::Result config_result = function_->Configure(std::move(config_req));
  if (config_result.is_error()) {
    fdf::error("Configure failed: {}", config_result.error_value().FormatDescription());
    binding_.reset();
    return zx::error(FidlStatus(config_result.error_value()));
  }

  close_eps_on_error.cancel();
  return zx::ok();
}

zx::result<> FakeBtUsbFunction::ConfigureEndpoint(uint8_t addr, fdescriptor::EndpointType type,
                                                  uint16_t max_packet_size, uint8_t interval) {
  fidl::Result res =
      function_->ConfigureEndpoint({addr, MakeEndpointConfig(type, max_packet_size, interval)});
  if (res.is_error()) {
    fdf::error("ConfigureEndpoint(0x{:02x}) failed: {}", addr,
               res.error_value().FormatDescription());
    return zx::error(FidlStatus(res.error_value()));
  }
  return zx::ok();
}

zx::result<> FakeBtUsbFunction::DisableEndpoint(uint8_t addr, bool ignore_disconnect) {
  fidl::Result res = function_->DisableEndpoint({addr});
  if (res.is_error()) {
    const zx_status_t status = FidlStatus(res.error_value());
    if (ignore_disconnect && IsExpectedDisconnectError(status)) {
      return zx::ok();
    }
    fdf::warn("DisableEndpoint(0x{:02x}) failed: {}", addr, res.error_value().FormatDescription());
    return zx::error(status);
  }
  return zx::ok();
}

void FakeBtUsbFunction::EnqueueTransition(fit::callback<void()> op) {
  if (transition_in_progress_) {
    pending_transitions_.push_back(std::move(op));
    return;
  }
  transition_in_progress_ = true;
  op();
}

void FakeBtUsbFunction::FinishTransition() {
  if (pending_transitions_.empty()) {
    transition_in_progress_ = false;
    return;
  }
  fit::callback<void()> next = std::move(pending_transitions_.front());
  pending_transitions_.pop_front();
  next();
}

void FakeBtUsbFunction::CancelEndpointsAsync(
    std::span<usb::EndpointClient<FakeBtUsbFunction>* const> endpoints,
    fit::callback<void()> on_done) {
  if (endpoints.empty()) {
    on_done();
    return;
  }
  struct State {
    size_t remaining;
    fit::callback<void()> on_done;
  };
  auto state = std::make_shared<State>(State{
      .remaining = endpoints.size(),
      .on_done = std::move(on_done),
  });
  for (usb::EndpointClient<FakeBtUsbFunction>* ep : endpoints) {
    (*ep)->CancelAll().ThenExactlyOnce(
        [state](fidl::Result<fendpoint::Endpoint::CancelAll>& result) {
          if (result.is_error() && !IsExpectedDisconnectError(FidlStatus(result.error_value()))) {
            fdf::warn("CancelAll failed: {}", result.error_value().FormatDescription());
          }
          if (--state->remaining == 0) {
            state->on_done();
          }
        });
  }
}

void FakeBtUsbFunction::Stop(fdf::StopCompleter completer) {
  stopping_ = true;
  EnqueueTransition([this, completer = std::move(completer)]() mutable {
    const bool had_hci = configured_;
    const bool had_sco = sco_configured_;
    configured_ = false;
    sco_configured_ = false;
    sco_alt_setting_ = 0;
    pending_intr_tx_.clear();
    pending_bulk_tx_.clear();
    pending_isoc_tx_.clear();

    if (!endpoints_initialized_) {
      binding_.reset();
      FinishTransition();
      completer(zx::ok());
      return;
    }

    std::array<usb::EndpointClient<FakeBtUsbFunction>*, 5> all_eps = {
        &intr_in_ep_, &bulk_in_ep_, &bulk_out_ep_, &isoc_in_ep_, &isoc_out_ep_,
    };
    CancelEndpointsAsync(all_eps,
                         [this, had_hci, had_sco, completer = std::move(completer)] mutable {
                           if (had_hci) {
                             (void)DisableEndpoint(intr_in_addr_, /*ignore_disconnect=*/true);
                             (void)DisableEndpoint(bulk_in_addr_, /*ignore_disconnect=*/true);
                             (void)DisableEndpoint(bulk_out_addr_, /*ignore_disconnect=*/true);
                           }
                           if (had_sco) {
                             (void)DisableEndpoint(isoc_in_addr_, /*ignore_disconnect=*/true);
                             (void)DisableEndpoint(isoc_out_addr_, /*ignore_disconnect=*/true);
                           }
                           binding_.reset();
                           intr_in_ep_.Close();
                           bulk_in_ep_.Close();
                           bulk_out_ep_.Close();
                           isoc_in_ep_.Close();
                           isoc_out_ep_.Close();
                           endpoints_initialized_ = false;
                           FinishTransition();
                           completer(zx::ok());
                         });
  });
}

void FakeBtUsbFunction::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  if (stopping_) {
    completer.Reply(zx::error(ZX_ERR_CANCELED));
    return;
  }
  const auto& setup = request.setup();
  if (setup.bm_request_type() != kClassDeviceOut || setup.b_request() != 0 ||
      setup.w_value() != 0 || setup.w_index() != 0) {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }

  const std::vector<uint8_t>& cmd = request.write();
  if (cmd.size() + 2 > kIntrMaxPacketSize) {
    completer.Reply(zx::error(ZX_ERR_OUT_OF_RANGE));
    return;
  }
  if (configured_ && !cmd.empty()) {
    if (cmd.size() == 1 && cmd[0] == kGetScoAltSettingCommandOpcode) {
      std::vector<uint8_t> event = {
          kSyntheticEventCode,
          0x02,
          kGetScoAltSettingCommandOpcode,
          sco_alt_setting_,
      };
      EnqueueTx(intr_in_ep_, pending_intr_tx_, std::move(event), kIntrMaxPacketSize);
    } else {
      std::vector<uint8_t> event;
      event.reserve(2 + cmd.size());
      event.push_back(kSyntheticEventCode);
      event.push_back(static_cast<uint8_t>(cmd.size()));
      event.insert(event.end(), cmd.begin(), cmd.end());

      if (cmd[0] == kSplitEventCommandOpcode && event.size() >= 4) {
        const size_t split = event.size() / 2;
        EnqueueTx(
            intr_in_ep_, pending_intr_tx_,
            std::vector<uint8_t>(event.begin(), event.begin() + static_cast<ptrdiff_t>(split)),
            kIntrMaxPacketSize);
        EnqueueTx(intr_in_ep_, pending_intr_tx_,
                  std::vector<uint8_t>(event.begin() + static_cast<ptrdiff_t>(split), event.end()),
                  kIntrMaxPacketSize);
      } else {
        EnqueueTx(intr_in_ep_, pending_intr_tx_, std::move(event), kIntrMaxPacketSize);
      }
    }
  }

  completer.Reply(zx::ok(ffunction::UsbFunctionInterfaceControlResponse{}));
}

void FakeBtUsbFunction::SetConfigured(SetConfiguredRequest& request,
                                      SetConfiguredCompleter::Sync& completer) {
  if (stopping_) {
    completer.Reply(zx::error(ZX_ERR_CANCELED));
    return;
  }
  const bool configured = request.configured();
  EnqueueTransition([this, configured, completer = completer.ToAsync()]() mutable {
    if (stopping_) {
      completer.Reply(zx::error(ZX_ERR_CANCELED));
      FinishTransition();
      return;
    }
    if (configured) {
      if (configured_) {
        completer.Reply(zx::ok());
        FinishTransition();
        return;
      }

      if (zx::result<> res = ConfigureEndpoint(intr_in_addr_, fdescriptor::EndpointType::kInterrupt,
                                               kIntrMaxPacketSize, 1);
          res.is_error()) {
        completer.Reply(res.take_error());
        FinishTransition();
        return;
      }
      if (zx::result<> res = ConfigureEndpoint(bulk_in_addr_, fdescriptor::EndpointType::kBulk,
                                               kBulkMaxPacketSize, 0);
          res.is_error()) {
        (void)DisableEndpoint(intr_in_addr_, /*ignore_disconnect=*/true);
        completer.Reply(res.take_error());
        FinishTransition();
        return;
      }
      if (zx::result<> res = ConfigureEndpoint(bulk_out_addr_, fdescriptor::EndpointType::kBulk,
                                               kBulkMaxPacketSize, 0);
          res.is_error()) {
        (void)DisableEndpoint(bulk_in_addr_, /*ignore_disconnect=*/true);
        (void)DisableEndpoint(intr_in_addr_, /*ignore_disconnect=*/true);
        completer.Reply(res.take_error());
        FinishTransition();
        return;
      }

      configured_ = true;
      QueueOutReads(bulk_out_ep_, kBulkBufferSize);
      completer.Reply(zx::ok());
      FinishTransition();
      return;
    }

    const bool had_hci = configured_;
    const bool had_sco = sco_configured_;
    configured_ = false;
    sco_configured_ = false;
    sco_alt_setting_ = 0;
    pending_intr_tx_.clear();
    pending_bulk_tx_.clear();
    pending_isoc_tx_.clear();

    std::vector<usb::EndpointClient<FakeBtUsbFunction>*> to_cancel;
    if (had_hci) {
      to_cancel.push_back(&intr_in_ep_);
      to_cancel.push_back(&bulk_in_ep_);
      to_cancel.push_back(&bulk_out_ep_);
    }
    if (had_sco) {
      to_cancel.push_back(&isoc_in_ep_);
      to_cancel.push_back(&isoc_out_ep_);
    }

    CancelEndpointsAsync(
        to_cancel, [this, had_hci, had_sco, completer = std::move(completer)] mutable {
          zx::result<> result = zx::ok();
          auto disable = [&](uint8_t addr) {
            if (zx::result<> err = DisableEndpoint(addr, /*ignore_disconnect=*/true);
                err.is_error() && result.is_ok()) {
              result = err;
            }
          };
          if (had_hci) {
            disable(intr_in_addr_);
            disable(bulk_in_addr_);
            disable(bulk_out_addr_);
          }
          if (had_sco) {
            disable(isoc_in_addr_);
            disable(isoc_out_addr_);
          }
          completer.Reply(stopping_ ? zx::error(ZX_ERR_CANCELED) : result);
          FinishTransition();
        });
  });
}

void FakeBtUsbFunction::SetInterface(SetInterfaceRequest& request,
                                     SetInterfaceCompleter::Sync& completer) {
  if (stopping_) {
    completer.Reply(zx::error(ZX_ERR_CANCELED));
    return;
  }
  const uint8_t interface = request.interface();
  const uint8_t alt_setting = request.alt_setting();
  EnqueueTransition([this, interface, alt_setting, completer = completer.ToAsync()]() mutable {
    if (stopping_) {
      completer.Reply(zx::error(ZX_ERR_CANCELED));
      FinishTransition();
      return;
    }
    if (interface == hci_iface_ && alt_setting == 0) {
      completer.Reply(zx::ok());
      FinishTransition();
      return;
    }
    if (interface != sco_iface_ || alt_setting > kMaxIsocAltSetting) {
      completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
      FinishTransition();
      return;
    }

    auto configure_sco = [this, alt_setting](SetInterfaceCompleter::Async completer) mutable {
      if (!configured_) {
        completer.Reply(zx::error(ZX_ERR_BAD_STATE));
        FinishTransition();
        return;
      }
      if (zx::result<> res = ConfigureEndpoint(
              isoc_in_addr_, fdescriptor::EndpointType::kIsochronous, kIsocMaxPacketSize, 1);
          res.is_error()) {
        completer.Reply(res.take_error());
        FinishTransition();
        return;
      }
      if (zx::result<> res = ConfigureEndpoint(
              isoc_out_addr_, fdescriptor::EndpointType::kIsochronous, kIsocMaxPacketSize, 1);
          res.is_error()) {
        (void)DisableEndpoint(isoc_in_addr_, /*ignore_disconnect=*/true);
        completer.Reply(res.take_error());
        FinishTransition();
        return;
      }
      sco_configured_ = true;
      sco_alt_setting_ = alt_setting;
      QueueOutReads(isoc_out_ep_, kIsocMaxPacketSize);
      completer.Reply(zx::ok());
      FinishTransition();
    };

    if (!sco_configured_) {
      if (alt_setting == 0) {
        completer.Reply(zx::ok());
        FinishTransition();
        return;
      }
      configure_sco(std::move(completer));
      return;
    }

    // Both alt 0 and active-to-active alt switches must flush queued TX, cancel in-flight
    // transfers, and disable both ISOC endpoints before replying or reconfiguring.
    sco_configured_ = false;
    sco_alt_setting_ = 0;
    pending_isoc_tx_.clear();
    std::array<usb::EndpointClient<FakeBtUsbFunction>*, 2> sco_eps = {
        &isoc_in_ep_,
        &isoc_out_ep_,
    };
    CancelEndpointsAsync(sco_eps, [this, alt_setting, configure_sco = std::move(configure_sco),
                                   completer = std::move(completer)]() mutable {
      zx::result<> result = zx::ok();
      if (zx::result<> err = DisableEndpoint(isoc_in_addr_, /*ignore_disconnect=*/true);
          err.is_error()) {
        result = err;
      }
      if (zx::result<> err = DisableEndpoint(isoc_out_addr_, /*ignore_disconnect=*/true);
          err.is_error() && result.is_ok()) {
        result = err;
      }
      if (stopping_) {
        completer.Reply(zx::error(ZX_ERR_CANCELED));
        FinishTransition();
        return;
      }
      if (result.is_error() || alt_setting == 0) {
        completer.Reply(result);
        FinishTransition();
        return;
      }
      configure_sco(std::move(completer));
    });
  });
}

void FakeBtUsbFunction::handle_unknown_method(
    fidl::UnknownMethodMetadata<ffunction::UsbFunctionInterface> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  completer.Close(ZX_ERR_NOT_SUPPORTED);
}

void FakeBtUsbFunction::QueueOutReads(usb::EndpointClient<FakeBtUsbFunction>& ep,
                                      size_t transfer_size) {
  std::vector<usb::FidlRequest> reqs;
  while (std::optional<usb::FidlRequest> req = ep.GetRequest()) {
    req->clear_buffers();
    auto& data = (*req)->data();
    if (!data.has_value() || data->empty()) {
      ep.PutRequest(std::move(*req));
      break;
    }
    data->at(0).size(transfer_size);
    if (req->CacheFlushInvalidate(ep.GetMapped()) != ZX_OK) {
      ep.PutRequest(std::move(*req));
      break;
    }
    reqs.push_back(std::move(*req));
  }
  if (!reqs.empty()) {
    fidl::OneWayStatus status = ep.QueueRequests(std::move(reqs));
    if (!status.ok()) {
      fdf::warn("QueueRequests failed for OUT reads: {}", status.FormatDescription());
    }
  }
}

void FakeBtUsbFunction::DrainPendingTx(usb::EndpointClient<FakeBtUsbFunction>& ep,
                                       std::deque<std::vector<uint8_t>>& queue, size_t max_size) {
  while (!queue.empty()) {
    std::optional<usb::FidlRequest> req = ep.GetRequest();
    if (!req.has_value()) {
      return;
    }
    const std::vector<uint8_t>& packet = queue.front();
    const size_t len = std::min(packet.size(), max_size);
    req->clear_buffers();
    zx::result<std::vector<size_t>> copied =
        req->CachedCopyTo(0, packet.data(), len, ep.GetMapped());
    if (copied.is_error()) {
      ep.PutRequest(std::move(*req));
      queue.pop_front();
      continue;
    }
    fidl::OneWayStatus status = ep.QueueRequest(std::move(*req));
    if (!status.ok()) {
      fdf::warn("QueueRequest failed for TX: {}", status.FormatDescription());
      return;
    }
    queue.pop_front();
  }
}

void FakeBtUsbFunction::EnqueueTx(usb::EndpointClient<FakeBtUsbFunction>& ep,
                                  std::deque<std::vector<uint8_t>>& queue,
                                  std::vector<uint8_t> data, size_t max_size) {
  queue.push_back(std::move(data));
  DrainPendingTx(ep, queue, max_size);
}

void FakeBtUsbFunction::HandleInComplete(std::vector<fendpoint::Completion> completions,
                                         usb::EndpointClient<FakeBtUsbFunction>& ep,
                                         std::deque<std::vector<uint8_t>>& tx_queue,
                                         size_t max_size, bool active) const {
  bool park = false;
  for (auto& completion : completions) {
    if (auto& opt_req = completion.request(); opt_req.has_value()) {
      ep.PutRequest(usb::FidlRequest(std::move(*opt_req)));
    }
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    if (IsExpectedDisconnectError(status)) {
      park = true;
    }
  }
  if (!park && active && !stopping_) {
    DrainPendingTx(ep, tx_queue, max_size);
  }
}

void FakeBtUsbFunction::HandleOutComplete(std::vector<fendpoint::Completion> completions,
                                          usb::EndpointClient<FakeBtUsbFunction>& out_ep,
                                          usb::EndpointClient<FakeBtUsbFunction>& echo_in_ep,
                                          std::deque<std::vector<uint8_t>>& echo_tx_queue,
                                          size_t max_size, bool active) const {
  bool park = false;
  for (auto& completion : completions) {
    auto& opt_req = completion.request();
    if (!opt_req.has_value()) {
      continue;
    }
    usb::FidlRequest req(std::move(*opt_req));
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    const size_t actual = completion.transfer_size().value_or(0);
    if (active && !stopping_ && status == ZX_OK && actual > 0 && actual <= max_size) {
      std::vector<uint8_t> payload(actual);
      auto copy_res = req.CachedCopyFrom(0, std::span<uint8_t>(payload), out_ep.GetMapped());
      if (copy_res.is_ok() &&
          std::accumulate(copy_res->begin(), copy_res->end(), size_t{0}) == actual) {
        EnqueueTx(echo_in_ep, echo_tx_queue, std::move(payload), max_size);
      }
    }
    out_ep.PutRequest(std::move(req));
    if (IsExpectedDisconnectError(status)) {
      park = true;
    }
  }
  if (!park && active && !stopping_) {
    QueueOutReads(out_ep, max_size);
  }
}

void FakeBtUsbFunction::IntrInComplete(std::vector<fendpoint::Completion> completions) {
  HandleInComplete(std::move(completions), intr_in_ep_, pending_intr_tx_, kIntrMaxPacketSize,
                   configured_);
}

void FakeBtUsbFunction::BulkInComplete(std::vector<fendpoint::Completion> completions) {
  HandleInComplete(std::move(completions), bulk_in_ep_, pending_bulk_tx_, kBulkBufferSize,
                   configured_);
}

void FakeBtUsbFunction::BulkOutComplete(std::vector<fendpoint::Completion> completions) {
  HandleOutComplete(std::move(completions), bulk_out_ep_, bulk_in_ep_, pending_bulk_tx_,
                    kBulkBufferSize, configured_);
}

void FakeBtUsbFunction::IsocInComplete(std::vector<fendpoint::Completion> completions) {
  HandleInComplete(std::move(completions), isoc_in_ep_, pending_isoc_tx_, kIsocMaxPacketSize,
                   configured_ && sco_configured_);
}

void FakeBtUsbFunction::IsocOutComplete(std::vector<fendpoint::Completion> completions) {
  HandleOutComplete(std::move(completions), isoc_out_ep_, isoc_in_ep_, pending_isoc_tx_,
                    kIsocMaxPacketSize, configured_ && sco_configured_);
}

}  // namespace bt_transport_usb

FUCHSIA_DRIVER_EXPORT2(bt_transport_usb::FakeBtUsbFunction);
