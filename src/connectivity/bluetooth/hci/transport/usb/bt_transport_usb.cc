// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "bt_transport_usb.h"

#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/defer.h>
#include <lib/zx/result.h>
#include <string.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <numeric>
#include <span>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <usb/usb.h>

namespace fendpoint = fuchsia_hardware_usb_endpoint;

constexpr size_t EVENT_REQ_COUNT = 8;
constexpr size_t ACL_READ_REQ_COUNT = 8;
constexpr size_t ACL_WRITE_REQ_COUNT = 10;
constexpr size_t SCO_READ_REQ_COUNT = 8;

// The maximum HCI ACL frame size used for data transactions
constexpr uint64_t ACL_MAX_FRAME_SIZE = 1028;  // (1024 + 4 bytes for the ACL header)

namespace bt_transport_usb {
namespace fhbt = fuchsia_hardware_bluetooth;
namespace {

// Endpoints: interrupt, bulk in, bulk out
constexpr uint8_t kNumInterface0Endpoints = 3;
// Endpoints: isoc in, isoc out
constexpr uint8_t kNumInterface1Endpoints = 2;

constexpr uint8_t kIsocInterfaceNum = 1;
constexpr uint8_t kIsocAltSettingInactive = 0;

constexpr size_t kScoWriteReqCount = 8;
constexpr uint16_t kScoMaxFrameSize = 255 + 3;  // payload + 3 bytes header

struct HciEventHeader {
  uint8_t event_code;
  uint8_t parameter_total_size;
} __PACKED;

struct MappedSlice {
  usb::MappedVmo owner;
  std::span<const uint8_t> bytes;
};

zx::result<MappedSlice> ValidateAndMapBuffer(const usb::FidlRequest& request,
                                             usb::EndpointClient<Device>& ep, size_t max_buf_size,
                                             size_t transfer_size, bool invalidate_cache) {
  if (!request->data().has_value() || request->data()->size() != 1) {
    return zx::error(ZX_ERR_INTERNAL);
  }
  std::optional<usb::MappedVmo> mapped = ep.GetMappedRegion(request.request(), 0);
  if (!mapped.has_value()) {
    return zx::error(ZX_ERR_INTERNAL);
  }
  const size_t region_size = request->data()->at(0).size().value_or(0);
  if (transfer_size > max_buf_size || transfer_size > mapped->size || transfer_size > region_size) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  const auto* data = reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(mapped->addr));
  if (invalidate_cache && transfer_size > 0) {
    const zx_status_t status =
        zx_cache_flush(data, transfer_size, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return zx::ok(MappedSlice{
      .owner = std::move(*mapped),
      .bytes = std::span<const uint8_t>(data, transfer_size),
  });
}

zx::result<> PrepareInRequest(usb::FidlRequest& request, usb::EndpointClient<Device>& ep,
                              size_t expected_size) {
  if (!request->data().has_value() || request->data()->size() != 1) {
    return zx::error(ZX_ERR_INTERNAL);
  }
  request->data()->at(0).offset(0).size(expected_size);
  std::optional<usb::MappedVmo> mapped = ep.GetMappedRegion(request.request(), 0);
  if (!mapped.has_value()) {
    return zx::error(ZX_ERR_INTERNAL);
  }
  if (mapped->size < expected_size) {
    return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
  }
  if (expected_size > 0) {
    const zx_status_t status = zx_cache_flush(reinterpret_cast<void*>(mapped->addr), expected_size,
                                              ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return zx::ok();
}

zx_status_t CancelEndpoint(usb::EndpointClient<Device>& ep, const char* name, bool teardown) {
  if (!ep.client().is_valid()) {
    return ZX_OK;
  }
  fidl::WireResult result = ep.client().wire_sync()->CancelAll();
  if (!result.ok()) {
    if (result.status() == ZX_ERR_PEER_CLOSED || result.status() == ZX_ERR_CANCELED) {
      if (teardown) {
        fdf::debug("canceling {} requests on closed endpoint: {}", name,
                   result.FormatDescription());
      } else {
        fdf::warn("canceling {} requests on unexpectedly closed endpoint: {}", name,
                  result.FormatDescription());
      }
    } else {
      fdf::error("canceling {} requests failed: {}", name, result.FormatDescription());
    }
    return result.status();
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    if (err == ZX_ERR_IO_NOT_PRESENT || err == ZX_ERR_CANCELED) {
      if (teardown) {
        fdf::debug("canceling {} requests on disconnected endpoint: {}", name,
                   zx_status_get_string(err));
      } else {
        fdf::warn("canceling {} requests on disconnected endpoint: {}", name,
                  zx_status_get_string(err));
      }
    } else {
      fdf::error("canceling {} requests failed with status: {}", name, zx_status_get_string(err));
    }
    return err;
  }
  return ZX_OK;
}

}  // namespace

// fhbt::ScoConnection overrides.
ScoConnectionServer::ScoConnectionServer(
    async_dispatcher_t* dispatcher,
    fidl::ServerEnd<fuchsia_hardware_bluetooth::ScoConnection> server_end, SendHandler send_handler,
    StopHandler stop_handler, fit::function<void(fidl::UnbindInfo)> close_handler)
    : send_handler_(std::move(send_handler)),
      stop_handler_(std::move(stop_handler)),
      binding_(dispatcher, std::move(server_end), this, std::move(close_handler)) {}

void ScoConnectionServer::Send(SendRequest& request, SendCompleter::Sync& completer) {
  send_handler_(request.packet(), completer);
}

void ScoConnectionServer::AckReceive(AckReceiveCompleter::Sync& completer) {
  // TODO(https://fxbug.dev/349616746): Implement flow control based on AckReceive.
}

void ScoConnectionServer::Stop(StopCompleter::Sync& completer) {
  binding_.Close(ZX_OK);
  stop_handler_();
}

void ScoConnectionServer::handle_unknown_method(
    ::fidl::UnknownMethodMetadata<fhbt::ScoConnection> metadata,
    ::fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("Unknown method in ScoConnection protocol, closing with ZX_ERR_NOT_SUPPORTED");
  completer.Close(ZX_ERR_NOT_SUPPORTED);
}

Device::Device()
    : fdf::DriverBase2("bt-transport-usb"),
      dispatcher_checker_(dispatcher()),
      sco_reassembler_(
          /*length_param_index=*/2, /*header_size=*/3,
          [this](cpp20::span<const uint8_t> pkt) { OnScoReassemblerPacket(pkt); }) {}

Device::~Device() {
  ShutdownEndpoints();
  dispatcher_alive_->store(false, std::memory_order_release);
}

zx_status_t Device::InitEndpoint(usb::EndpointClient<Device>& ep, uint8_t ep_addr,
                                 fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_fidl,
                                 size_t req_count, size_t buf_size, const char* name,
                                 EndpointKind kind) {
  zx_status_t status = ep.Init(ep_addr, usb_fidl, ep_loop_.dispatcher());
  if (status != ZX_OK) {
    fdf::error("bt-transport-usb: failed to init {} endpoint ({:#04x}): {}", name, ep_addr,
               zx_status_get_string(status));
    return status;
  }
  ep.SetOnUnbind([this, kind, name](fidl::UnbindInfo info) { OnEndpointUnbind(kind, name, info); });
  const size_t actual = ep.AddRequests(req_count, buf_size);
  if (actual != req_count) {
    fdf::error("bt-transport-usb: {} endpoint allocated {}/{} requests", name, actual, req_count);
    return ZX_ERR_NO_MEMORY;
  }
  return ZX_OK;
}

void Device::ShutdownEndpoints() {
  intr_ep_.Close();
  bulk_in_ep_.Close();
  bulk_out_ep_.Close();
  isoc_in_ep_.Close();
  isoc_out_ep_.Close();
  ep_loop_.Shutdown();
}

void Device::RequestRemoveLocked() {
  if (!remove_requested_) {
    if (node().is_valid()) {
      (void)take_node();
    }
    remove_requested_ = true;
  }
}

void Device::OnEndpointUnbind(EndpointKind kind, const char* name, fidl::UnbindInfo info) {
  bool expected = false;
  {
    std::lock_guard lock(mutex_);
    expected = unbound_;
    switch (kind) {
      case EndpointKind::kInterrupt:
        intr_unbound_ = true;
        break;
      case EndpointKind::kBulkIn:
        bulk_in_unbound_ = true;
        break;
      case EndpointKind::kBulkOut:
        bulk_out_unbound_ = true;
        break;
      case EndpointKind::kIsocIn:
        isoc_in_unbound_ = true;
        sco_reads_drained_cnd_.notify_all();
        break;
      case EndpointKind::kIsocOut:
        isoc_out_unbound_ = true;
        sco_writes_drained_cnd_.notify_all();
        break;
    }
  }

  if (expected) {
    fdf::debug("bt-transport-usb: {} endpoint unbound during shutdown: {}", name,
               info.FormatDescription());
    return;
  }

  fdf::warn("bt-transport-usb: {} endpoint unexpectedly unbound ({}). Removing device", name,
            info.FormatDescription());
  PostToDispatcher([this] {
    std::lock_guard dispatcher_lock(dispatcher_checker_);
    RequestRemoveLocked();
  });
}

zx::result<> Device::Start(fdf::DriverContext context) {
  fdf::debug("{}", __FUNCTION__);

  std::shared_ptr<fdf::Namespace> incoming(context.take_incoming());
  zx::result<ddk::UsbProtocolClient> usb_client =
      compat::ConnectBanjo<ddk::UsbProtocolClient>(incoming);
  if (usb_client.is_error()) {
    fdf::error("bt-transport-usb: get protocol failed: {}", usb_client);
    return usb_client.take_error();
  }
  usb_protocol_t usb;
  usb_client->GetProto(&usb);
  usb_ = usb;

  // This driver takes on the responsibility of servicing the two contained interfaces of the
  // configuration.
  uint8_t configuration = usb_get_configuration(&usb);

  size_t config_desc_length = 0;
  zx_status_t status =
      usb_get_configuration_descriptor_length(&usb, configuration, &config_desc_length);
  if (status != ZX_OK) {
    fdf::error("get config descriptor length failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  std::vector<uint8_t> desc_bytes(config_desc_length, 0);

  size_t out_desc_actual = 0;
  status = usb_get_configuration_descriptor(&usb, configuration, desc_bytes.data(),
                                            desc_bytes.size(), &out_desc_actual);
  if (status != ZX_OK) {
    fdf::error("get config descriptor failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  if (out_desc_actual != config_desc_length) {
    fdf::error("get config descriptor length failed: out_desc_actual != config_desc_length");
    return zx::error(ZX_ERR_IO);
  }

  if (desc_bytes.size() < sizeof(usb_configuration_descriptor_t)) {
    fdf::error("Malformed USB descriptor detected!");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  usb_configuration_descriptor_t* config =
      reinterpret_cast<usb_configuration_descriptor_t*>(desc_bytes.data());

  // Get the configuration descriptor, which contains interface descriptors.
  usb_desc_iter_t config_desc_iter;
  status = usb_desc_iter_init_unowned(config, le16toh(config->w_total_length), &config_desc_iter);
  if (status != ZX_OK) {
    fdf::error("failed to get usb configuration descriptor iter: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  // Interface 0 should contain the interrupt, bulk in, and bulk out endpoints.
  // See Core Spec v5.3, Vol 4, Part B, Section 2.1.1.
  usb_interface_descriptor_t* intf =
      usb_desc_iter_next_interface(&config_desc_iter, /*skip_alt=*/true);

  if (!intf) {
    fdf::debug("{}: failed to get usb interface 0", __FUNCTION__);
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  if (intf->b_num_endpoints != kNumInterface0Endpoints) {
    fdf::debug("{}: interface has {} endpoints, expected {}", __FUNCTION__, intf->b_num_endpoints,
               kNumInterface0Endpoints);
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  usb_endpoint_descriptor_t* endp = usb_desc_iter_next_endpoint(&config_desc_iter);
  while (endp) {
    if (usb_ep_is_out(endp)) {
      if (usb_ep_is_bulk(endp)) {
        bulk_out_endp_desc_ = *endp;
      }
    } else {
      ZX_ASSERT(usb_ep_is_in(endp));
      if (usb_ep_is_bulk(endp)) {
        bulk_in_endp_desc_ = *endp;
      } else if (usb_ep_is_int(endp)) {
        intr_endp_desc_ = *endp;
      }
    }
    endp = usb_desc_iter_next_endpoint(&config_desc_iter);
  }

  if (!bulk_in_endp_desc_ || !bulk_out_endp_desc_ || !intr_endp_desc_) {
    fdf::error("bt-transport-usb: bind could not find bulk in/out and interrupt endpoints");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  intr_max_packet_ = usb_ep_max_packet(intr_endp_desc_);
  if (intr_max_packet_ == 0) {
    fdf::error("bt-transport-usb: interrupt endpoint has zero max packet size");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  zx::result usb_fidl = incoming->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("bt-transport-usb: failed to connect to UsbService: {}", usb_fidl);
    return usb_fidl.take_error();
  }

  bool bulk_in_enabled = false;
  bool bulk_out_enabled = false;
  bool intr_enabled = false;
  auto rollback = fit::defer([&] {
    {
      std::scoped_lock lock(mutex_);
      unbound_ = true;
      sco_active_ = false;
    }
    // Disable enabled endpoints before closing EndpointClient channels so Banjo disables do not
    // race with xHCI Endpoint::OnUnbound() teardown on the shared InputContext DMA buffer.
    if (intr_enabled) {
      usb_enable_endpoint(&usb_, &intr_endp_desc_.value(), /*ss_com_desc=*/nullptr,
                          /*enable=*/false);
    }
    if (bulk_out_enabled) {
      usb_enable_endpoint(&usb_, &bulk_out_endp_desc_.value(), /*ss_com_desc=*/nullptr,
                          /*enable=*/false);
    }
    if (bulk_in_enabled) {
      usb_enable_endpoint(&usb_, &bulk_in_endp_desc_.value(), /*ss_com_desc=*/nullptr,
                          /*enable=*/false);
    }
    ShutdownEndpoints();
    {
      std::scoped_lock dispatcher_lock(dispatcher_checker_);
      dispatcher_alive_->store(false, std::memory_order_release);
    }
  });

  status = usb_enable_endpoint(&usb, &bulk_in_endp_desc_.value(), /*ss_com_desc=*/nullptr,
                               /*enable=*/true);
  if (status != ZX_OK) {
    fdf::error("bt-transport-usb: failed to enable bulk in endpoint: {}",
               zx_status_get_string(status));
    return zx::error(status);
  }
  bulk_in_enabled = true;

  status = usb_enable_endpoint(&usb, &bulk_out_endp_desc_.value(), /*ss_com_desc=*/nullptr,
                               /*enable=*/true);
  if (status != ZX_OK) {
    fdf::error("bt-transport-usb: failed to enable bulk out endpoint: {}",
               zx_status_get_string(status));
    return zx::error(status);
  }
  bulk_out_enabled = true;

  status = usb_enable_endpoint(&usb, &intr_endp_desc_.value(), /*ss_com_desc=*/nullptr,
                               /*enable=*/true);
  if (status != ZX_OK) {
    fdf::error("bt-transport-usb: failed to enable interrupt endpoint: {}",
               zx_status_get_string(status));
    return zx::error(status);
  }
  intr_enabled = true;

  status = usb_set_interface(&usb, intf->b_interface_number, /*alt_setting=*/0);
  if (status != ZX_OK) {
    fdf::error("usb set interface {} failed: {}", intf->b_interface_number,
               zx_status_get_string(status));
    return zx::error(status);
  }

  // If SCO is supported, interface 1 should contain the isoc in and isoc out endpoints. See Core
  // Spec v5.3, Vol 4, Part B, Section 2.1.1.
  ReadIsocInterfaces(&config_desc_iter);
  if (!isoc_endp_descriptors_.empty()) {
    status =
        usb_set_interface(&usb, /*interface_number=*/kIsocInterfaceNum, kIsocAltSettingInactive);
    if (status != ZX_OK) {
      fdf::error("usb set interface 1 failed: {}", zx_status_get_string(status));
      return zx::error(status);
    }
  } else {
    fdf::info("SCO is not supported");
  }

  status = ep_loop_.StartThread("bt-transport-usb-ep");
  if (status != ZX_OK) {
    fdf::error("bt-transport-usb: failed to start endpoint loop: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  status = InitEndpoint(intr_ep_, intr_endp_desc_->b_endpoint_address, *usb_fidl, EVENT_REQ_COUNT,
                        intr_max_packet_, "interrupt", EndpointKind::kInterrupt);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  status = InitEndpoint(bulk_in_ep_, bulk_in_endp_desc_->b_endpoint_address, *usb_fidl,
                        ACL_READ_REQ_COUNT, ACL_MAX_FRAME_SIZE, "bulk in", EndpointKind::kBulkIn);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  status =
      InitEndpoint(bulk_out_ep_, bulk_out_endp_desc_->b_endpoint_address, *usb_fidl,
                   ACL_WRITE_REQ_COUNT, ACL_MAX_FRAME_SIZE, "bulk out", EndpointKind::kBulkOut);
  if (status != ZX_OK) {
    return zx::error(status);
  }

  if (!isoc_endp_descriptors_.empty()) {
    // All alternate settings share the same endpoint addresses, so connect and register buffers
    // once.
    const uint8_t isoc_out_endp_address = isoc_endp_descriptors_[0].out.b_endpoint_address;
    status = InitEndpoint(isoc_out_ep_, isoc_out_endp_address, *usb_fidl, kScoWriteReqCount,
                          kScoMaxFrameSize, "isoc out", EndpointKind::kIsocOut);
    if (status != ZX_OK) {
      return zx::error(status);
    }

    const uint8_t isoc_in_endp_address = isoc_endp_descriptors_[0].in.b_endpoint_address;
    status = InitEndpoint(isoc_in_ep_, isoc_in_endp_address, *usb_fidl, SCO_READ_REQ_COUNT,
                          kScoMaxFrameSize, "isoc in", EndpointKind::kIsocIn);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }

  // Copy the PID and VID from the underlying BT so that it can be filtered on
  // for HCI drivers
  usb_device_descriptor_t dev_desc;
  usb_get_device_descriptor(&usb, &dev_desc);
  fdf::debug("bt-transport-usb: vendor id = {}, product id = {}", dev_desc.id_vendor,
             dev_desc.id_product);

  // Serve HciTransport protocol in the outgoing directory and add the directory to the child
  // device.
  std::lock_guard dispatcher_lock(dispatcher_checker_);
  auto snoop_handler = [this](fidl::ServerEnd<fhbt::Snoop> server_end) mutable {
    std::lock_guard dispatcher_lock(dispatcher_checker_);
    if (snoop_server_.has_value()) {
      fdf::error("Snoop already active");
      return;
    }
    snoop_server_.emplace(dispatcher(), std::move(server_end), this, [this](fidl::UnbindInfo) {
      std::lock_guard dispatcher_lock(dispatcher_checker_);
      snoop_server_->Close(ZX_OK);
      snoop_server_.reset();
    });
  };

  fuchsia_hardware_bluetooth::HciService::InstanceHandler handler({
      .hci_transport =
          hci_transport_binding_.CreateHandler(this, dispatcher(), fidl::kIgnoreBindingClosure),
      .snoop = std::move(snoop_handler),
  });
  auto result = outgoing()->AddService<fuchsia_hardware_bluetooth::HciService>(std::move(handler));
  if (result.is_error()) {
    fdf::error("Failed to add service to the outgoing directory: {}", result);
    return result.take_error();
  }

  std::array offers = {
      fdf::MakeOffer2<fuchsia_hardware_bluetooth::HciService>(),
  };

  std::array props = {
      fdf::MakeProperty2(bind_fuchsia_usb::VID, static_cast<uint32_t>(dev_desc.id_vendor)),
      fdf::MakeProperty2(bind_fuchsia_usb::PID, static_cast<uint32_t>(dev_desc.id_product)),
      fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.bluetooth.HciService"),
  };

  zx::result child = AddChild("bt-transport-usb", props, offers);
  if (child.is_error()) {
    fdf::error("Failed to add bt-transport-usb child node: {}", child);
    return child.take_error();
  }

  rollback.cancel();

  {
    std::lock_guard lock(mutex_);
    QueueInterruptRequestsLocked();
    QueueAclReadRequestsLocked();
  }
  // We don't need to queue SCO packets here because they will be queued when the alt setting is
  // changed.

  return zx::ok();
}

void Device::Stop(fdf::StopCompleter completer) {
  fdf::debug("{}", __FUNCTION__);

  uint8_t isoc_alt_setting = kIsocAltSettingInactive;
  {
    std::lock_guard lock(mutex_);
    unbound_ = true;
    sco_active_ = false;
    isoc_alt_setting = isoc_alt_setting_;
    isoc_alt_setting_ = kIsocAltSettingInactive;
    sco_reads_drained_cnd_.notify_all();
    sco_writes_drained_cnd_.notify_all();
  }

  fdf::debug("Stop: canceling all requests");
  CancelEndpoint(bulk_out_ep_, "bulk out", /*teardown=*/true);
  zx_status_t status = usb_enable_endpoint(&usb_, &bulk_out_endp_desc_.value(),
                                           /*ss_com_desc=*/nullptr, /*enable=*/false);
  if (status != ZX_OK) {
    fdf::error("disabling bulk out endpoint failed with status: {}", zx_status_get_string(status));
  }

  CancelEndpoint(bulk_in_ep_, "bulk in", /*teardown=*/true);
  status = usb_enable_endpoint(&usb_, &bulk_in_endp_desc_.value(),
                               /*ss_com_desc=*/nullptr, /*enable=*/false);
  if (status != ZX_OK) {
    fdf::error("disabling bulk in endpoint failed with status: {}", zx_status_get_string(status));
  }

  CancelEndpoint(intr_ep_, "interrupt", /*teardown=*/true);
  status = usb_enable_endpoint(&usb_, &intr_endp_desc_.value(),
                               /*ss_com_desc=*/nullptr, /*enable=*/false);
  if (status != ZX_OK) {
    fdf::error("disabling interrupt endpoint failed with status: {}", zx_status_get_string(status));
  }

  // Disable ISOC endpoints & cancel requests.
  if (isoc_alt_setting != kIsocAltSettingInactive) {
    CancelEndpoint(isoc_in_ep_, "isoc in", /*teardown=*/true);
    status = usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[isoc_alt_setting].in,
                                 /*ss_com_desc=*/nullptr, /*enable=*/false);
    if (status != ZX_OK) {
      fdf::error("disabling isoc in endpoint failed with status: {}", zx_status_get_string(status));
    }

    CancelEndpoint(isoc_out_ep_, "isoc out", /*teardown=*/true);
    status = usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[isoc_alt_setting].out,
                                 /*ss_com_desc=*/nullptr, /*enable=*/false);
    if (status != ZX_OK) {
      fdf::error("disabling isoc out endpoint failed with status: {}",
                 zx_status_get_string(status));
    }
  }

  // Close all EndpointClients and shut down the completion loop before tearing down bindings and
  // completing Stop().
  ShutdownEndpoints();
  fdf::debug("all pending requests canceled & endpoints disabled");

  {
    std::scoped_lock dispatcher_lock(dispatcher_checker_);
    dispatcher_alive_->store(false, std::memory_order_release);
    sco_connection_server_.reset();
    snoop_server_.reset();
    hci_transport_binding_.RemoveAll();
    acl_completer_queue_ = {};
    sco_callback_queue_ = {};
  }

  completer(zx::ok());
}

void Device::ReadIsocInterfaces(usb_desc_iter_t* config_desc_iter) {
  usb_interface_descriptor_t* intf =
      usb_desc_iter_next_interface(config_desc_iter, /*skip_alt=*/false);
  while (intf) {
    if (intf->b_num_endpoints != kNumInterface1Endpoints) {
      fdf::error("USB interface {} alt setting {} does not have {} SCO endpoints",
                 intf->b_interface_number, intf->b_alternate_setting, kNumInterface1Endpoints);
      break;
    }

    usb_endpoint_descriptor_t* in = nullptr;
    usb_endpoint_descriptor_t* out = nullptr;
    usb_endpoint_descriptor_t* endp = usb_desc_iter_next_endpoint(config_desc_iter);
    while (endp) {
      if (usb_ep_is_isoch(endp)) {
        if (usb_ep_is_out(endp)) {
          out = endp;
        } else {
          ZX_ASSERT(usb_ep_is_in(endp));
          in = endp;
        }
      }
      endp = usb_desc_iter_next_endpoint(config_desc_iter);
    }
    if (!in || !out) {
      fdf::error("USB interface {} alt setting {} does not have in/out SCO endpoints",
                 intf->b_interface_number, intf->b_alternate_setting);
      break;
    }
    if (!isoc_endp_descriptors_.empty() &&
        (in->b_endpoint_address != isoc_endp_descriptors_[0].in.b_endpoint_address ||
         out->b_endpoint_address != isoc_endp_descriptors_[0].out.b_endpoint_address)) {
      fdf::error(
          "USB interface {} alt setting {} has mismatched SCO endpoint addresses "
          "(in={:#04x} out={:#04x})",
          intf->b_interface_number, intf->b_alternate_setting, in->b_endpoint_address,
          out->b_endpoint_address);
      break;
    }
    isoc_endp_descriptors_.push_back(IsocEndpointDescriptors{.in = *in, .out = *out});

    intf = usb_desc_iter_next_interface(config_desc_iter, /*skip_alt=*/false);
  }
}

size_t Device::QueueInRequestsLocked(usb::EndpointClient<Device>& ep, size_t transfer_size,
                                     const char* name) {
  std::vector<usb::FidlRequest> reqs;
  while (std::optional<usb::FidlRequest> req = ep.GetRequest()) {
    if (zx::result<> prep = PrepareInRequest(*req, ep, transfer_size); prep.is_error()) {
      fdf::error("bt-transport-usb: failed to prepare {} request: {}", name, prep);
      ep.PutRequest(std::move(*req));
      break;
    }
    reqs.push_back(std::move(*req));
  }
  if (reqs.empty()) {
    return 0;
  }
  const size_t count = reqs.size();
  fidl::OneWayStatus status = ep.QueueRequests(std::move(reqs));
  if (!status.ok()) {
    fdf::error("bt-transport-usb: failed to queue {} requests: {}", name,
               status.FormatDescription());
    return 0;
  }
  return count;
}

void Device::QueueAclReadRequestsLocked() {
  if (unbound_ || usb_error_ || bulk_in_unbound_) {
    return;
  }
  QueueInRequestsLocked(bulk_in_ep_, ACL_MAX_FRAME_SIZE, "ACL read");
}

void Device::QueueScoReadRequestsLocked() {
  if (unbound_ || usb_error_ || !sco_active_ || isoc_in_unbound_) {
    return;
  }
  pending_sco_read_request_count_ +=
      QueueInRequestsLocked(isoc_in_ep_, kScoMaxFrameSize, "SCO read");
}

void Device::QueueInterruptRequestsLocked() {
  if (unbound_ || usb_error_ || intr_unbound_) {
    return;
  }
  QueueInRequestsLocked(intr_ep_, intr_max_packet_, "interrupt");
}

template <typename Callable>
void Device::PostToDispatcher(Callable&& task) {
  async::PostTask(dispatcher(),
                  [alive = dispatcher_alive_, task = std::forward<Callable>(task)] mutable {
                    if (!alive->load(std::memory_order_acquire)) {
                      return;
                    }
                    task();
                  });
}

void Device::SnoopChannelWrite(enum SnoopPacketType type, bool is_received, const uint8_t* bytes,
                               size_t length) {
  if (snoop_server_.has_value()) {
    if ((snoop_seq_ - acked_snoop_seq_) > kSeqNumMaxDiff) {
      if (!snoop_warning_emitted_) {
        fdf::warn(
            "Too many snoop packets not acked, current seq: {}, acked seq: {}, skipping snoop packets",
            snoop_seq_, acked_snoop_seq_);
        snoop_warning_emitted_ = true;
      }
      return;
    }
    // Reset log when the acked sequence number catches up.
    snoop_warning_emitted_ = false;

    fidl::Arena arena;
    auto builder = fhbt::wire::SnoopOnObservePacketRequest::Builder(arena);
    builder.direction(is_received ? fhbt::PacketDirection::kControllerToHost
                                  : fhbt::PacketDirection::kHostToController);

    switch (type) {
      case SnoopPacketType::kEvent: {
        ZX_DEBUG_ASSERT(is_received);
        builder.packet(fhbt::wire::SnoopPacket::WithEvent(
            arena, fidl::VectorView<uint8_t>::FromExternal(const_cast<uint8_t*>(bytes), length)));
        break;
      }
      case SnoopPacketType::kCommand: {
        ZX_DEBUG_ASSERT(!is_received);
        builder.packet(fhbt::wire::SnoopPacket::WithCommand(
            arena, fidl::VectorView<uint8_t>::FromExternal(const_cast<uint8_t*>(bytes), length)));
        break;
      }
      case SnoopPacketType::kAclData: {
        builder.packet(fhbt::wire::SnoopPacket::WithAcl(
            arena, fidl::VectorView<uint8_t>::FromExternal(const_cast<uint8_t*>(bytes), length)));
        break;
      }
      case SnoopPacketType::kScoData: {
        builder.packet(fhbt::wire::SnoopPacket::WithSco(
            arena, fidl::VectorView<uint8_t>::FromExternal(const_cast<uint8_t*>(bytes), length)));
        break;
      }
      case SnoopPacketType::kIsoData: {
        builder.packet(fhbt::wire::SnoopPacket::WithIso(
            arena, fidl::VectorView<uint8_t>::FromExternal(const_cast<uint8_t*>(bytes), length)));
        break;
      }
      default:
        ZX_PANIC("Invalid snoop packet type");
    }

    builder.sequence(snoop_seq_++);
    fidl::OneWayStatus result =
        fidl::WireSendEvent(*snoop_server_)->OnObservePacket(builder.Build());
    if (!result.ok()) {
      fdf::error("Failed to send snoop packet: {}, unbinding snoop server",
                 result.error().status_string());
      snoop_server_->Close(ZX_ERR_INTERNAL);
      snoop_server_.reset();
    }
  }
}

template <typename PayloadFn>
Device::CompletionAction Device::ProcessCompletionLocked(usb::EndpointClient<Device>& ep,
                                                         fendpoint::Completion& completion,
                                                         const CompletionConfig& cfg,
                                                         std::optional<zx_status_t>& error_status,
                                                         PayloadFn&& on_payload) {
  auto record_fatal = [&](zx_status_t status) __TA_REQUIRES(mutex_) {
    usb_error_ = true;
    if (!error_status.has_value()) {
      error_status = status;
    }
    return CompletionAction::kFatalError;
  };

  if (!completion.request().has_value()) {
    fdf::error("bt-transport-usb: {} completion missing request", cfg.label);
    if (unbound_ || usb_error_ || (cfg.require_sco_active && !sco_active_)) {
      return CompletionAction::kIgnored;
    }
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    return record_fatal((status == ZX_OK) ? ZX_ERR_INTERNAL : status);
  }

  usb::FidlRequest req(std::move(*completion.request()));
  auto return_req = fit::defer([&] { ep.PutRequest(std::move(req)); });

  if (unbound_ || usb_error_ || (cfg.require_sco_active && !sco_active_)) {
    return CompletionAction::kIgnored;
  }

  const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
  if (cfg.ignore_canceled && status == ZX_ERR_CANCELED) {
    // When the alt setting is changed, requests are canceled and should not be requeued.
    return CompletionAction::kIgnored;
  }
  if (cfg.drain_inactive_cancel && status == ZX_ERR_CANCELED && !sco_active_) {
    return CompletionAction::kCanceledInactive;
  }
  if (cfg.ignore_stall && status == ZX_ERR_IO_INVALID) {
    fdf::trace("bt-transport-usb: {} request stalled, ignoring.", cfg.label);
    return CompletionAction::kStalled;
  }
  if (status != ZX_OK) {
    return record_fatal(status);
  }

  const size_t length = completion.transfer_size().value_or(0);
  zx::result<MappedSlice> mapped =
      ValidateAndMapBuffer(req, ep, cfg.max_buf_size, length, cfg.invalidate_cache);
  if (mapped.is_error()) {
    fdf::error("bt-transport-usb: failed to map {} buffer: {}", cfg.label, mapped);
    return record_fatal(mapped.status_value());
  }

  on_payload(mapped->bytes);
  return CompletionAction::kProcessed;
}

void Device::HciEventComplete(std::vector<fendpoint::Completion> completions) {
  fdf::trace("bt-transport-usb: Event received");
  std::vector<std::vector<uint8_t>> complete_packets;
  std::optional<zx_status_t> error_status;
  bool should_requeue = false;

  const CompletionConfig cfg{
      .max_buf_size = intr_max_packet_,
      .invalidate_cache = true,
      .require_sco_active = false,
      .ignore_stall = false,
      .ignore_canceled = false,
      .drain_inactive_cancel = false,
      .label = "HCI event",
  };

  {
    std::lock_guard lock(mutex_);
    for (auto& completion : completions) {
      const CompletionAction action = ProcessCompletionLocked(
          intr_ep_, completion, cfg, error_status,
          [this, &complete_packets](std::span<const uint8_t> bytes) __TA_REQUIRES(mutex_) {
            const uint8_t* byte_buffer = bytes.data();
            const size_t length = bytes.size();

            // Fast path: a single complete event fits in the received transfer with no buffered
            // prefix.
            if (event_buffer_offset_ == 0 && length >= sizeof(HciEventHeader)) {
              uint8_t event_parameter_total_size = byte_buffer[1];
              size_t packet_size = event_parameter_total_size + sizeof(HciEventHeader);
              if (packet_size == length) {
                complete_packets.emplace_back(byte_buffer, byte_buffer + length);
                return;
              }
            }

            // General path: accumulate into event_buffer_ and emit all complete events.
            if (event_buffer_offset_ + length > sizeof(event_buffer_)) {
              fdf::error("bt-transport-usb: event_buffer would overflow!");
              event_buffer_offset_ = 0;
              event_buffer_packet_length_ = 0;
              return;
            }
            if (length > 0) {
              memcpy(&event_buffer_[event_buffer_offset_], byte_buffer, length);
              event_buffer_offset_ += length;
            }

            while (event_buffer_offset_ >= sizeof(HciEventHeader)) {
              if (event_buffer_packet_length_ == 0) {
                uint8_t event_parameter_total_size = event_buffer_[1];
                event_buffer_packet_length_ = event_parameter_total_size + sizeof(HciEventHeader);
              }
              if (event_buffer_packet_length_ > event_buffer_offset_) {
                fdf::trace(
                    "bt-transport-usb: Received incomplete chunk of HCI event packet. Appended "
                    "to buffer.");
                break;
              }
              fdf::trace(
                  "bt-transport-usb: Accumulated full HCI event packet, sending on command & "
                  "snoop channels.");
              complete_packets.emplace_back(event_buffer_,
                                            event_buffer_ + event_buffer_packet_length_);

              const size_t remaining = event_buffer_offset_ - event_buffer_packet_length_;
              if (remaining > 0) {
                memmove(event_buffer_, event_buffer_ + event_buffer_packet_length_, remaining);
              }
              event_buffer_offset_ = remaining;
              event_buffer_packet_length_ = 0;
            }
          });
      if (action == CompletionAction::kProcessed) {
        should_requeue = true;
      }
    }
  }

  // We are on a USB completion thread, so post FIDL calls to the driver dispatcher thread before
  // re-queuing USB requests so observing a re-queued request causally implies delivery has been
  // scheduled.
  for (auto& packet : complete_packets) {
    PostToDispatcher([this, packet = std::move(packet)] mutable {
      std::lock_guard dispatcher_lock(dispatcher_checker_);

      // Handle the interrupt as long as either HciTransport protocol or Snoop protocol is open.
      if (!snoop_server_.has_value() && hci_transport_binding_.size() == 0) {
        fdf::debug(
            "bt-transport-usb: received hci event while HciTransport connection and Snoop "
            "client are closed");
        return;
      }

      if (hci_transport_binding_.size()) {
        auto fidl_vec_view = fidl::VectorView<uint8_t>::FromExternal(packet);
        fidl::Arena arena;

        hci_transport_binding_.ForEachBinding(
            [&](const fidl::ServerBinding<fhbt::HciTransport>& binding) {
              auto received_packet = fhbt::wire::ReceivedPacket::WithEvent(arena, fidl_vec_view);
              fidl::OneWayStatus result = fidl::WireSendEvent(binding)->OnReceive(received_packet);

              if (!result.ok()) {
                fdf::error("Failed to send event packet to host: {}", result.status_string());
              }
            });
      }

      SnoopChannelWrite(SnoopPacketType::kEvent, /*is_received=*/true, packet.data(),
                        packet.size());
    });
  }

  if (error_status.has_value()) {
    HandleUsbResponseError(*error_status, "hci event");
    return;
  }

  if (should_requeue) {
    std::lock_guard lock(mutex_);
    QueueInterruptRequestsLocked();
  }
}

void Device::HciAclReadComplete(std::vector<fendpoint::Completion> completions) {
  fdf::trace("bt-transport-usb: ACL frame received");
  std::vector<std::vector<uint8_t>> packets;
  std::optional<zx_status_t> error_status;
  bool should_requeue = false;

  static constexpr CompletionConfig kCfg{
      .max_buf_size = ACL_MAX_FRAME_SIZE,
      .invalidate_cache = true,
      .require_sco_active = false,
      .ignore_stall = true,
      .ignore_canceled = false,
      .drain_inactive_cancel = false,
      .label = "ACL read",
  };

  {
    std::lock_guard lock(mutex_);
    for (auto& completion : completions) {
      const CompletionAction action = ProcessCompletionLocked(
          bulk_in_ep_, completion, kCfg, error_status, [&packets](std::span<const uint8_t> bytes) {
            packets.emplace_back(bytes.begin(), bytes.end());
          });
      if (action == CompletionAction::kProcessed || action == CompletionAction::kStalled) {
        should_requeue = true;
      }
    }
  }

  // We are on a USB completion thread, so post FIDL calls to the driver dispatcher thread.
  for (auto& packet : packets) {
    PostToDispatcher([this, packet = std::move(packet)] {
      std::scoped_lock dispatcher_lock(dispatcher_checker_);

      if (hci_transport_binding_.size()) {
        hci_transport_binding_.ForEachBinding(
            [&](const fidl::ServerBinding<fhbt::HciTransport>& binding) {
              auto received_packet = fhbt::ReceivedPacket::WithAcl(packet);
              fit::result<fidl::OneWayError> result =
                  fidl::SendEvent(binding)->OnReceive(received_packet);

              if (result.is_error()) {
                fdf::error("Failed to send ACL packet to host: {}",
                           result.error_value().status_string());
              }
            });
      } else {
        fdf::error("bt-transport-usb: ACL data received while HciTransport connection is closed");
      }

      // If the snoop client is available then try to write the packet even if HciTransport
      // connection was closed.
      SnoopChannelWrite(SnoopPacketType::kAclData, /*is_received=*/true, packet.data(),
                        packet.size());
    });
  }

  if (error_status.has_value()) {
    HandleUsbResponseError(*error_status, "ACL read");
    return;
  }

  if (should_requeue) {
    std::lock_guard lock(mutex_);
    QueueAclReadRequestsLocked();
  }
}

void Device::HciAclWriteComplete(std::vector<fendpoint::Completion> completions) {
  std::vector<std::vector<uint8_t>> packets;
  std::optional<zx_status_t> error_status;

  static constexpr CompletionConfig kCfg{
      .max_buf_size = ACL_MAX_FRAME_SIZE,
      .invalidate_cache = false,
      .require_sco_active = false,
      .ignore_stall = false,
      .ignore_canceled = false,
      .drain_inactive_cancel = false,
      .label = "ACL write",
  };

  {
    std::lock_guard lock(mutex_);
    for (auto& completion : completions) {
      ProcessCompletionLocked(bulk_out_ep_, completion, kCfg, error_status,
                              [&packets](std::span<const uint8_t> bytes) {
                                packets.emplace_back(bytes.begin(), bytes.end());
                              });
    }
  }

  // We are on a USB completion thread, so post FIDL calls to the driver dispatcher thread.
  for (auto& packet : packets) {
    PostToDispatcher([this, packet = std::move(packet)] {
      std::scoped_lock dispatcher_lock(dispatcher_checker_);

      if (!acl_completer_queue_.empty()) {
        acl_completer_queue_.front().Reply();
        acl_completer_queue_.pop();
      }

      SnoopChannelWrite(SnoopPacketType::kAclData, /*is_received=*/false, packet.data(),
                        packet.size());
    });
  }

  if (error_status.has_value()) {
    HandleUsbResponseError(*error_status, "ACL write");
  }
}

void Device::HciScoReadComplete(std::vector<fendpoint::Completion> completions) {
  fdf::trace("SCO frame received");
  const size_t completed_count = completions.size();
  std::optional<zx_status_t> error_status;
  bool should_requeue = false;

  static constexpr CompletionConfig kCfg{
      .max_buf_size = kScoMaxFrameSize,
      .invalidate_cache = true,
      .require_sco_active = true,
      .ignore_stall = true,
      .ignore_canceled = true,
      .drain_inactive_cancel = false,
      .label = "SCO read",
  };

  {
    std::scoped_lock lock(mutex_);
    for (auto& completion : completions) {
      const CompletionAction action =
          ProcessCompletionLocked(isoc_in_ep_, completion, kCfg, error_status,
                                  [this](std::span<const uint8_t> bytes) __TA_REQUIRES(mutex_) {
                                    sco_reassembler_.ProcessData({bytes.data(), bytes.size()});
                                  });
      if (action == CompletionAction::kProcessed || action == CompletionAction::kStalled) {
        should_requeue = true;
      }
    }
  }

  if (error_status.has_value()) {
    HandleUsbResponseError(*error_status, "SCO read");
  }

  // Decrement and notify after posting any delivery or error tasks so StopSco() waking is a causal
  // barrier that all completion-triggered tasks have been enqueued onto |dispatcher()|.
  {
    std::scoped_lock lock(mutex_);
    pending_sco_read_request_count_ -= std::min(pending_sco_read_request_count_, completed_count);
    if (pending_sco_read_request_count_ == 0) {
      sco_reads_drained_cnd_.notify_all();
    }
    if (!error_status.has_value() && should_requeue) {
      QueueScoReadRequestsLocked();
    }
  }
}

void Device::OnScoReassemblerPacket(cpp20::span<const uint8_t> packet) {
  std::vector<uint8_t> sco_packet(packet.data(),
                                  packet.data() + static_cast<uint32_t>(packet.size()));
  // We are on a USB completion thread (via HciScoReadComplete), so post FIDL calls to the driver
  // dispatcher thread.
  PostToDispatcher([this, packet = std::move(sco_packet)] {
    std::lock_guard dispatcher_lock(dispatcher_checker_);

    if (sco_connection_server_.has_value()) {
      fit::result<fidl::OneWayError> result = sco_connection_server_->OnReceive(packet);

      if (result.is_error()) {
        fdf::error("Failed to send SCO packet to host: {}", result.error_value().status_string());
      }
    } else {
      fdf::error("SCO data received while no connection is available.");
    }

    // If the snoop client available then try to write the packet even if sco connection was closed.
    SnoopChannelWrite(SnoopPacketType::kScoData, /*is_received=*/true, packet.data(),
                      packet.size());
  });
}

void Device::HciScoWriteComplete(std::vector<fendpoint::Completion> completions) {
  const size_t completed_count = completions.size();
  std::vector<std::optional<std::vector<uint8_t>>> completed_writes;
  std::optional<zx_status_t> error_status;

  static constexpr CompletionConfig kCfg{
      .max_buf_size = kScoMaxFrameSize,
      .invalidate_cache = false,
      .require_sco_active = false,
      .ignore_stall = false,
      .ignore_canceled = false,
      .drain_inactive_cancel = true,
      .label = "SCO write",
  };

  {
    std::scoped_lock lock(mutex_);
    for (auto& completion : completions) {
      const CompletionAction action = ProcessCompletionLocked(
          isoc_out_ep_, completion, kCfg, error_status,
          [&completed_writes](std::span<const uint8_t> bytes) {
            completed_writes.emplace_back(std::vector<uint8_t>(bytes.begin(), bytes.end()));
          });
      if (action == CompletionAction::kCanceledInactive) {
        // Drain the corresponding completer queued for the stopped SCO connection.
        completed_writes.emplace_back(std::nullopt);
      }
    }
  }

  // We are on a USB completion thread, so post FIDL calls to the driver dispatcher thread.
  for (auto& maybe_packet : completed_writes) {
    PostToDispatcher([this, maybe_packet = std::move(maybe_packet)] {
      std::scoped_lock dispatcher_lock(dispatcher_checker_);

      // Reply the completer for this packet.
      if (!sco_callback_queue_.empty()) {
        sco_callback_queue_.front()();
        sco_callback_queue_.pop();
      }

      if (maybe_packet.has_value()) {
        SnoopChannelWrite(SnoopPacketType::kScoData, /*is_received=*/false, maybe_packet->data(),
                          maybe_packet->size());
      }
    });
  }

  if (error_status.has_value()) {
    HandleUsbResponseError(*error_status, "SCO write");
  }

  // Decrement and notify after posting any completer or error tasks so StopSco() waking is a causal
  // barrier that all completion-triggered tasks have been enqueued onto |dispatcher()|.
  {
    std::scoped_lock lock(mutex_);
    pending_sco_write_request_count_ -= std::min(pending_sco_write_request_count_, completed_count);
    if (pending_sco_write_request_count_ == 0) {
      sco_writes_drained_cnd_.notify_all();
    }
  }
}

void Device::OnScoData(
    std::vector<uint8_t>& packet,
    fidl::Server<fuchsia_hardware_bluetooth::ScoConnection>::SendCompleter::Sync& completer) {
  std::lock_guard dispatcher_lock(dispatcher_checker_);

  const size_t length = packet.size();
  if (length == 0) {
    fdf::warn("SCO packet is empty, dropping");
    completer.Reply();
    return;
  }
  if (length > kScoMaxFrameSize) {
    fdf::error("SCO packet too large ({}), dropping", length);
    completer.Reply();
    return;
  }

  std::optional<usb::FidlRequest> req = isoc_out_ep_.GetRequest();
  // We don't have enough reqs.
  if (!req.has_value()) {
    fdf::error("Too many SCO packets in driver, closing SCO connection.");
    completer.Close(ZX_ERR_BAD_STATE);
    return;
  }

  req->clear_buffers();
  zx::result<std::vector<size_t>> copied =
      req->CachedCopyTo(0, packet.data(), length, isoc_out_ep_.GetMapped());
  if (copied.is_error() || std::accumulate(copied->begin(), copied->end(), size_t{0}) != length) {
    fdf::error("Failed to copy SCO packet ({} bytes): {}", length,
               copied.is_error() ? copied.status_string() : "short copy");
    isoc_out_ep_.PutRequest(std::move(*req));
    completer.Close(ZX_ERR_INTERNAL);
    return;
  }

  {
    std::lock_guard lock(mutex_);
    if (unbound_ || usb_error_ || !sco_active_ || isoc_out_unbound_) {
      isoc_out_ep_.PutRequest(std::move(*req));
      completer.Close(ZX_ERR_CANCELED);
      return;
    }
    fidl::OneWayStatus status = isoc_out_ep_.QueueRequest(std::move(*req));
    if (!status.ok()) {
      completer.Close(ZX_ERR_CANCELED);
      return;
    }
    ++pending_sco_write_request_count_;
  }

  sco_callback_queue_.push([completer = completer.ToAsync()] mutable { completer.Reply(); });
}

void Device::OnScoStop() {
  std::scoped_lock dispatcher_lock(dispatcher_checker_);
  (void)StopSco();
}

zx_status_t Device::StopSco() {
  uint8_t isoc_alt_setting = kIsocAltSettingInactive;
  {
    std::scoped_lock lock(mutex_);
    isoc_alt_setting = isoc_alt_setting_;
    sco_active_ = false;
    // Clear any partial SCO packets in the reassembler.
    sco_reassembler_.clear();
  }

  if (isoc_alt_setting == kIsocAltSettingInactive) {
    return ZX_OK;
  }

  auto is_disconnect_status = [](zx_status_t status) {
    return status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_IO_NOT_PRESENT ||
           status == ZX_ERR_CANCELED;
  };

  // StopSco() executes synchronously on |dispatcher()|, so no new SCO writes or Stop() can run
  // while we cancel and drain. Only endpoint completions or OnEndpointUnbind() (both on |ep_loop_|)
  // wake the condition variables.
  auto cancel_and_drain = [this, &is_disconnect_status](usb::EndpointClient<Device>& ep,
                                                        const char* name,
                                                        std::condition_variable& drained_cnd,
                                                        auto pending_count_fn, auto ep_unbound_fn)
                              __TA_REQUIRES(dispatcher_checker_) -> std::pair<zx_status_t, bool> {
    const zx_status_t cancel_status = CancelEndpoint(ep, name, /*teardown=*/false);
    if (cancel_status == ZX_OK) {
      std::unique_lock lock(mutex_);
      drained_cnd.wait(lock, [this, &pending_count_fn, &ep_unbound_fn]() __TA_REQUIRES(mutex_) {
        return pending_count_fn() == 0 || ep_unbound_fn() || unbound_;
      });
      return {ZX_OK, false};
    }

    size_t pending = 0;
    bool disconnected = false;
    {
      std::scoped_lock lock(mutex_);
      pending = pending_count_fn();
      disconnected = ep_unbound_fn() || unbound_ || is_disconnect_status(cancel_status);
    }
    if (pending > 0 && !disconnected) {
      fdf::error(
          "bt-transport-usb: {} cancel failed ({}) with {} pending requests; removing device", name,
          zx_status_get_string(cancel_status), pending);
      RequestRemoveLocked();
      return {cancel_status, true};
    }
    return {cancel_status, false};
  };

  const auto [in_cancel_status, in_aborted] = cancel_and_drain(
      isoc_in_ep_, "isoc in", sco_reads_drained_cnd_,
      [this]() __TA_REQUIRES(mutex_) { return pending_sco_read_request_count_; },
      [this]() __TA_REQUIRES(mutex_) { return isoc_in_unbound_; });
  if (in_aborted) {
    return in_cancel_status;
  }

  const auto [out_cancel_status, out_aborted] = cancel_and_drain(
      isoc_out_ep_, "isoc out", sco_writes_drained_cnd_,
      [this]() __TA_REQUIRES(mutex_) { return pending_sco_write_request_count_; },
      [this]() __TA_REQUIRES(mutex_) { return isoc_out_unbound_; });
  if (out_aborted) {
    return out_cancel_status;
  }

  zx_status_t status = usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[isoc_alt_setting].in,
                                           /*ss_com_desc=*/nullptr, /*enable=*/false);
  if (status != ZX_OK) {
    fdf::error("disabling isoc in endpoint failed with status: {}", zx_status_get_string(status));
  }

  status = usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[isoc_alt_setting].out,
                               /*ss_com_desc=*/nullptr, /*enable=*/false);
  if (status != ZX_OK) {
    fdf::error("disabling isoc out endpoint failed with status: {}", zx_status_get_string(status));
  }

  bool endpoints_gone = false;
  {
    std::scoped_lock lock(mutex_);
    isoc_alt_setting_ = kIsocAltSettingInactive;
    endpoints_gone = unbound_ || isoc_in_unbound_ || isoc_out_unbound_;
  }
  if (endpoints_gone) {
    return ZX_ERR_PEER_CLOSED;
  }
  if (is_disconnect_status(in_cancel_status)) {
    return in_cancel_status;
  }
  if (is_disconnect_status(out_cancel_status)) {
    return out_cancel_status;
  }
  return ZX_OK;
}

void Device::Send(SendRequest& request, SendCompleter::Sync& completer) {
  std::lock_guard dispatcher_lock(dispatcher_checker_);

  switch (request.Which()) {
    case fhbt::SentPacket::Tag::kIso:
      fdf::error("Unexpected ISO data packet.");
      completer.Reply();
      break;

    case fhbt::SentPacket::Tag::kAcl: {
      const std::vector<uint8_t>& acl = request.acl().value();
      const size_t length = acl.size();

      if (length == 0) {
        fdf::warn("ACL packet is empty, dropping");
        completer.Reply();
        break;
      }
      if (length > ACL_MAX_FRAME_SIZE) {
        fdf::error("Acl packet too large ({}), dropping", length);
        completer.Reply();
        break;
      }

      std::optional<usb::FidlRequest> req = bulk_out_ep_.GetRequest();
      // We don't have enough reqs.
      if (!req.has_value()) {
        fdf::error("No usb request available in the buffer, closing HciTransport connection.");
        completer.Reply();
        hci_transport_binding_.RemoveBindings(this);
        break;
      }

      req->clear_buffers();
      zx::result<std::vector<size_t>> copied =
          req->CachedCopyTo(0, acl.data(), length, bulk_out_ep_.GetMapped());
      if (copied.is_error() ||
          std::accumulate(copied->begin(), copied->end(), size_t{0}) != length) {
        fdf::error("Failed to copy ACL packet ({} bytes): {}", length,
                   copied.is_error() ? copied.status_string() : "short copy");
        bulk_out_ep_.PutRequest(std::move(*req));
        completer.Close(ZX_ERR_INTERNAL);
        break;
      }

      {
        std::lock_guard lock(mutex_);
        if (unbound_ || usb_error_ || bulk_out_unbound_) {
          bulk_out_ep_.PutRequest(std::move(*req));
          completer.Close(ZX_ERR_CANCELED);
          break;
        }
        fidl::OneWayStatus status = bulk_out_ep_.QueueRequest(std::move(*req));
        if (!status.ok()) {
          completer.Close(ZX_ERR_CANCELED);
          break;
        }
      }

      acl_completer_queue_.push(completer.ToAsync());
      break;
    }

    case fhbt::SentPacket::Tag::kCommand: {
      // There's no callback for command write operation.
      completer.Reply();
      SnoopChannelWrite(SnoopPacketType::kCommand, /*is_received=*/false,
                        request.command().value().data(), request.command().value().size());

      if (request.command().value().size() > fhbt::kCommandMax) {
        fdf::warn("Command packet too large ({}), dropping", request.command().value().size());
        break;
      }

      zx_status_t control_status =
          usb_control_out(&usb_, kClassDeviceOut, 0, 0, 0, ZX_TIME_INFINITE,
                          request.command().value().data(), request.command().value().size());
      if (control_status != ZX_OK) {
        fdf::error("usb_control_out failed: {}", zx_status_get_string(control_status));
        break;
      }
      break;
    }

    default:
      fdf::error("Unknown packet type: {}", static_cast<size_t>(request.Which()));
      completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
}

void Device::AckReceive(AckReceiveCompleter::Sync& completer) {
  // TODO(https://fxbug.dev/349616746): Implement flow control based on AckReceive.
}

void Device::ConfigureSco(ConfigureScoRequest& request, ConfigureScoCompleter::Sync& completer) {
  std::lock_guard dispatcher_lock(dispatcher_checker_);

  if (request.connection().has_value()) {
    if (sco_connection_server_.has_value()) {
      fdf::warn("A ScoConnection server end received, but connection has already established.");
    } else {
      sco_connection_server_.emplace(
          dispatcher(), std::move(request.connection().value()),
          [this](std::vector<uint8_t>& packet,
                 fidl::Server<fuchsia_hardware_bluetooth::ScoConnection>::SendCompleter::Sync&
                     completer) { OnScoData(packet, completer); },
          [this] { OnScoStop(); },
          [this](fidl::UnbindInfo) {
            std::lock_guard dispatcher_lock(dispatcher_checker_);
            sco_connection_server_.reset();
          });
    }
  }

  if (!request.coding_format().has_value() || !request.sample_rate().has_value() ||
      !request.encoding().has_value()) {
    fdf::error("Required field missing: {} {} {}",
               request.coding_format().has_value() ? "" : "coding_format",
               request.sample_rate().has_value() ? "" : "sample_rate",
               request.encoding().has_value() ? "" : "encoding");
    return;
  }

  // NOLINTBEGIN: bugprone-unchecked-optional-access (false positive)
  const auto& coding_format = request.coding_format().value();
  const auto& sample_rate = request.sample_rate().value();
  const auto& encoding = request.encoding().value();
  // NOLINTEND: bugprone-unchecked-optional-access

  uint8_t new_alt_setting = 0;

  // Only the settings for 1 voice channel are supported.
  // MSBC uses alt setting 1 because few controllers support alt setting 6.
  // See Core Spec v5.3, Vol 4, Part B, Section 2.1.1 for settings table.
  if (coding_format == fhbt::ScoCodingFormat::kMsbc ||
      (sample_rate == fhbt::ScoSampleRate::kKhz8 && encoding == fhbt::ScoEncoding::kBits8)) {
    new_alt_setting = 1;
  } else if (sample_rate == fhbt::ScoSampleRate::kKhz8 && encoding == fhbt::ScoEncoding::kBits16) {
    new_alt_setting = 2;
  } else if (sample_rate == fhbt::ScoSampleRate::kKhz16 && encoding == fhbt::ScoEncoding::kBits16) {
    new_alt_setting = 4;
  } else {
    fdf::warn("SCO configuration not supported");
    return;
  }

  if (new_alt_setting >= isoc_endp_descriptors_.size()) {
    fdf::error("isoc alt setting {} not supported, cannot configure SCO", new_alt_setting);
    return;
  }

  // If a previous SCO alt setting is still active, stop and disable it before switching.
  if (zx_status_t stop_status = StopSco(); stop_status != ZX_OK) {
    fdf::error("bt-transport-usb: failed to stop previous SCO session: {}",
               zx_status_get_string(stop_status));
    return;
  }

  {
    std::lock_guard lock(mutex_);
    if (unbound_ || usb_error_ || isoc_in_unbound_ || isoc_out_unbound_) {
      return;
    }
  }

  zx_status_t status = usb_set_interface(&usb_, kIsocInterfaceNum, new_alt_setting);
  if (status != ZX_OK) {
    fdf::error("usb_set_interface failed with status: {}", zx_status_get_string(status));
    return;
  }

  // Enable new endpoints.
  status = usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[new_alt_setting].in,
                               /*ss_com_desc=*/nullptr, /*enable=*/true);
  if (status != ZX_OK) {
    fdf::error("usb_enable_endpoint failed with status: {}", zx_status_get_string(status));
    return;
  }
  status = usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[new_alt_setting].out,
                               /*ss_com_desc=*/nullptr, /*enable=*/true);
  if (status != ZX_OK) {
    fdf::error("usb_enable_endpoint failed with status: {}", zx_status_get_string(status));
    usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[new_alt_setting].in,
                        /*ss_com_desc=*/nullptr, /*enable=*/false);
    return;
  }

  bool abort_enable = false;
  {
    std::lock_guard lock(mutex_);
    if (unbound_ || usb_error_ || isoc_in_unbound_ || isoc_out_unbound_) {
      abort_enable = true;
    } else {
      isoc_alt_setting_ = new_alt_setting;
      sco_active_ = true;

      // Clear any partial SCO packets in the reassembler.
      sco_reassembler_.clear();
      QueueScoReadRequestsLocked();
    }
  }
  if (abort_enable) {
    usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[new_alt_setting].out,
                        /*ss_com_desc=*/nullptr, /*enable=*/false);
    usb_enable_endpoint(&usb_, &isoc_endp_descriptors_[new_alt_setting].in,
                        /*ss_com_desc=*/nullptr, /*enable=*/false);
  }
}

void Device::handle_unknown_method(
    ::fidl::UnknownMethodMetadata<fuchsia_hardware_bluetooth::HciTransport> metadata,
    ::fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("Unknown method in HciTransport protocol, closing with ZX_ERR_NOT_SUPPORTED");
  completer.Close(ZX_ERR_NOT_SUPPORTED);
}

void Device::AcknowledgePackets(AcknowledgePacketsRequest& request,
                                AcknowledgePacketsCompleter::Sync& completer) {
  std::lock_guard dispatcher_lock(dispatcher_checker_);
  acked_snoop_seq_ = std::max(request.sequence(), acked_snoop_seq_);
}

void Device::handle_unknown_method(
    ::fidl::UnknownMethodMetadata<fuchsia_hardware_bluetooth::Snoop> metadata,
    ::fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("Unknown method in fidl::Server<fuchsia_hardware_bluetooth::Snoop>");
}

void Device::HandleUsbResponseError(zx_status_t status, const char* req_description) {
  fdf::error("{} request completed with error status ({}). Removing device", req_description,
             zx_status_get_string(status));
  // We are on a USB completion thread, so post device removal to the driver dispatcher thread.
  PostToDispatcher([this] {
    std::lock_guard dispatcher_lock(dispatcher_checker_);
    RequestRemoveLocked();
  });
}

}  // namespace bt_transport_usb

FUCHSIA_DRIVER_EXPORT2(bt_transport_usb::Device);
