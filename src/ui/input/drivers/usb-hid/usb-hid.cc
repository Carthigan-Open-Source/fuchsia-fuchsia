// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-hid.h"

#include <endian.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/sync/completion.h>
#include <lib/zx/result.h>
#include <stdlib.h>
#include <string.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <algorithm>
#include <cstdint>
#include <optional>
#include <string>
#include <string_view>
#include <utility>

#include <fbl/auto_lock.h>
#include <pretty/hexdump.h>
#include <usb/descriptors.h>
#include <usb/hid.h>
#include <usb/interface-list.h>

namespace usb_hid {

namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace fhidbus = fuchsia_hardware_hidbus;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

#define to_usb_hid(d) containerof(d, usb_hid_device_t, hiddev)

// This driver binds on any USB device that exposes HID reports. It passes the
// reports to the HID driver by implementing the HidBus protocol.

namespace {

constexpr uint16_t kLanguageEnglishUnitedStates = 0x0409;

}  // namespace

zx::result<std::optional<std::string>> UsbHidbus::GetUsbStringDescriptor(
    fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb, uint8_t descriptor_id) {
  if (descriptor_id == 0) {
    return zx::ok(std::nullopt);
  }
  if (!usb.is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }
  fidl::WireResult result =
      fidl::WireCall(usb)->GetStringDescriptor(descriptor_id, kLanguageEnglishUnitedStates);
  if (!result.ok()) {
    if (fdf::Logger::HasGlobalInstance()) {
      fdf::error("FIDL error calling GetStringDescriptor: {}", result.error());
    }
    return zx::error(result.status());
  }
  if (result->is_error()) {
    if (fdf::Logger::HasGlobalInstance()) {
      fdf::warn("GetStringDescriptor failed: {}", zx::make_result(result->error_value()));
    }
    return zx::error(result->error_value());
  }
  const fidl::StringView& descriptor = result->value()->descriptor;
  if (descriptor.empty()) {
    return zx::error(ZX_ERR_UNAVAILABLE);
  }
  if (descriptor.size() > fuchsia_hardware_hidbus::wire::kMaxNameLength) {
    return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
  }
  return zx::ok(std::string(descriptor.get()));
}

void UsbHidbus::PopulateOptionalStringDescriptors(
    fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb,
    const fdescriptor::wire::UsbDeviceDescriptor& device_desc, fidl::AnyArena& arena,
    fidl::WireTableBuilder<fhidbus::wire::HidInfo>& info_builder,
    fit::function<void(std::string_view, zx_status_t)> on_error) {
  auto fetch_optional_string = [&](uint8_t descriptor_id,
                                   std::string_view name) -> std::optional<std::string> {
    zx::result<std::optional<std::string>> result = GetUsbStringDescriptor(usb, descriptor_id);
    if (result.is_error()) {
      on_error(name, result.status_value());
      return std::nullopt;
    }
    return std::move(result.value());
  };

  if (std::optional<std::string> manufacturer =
          fetch_optional_string(device_desc.i_manufacturer, "manufacturer name")) {
    info_builder.manufacturer_name(arena, *manufacturer);
  }
  if (std::optional<std::string> product =
          fetch_optional_string(device_desc.i_product, "product name")) {
    info_builder.product_name(arena, *product);
  }
  if (std::optional<std::string> serial =
          fetch_optional_string(device_desc.i_serial_number, "serial number")) {
    info_builder.serial_number(arena, *serial);
  }
}

UsbHidbus::UsbHidbus() : fdf::DriverBase2(kDriverName) {}

void UsbHidbus::HandleBatchInterrupt(
    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
  for (auto& completion : completions) {
    HandleInterrupt(std::move(completion));
  }
}

void UsbHidbus::HandleInterrupt(fendpoint::Completion completion) {
  ZX_ASSERT(completion.request().has_value());
  ZX_ASSERT(completion.status().has_value());
  ZX_ASSERT(completion.transfer_size().has_value());

  usb::FidlRequest req(std::move(completion.request().value()));
  std::vector<uint8_t> buffer(*completion.transfer_size());
  auto actual = req.CopyFrom(0, buffer.data(), *completion.transfer_size(), ep_in_.GetMapped());
  ZX_ASSERT(actual.size() == 1);
  ZX_ASSERT(actual[0] == *completion.transfer_size());
  fdf::trace("usb-hid: callback request status {}", *completion.status());
  if (logger().GetSeverity() <= FUCHSIA_LOG_TRACE) {
    hexdump(buffer.data(), *completion.transfer_size());
  }

  bool requeue = true;
  switch (*completion.status()) {
    case ZX_ERR_IO_NOT_PRESENT:
      requeue = false;
      break;
    case ZX_OK:
      if (started_ && binding_) {
        fidl::Arena arena;
        auto report =
            fhidbus::wire::Report::Builder(arena)
                .buf(fidl::VectorView<uint8_t>::FromExternal(buffer.data(), buffer.size()))
                .timestamp(zx_clock_get_monotonic());
        if (completion.wake_lease().has_value()) {
          report.wake_lease(std::move(completion.wake_lease().value()));
        }
        auto result = fidl::WireSendEvent(*binding_)->OnReportReceived(report.Build());
        if (!result.ok()) {
          fdf::error("OnReportReceived failed: {}", result.error().FormatDescription());
        }
      }
      break;
    default:
      fdf::error("Not requeuing req: Unknown interrupt status {}", *completion.status());
      requeue = false;
      break;
  }

  if (requeue) {
    req.reset_buffers(ep_in_.GetMapped());
    req.CacheFlushInvalidate(ep_in_.GetMapped());
    fidl::OneWayStatus result = ep_in_.QueueRequest(std::move(req));
    if (!result.ok()) {
      fdf::error("Failed to queue requests: {}", result.FormatDescription());
    }
  } else {
    ep_in_.PutRequest(std::move(req));
  }
}

void UsbHidbus::Query(QueryCompleter::Sync& completer) { completer.ReplySuccess(info_); }

void UsbHidbus::Start(
    fidl::WireServer<fuchsia_hardware_hidbus::Hidbus>::StartCompleter::Sync& completer) {
  if (started_) {
    fdf::error("Already started");
    completer.ReplyError(ZX_ERR_ALREADY_BOUND);
    return;
  }

  started_ = true;
  zx::result<> status = ep_in_.QueueFreeRequest([this](usb::FidlRequest& req) {
    req.reset_buffers(ep_in_.GetMapped());
    req.CacheFlushInvalidate(ep_in_.GetMapped());
    return zx::ok();
  });
  if (status.is_error() && status.status_value() != ZX_ERR_SHOULD_WAIT) {
    fdf::error("Failed to queue requests: {}", status.status_string());
  }
  completer.ReplySuccess();
}

void UsbHidbus::Stop(StopCompleter::Sync& completer) { StopHidbus(); }

void UsbHidbus::StopHidbus() {
  started_ = false;
  // TODO(tkilbourn) set flag to stop requeueing the interrupt request when we start using this
  // callback
  if (set_report_completer_.has_value()) {
    auto completer = std::move(*set_report_completer_);
    set_report_completer_.reset();
    completer.ReplyError(ZX_ERR_IO_NOT_PRESENT);
  }
}

zx_status_t UsbHidbus::UsbHidControlIn(uint8_t req_type, uint8_t request, uint16_t value,
                                       uint16_t index, void* data, size_t length,
                                       size_t* out_length) {
  if (!usb_request_is_in(req_type) || length > fuchsia_hardware_usb::kMaxControlRequestLen ||
      (length > 0 && data == nullptr)) {
    return ZX_ERR_INVALID_ARGS;
  }
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = req_type,
      .b_request = request,
      .w_value = value,
      .w_index = index,
      .w_length = static_cast<uint16_t>(length),
  };
  fidl::WireResult result = fidl::WireCall(usb_)->ControlTransfer(setup, /*timeout_ns=*/0, {});
  if (!result.ok()) {
    fdf::error("FIDL error calling ControlTransfer: {}", result.error());
    return result.status();
  }
  if (result->is_error()) {
    fdf::warn("ControlTransfer failed: {}", zx::make_result(result->error_value()));
    return result->error_value();
  }
  const fidl::VectorView<uint8_t>& read_data = result->value()->read_data;
  if (read_data.size() > length || (out_length == nullptr && read_data.size() != length)) {
    return ZX_ERR_IO;
  }
  if (!read_data.empty()) {
    memcpy(data, read_data.data(), read_data.size());
  }
  if (out_length != nullptr) {
    *out_length = read_data.size();
  }
  return ZX_OK;
}

zx_status_t UsbHidbus::UsbHidControlOut(uint8_t req_type, uint8_t request, uint16_t value,
                                        uint16_t index, const void* data, size_t length,
                                        size_t* out_length) {
  if (!usb_request_is_out(req_type) || length > fuchsia_hardware_usb::kMaxControlRequestLen ||
      (length > 0 && data == nullptr)) {
    return ZX_ERR_INVALID_ARGS;
  }
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = req_type,
      .b_request = request,
      .w_value = value,
      .w_index = index,
      .w_length = static_cast<uint16_t>(length),
  };
  fidl::VectorView<uint8_t> write_data =
      (length > 0) ? fidl::VectorView<uint8_t>::FromExternal(
                         const_cast<uint8_t*>(reinterpret_cast<const uint8_t*>(data)), length)
                   : fidl::VectorView<uint8_t>{};
  fidl::WireResult result =
      fidl::WireCall(usb_)->ControlTransfer(setup, /*timeout_ns=*/0, write_data);
  if (!result.ok()) {
    fdf::error("FIDL error calling ControlTransfer: {}", result.error());
    return result.status();
  }
  if (result->is_error()) {
    fdf::warn("ControlTransfer failed: {}", zx::make_result(result->error_value()));
    return result->error_value();
  }
  if (out_length != nullptr) {
    *out_length = length;
  }
  return ZX_OK;
}

void UsbHidbus::GetDescriptor(fhidbus::wire::HidbusGetDescriptorRequest* request,
                              GetDescriptorCompleter::Sync& completer) {
  int desc_idx = -1;
  for (int i = 0; i < hid_desc_->bNumDescriptors; i++) {
    if (hid_desc_->descriptors[i].bDescriptorType == static_cast<uint16_t>(request->desc_type)) {
      desc_idx = i;
      break;
    }
  }
  if (desc_idx < 0) {
    completer.ReplyError(ZX_ERR_NOT_FOUND);
    return;
  }

  size_t desc_len = hid_desc_->descriptors[desc_idx].wDescriptorLength;
  std::vector<uint8_t> desc;
  desc.resize(desc_len);
  zx_status_t status = UsbHidControlIn(
      kStandardInterfaceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      usb_descriptor_w_value(static_cast<uint8_t>(request->desc_type)), interface_, desc.data(),
      desc_len, nullptr);
  if (status < 0) {
    fdf::error("Failed to read report descriptor {:#02x}: {}",
               static_cast<uint16_t>(request->desc_type), zx_status_get_string(status));
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess(fidl::VectorView<uint8_t>::FromExternal(desc.data(), desc.size()));
}

void UsbHidbus::GetReport(fhidbus::wire::HidbusGetReportRequest* request,
                          GetReportCompleter::Sync& completer) {
  std::vector<uint8_t> report;
  report.resize(request->len);
  size_t actual;
  auto status = UsbHidControlIn(
      kClassInterfaceIn, fidl::ToUnderlying(fdescriptor::HidRequest::kGetReport),
      static_cast<uint16_t>(static_cast<uint16_t>(request->rpt_type) << 8 | request->rpt_id),
      interface_, report.data(), report.size(), &actual);
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  report.resize(actual);
  completer.ReplySuccess(fidl::VectorView<uint8_t>::FromExternal(report.data(), report.size()));
}

void UsbHidbus::SetReportComplete(std::vector<fendpoint::Completion> completions) {
  for (auto& completion : completions) {
    if (completion.request().has_value()) {
      ep_out_->PutRequest(usb::FidlRequest(std::move(*completion.request())));
    }

    const zx_status_t status = *completion.status();
    const zx_status_t post_status = async::PostTask(dispatcher(), [this, status]() {
      if (!set_report_completer_.has_value()) {
        // Shutting down. Probably has already replied.
        return;
      }

      auto completer = std::move(*set_report_completer_);
      set_report_completer_.reset();
      if (status == ZX_OK) {
        completer.ReplySuccess();
        return;
      }
      completer.ReplyError(status);
    });
    if (post_status != ZX_OK && post_status != ZX_ERR_BAD_STATE) {
      fdf::error("Failed to post SetReport completion task: {}", zx_status_get_string(post_status));
    }
  }
}

void UsbHidbus::SetReport(fhidbus::wire::HidbusSetReportRequest* request,
                          SetReportCompleter::Sync& completer) {
  if (ep_out_.has_value()) {
    if (set_report_completer_.has_value()) {
      completer.ReplyError(ZX_ERR_SHOULD_WAIT);
      return;
    }

    bool prepared = false;
    zx::result<> result = ep_out_->QueueFreeRequest([&](usb::FidlRequest& req) -> zx::result<> {
      req.clear_buffers();
      zx::result<std::vector<size_t>> actual =
          req.CachedCopyTo(0, request->data.data(), request->data.size(), ep_out_->GetMapped());
      if (actual.is_error()) {
        return actual.take_error();
      }
      ZX_ASSERT(actual->size() == 1);
      if (request->data.size() != (*actual)[0]) {
        return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
      }
      req->data()->at(0).size((*actual)[0]);
      prepared = true;
      return zx::ok();
    });
    if (result.is_error()) {
      if (prepared) {
        fdf::error("Failed to queue requests: {}", result.status_string());
      }
      completer.ReplyError(result.status_value());
      return;
    }
    set_report_completer_ = completer.ToAsync();
    return;
  }
  auto status = UsbHidControlOut(
      kClassInterfaceOut, fidl::ToUnderlying(fdescriptor::HidRequest::kSetReport),
      (static_cast<uint16_t>(static_cast<uint16_t>(request->rpt_type) << 8 | request->rpt_id)),
      interface_, request->data.data(), request->data.size(), NULL);
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess();
}

void UsbHidbus::GetIdle(fhidbus::wire::HidbusGetIdleRequest* request,
                        GetIdleCompleter::Sync& completer) {
  uint8_t duration = 0;
  auto status =
      UsbHidControlIn(kClassInterfaceIn, fidl::ToUnderlying(fdescriptor::HidRequest::kGetIdle),
                      request->rpt_id, interface_, &duration, sizeof(duration), NULL);
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess(duration);
}

void UsbHidbus::SetIdle(fhidbus::wire::HidbusSetIdleRequest* request,
                        SetIdleCompleter::Sync& completer) {
  auto status = UsbHidControlOut(
      kClassInterfaceOut, fidl::ToUnderlying(fdescriptor::HidRequest::kSetIdle),
      static_cast<uint16_t>((request->duration << 8) | request->rpt_id), interface_, NULL, 0, NULL);
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess();
}

void UsbHidbus::GetProtocol(GetProtocolCompleter::Sync& completer) {
  uint8_t protocol = 0;
  auto status =
      UsbHidControlIn(kClassInterfaceIn, fidl::ToUnderlying(fdescriptor::HidRequest::kGetProtocol),
                      0, interface_, &protocol, sizeof(protocol), NULL);
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess(static_cast<fhidbus::wire::HidProtocol>(protocol));
}

void UsbHidbus::SetProtocol(fhidbus::wire::HidbusSetProtocolRequest* request,
                            SetProtocolCompleter::Sync& completer) {
  auto status = UsbHidControlOut(
      kClassInterfaceOut, fidl::ToUnderlying(fdescriptor::HidRequest::kSetProtocol),
      static_cast<uint8_t>(request->protocol), interface_, NULL, 0, NULL);
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess();
}

void UsbHidbus::Stop(fdf::StopCompleter completer) {
  StopHidbus();
  if (ep_in_.client().is_valid()) {
    fidl::WireResult result = ep_in_.client().wire_sync()->CancelAll();
    if (!result.ok()) {
      fdf::error("Failed to cancel all for in endpoint: {}", result.FormatDescription());
    } else if (result->is_error()) {
      fdf::error("Failed to cancel all for in endpoint: {}",
                 zx_status_get_string(result->error_value()));
    }
    ep_in_.Close();
  }
  if (ep_out_.has_value() && ep_out_->client().is_valid()) {
    fidl::WireResult result = ep_out_->client().wire_sync()->CancelAll();
    if (!result.ok()) {
      fdf::error("Failed to cancel all for out endpoint: {}", result.FormatDescription());
    } else if (result->is_error()) {
      fdf::error("Failed to cancel all for out endpoint: {}",
                 zx_status_get_string(result->error_value()));
    }
    ep_out_->Close();
  }
  completer(zx::ok());
}

void UsbHidbus::FindDescriptors(const usb_descriptors::Interface& interface,
                                const usb_hid_descriptor_t** hid_desc,
                                const usb_endpoint_info_descriptor_t** endptin,
                                const usb_endpoint_info_descriptor_t** endptout) {
  for (const auto& descriptor : interface.GetDescriptorList()) {
    if (descriptor.b_descriptor_type == fidl::ToUnderlying(fdescriptor::DescriptorType::kHid)) {
      if (descriptor.b_length < sizeof(usb_hid_descriptor_t)) {
        fdf::error("HID descriptor is too small (b_length = {})", descriptor.b_length);
        continue;
      }
      auto temp_hid_desc = reinterpret_cast<const usb_hid_descriptor_t*>(&descriptor);
      if (descriptor.b_length <
          sizeof(usb_hid_descriptor_t) +
              temp_hid_desc->bNumDescriptors * sizeof(usb_hid_descriptor_entry_t)) {
        fdf::error("HID descriptor bLength {} is too small for bNumDescriptors {}",
                   descriptor.b_length, temp_hid_desc->bNumDescriptors);
        continue;
      }
      *hid_desc = temp_hid_desc;
    } else if (descriptor.b_descriptor_type ==
               fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint)) {
      if (descriptor.b_length < sizeof(usb_endpoint_info_descriptor_t)) {
        fdf::error("Endpoint descriptor is too small (b_length = {})", descriptor.b_length);
        continue;
      }
      auto endpt_desc = reinterpret_cast<const usb_endpoint_info_descriptor_t*>(&descriptor);
      if (usb_ep_type(endpt_desc) == fdescriptor::EndpointType::kInterrupt) {
        switch (usb_ep_direction(endpt_desc)) {
          case fdescriptor::EndpointDirection::kIn:
            *endptin = endpt_desc;
            break;
          case fdescriptor::EndpointDirection::kOut:
            *endptout = endpt_desc;
            break;
          default:
            break;
        }
      }
    }
  }
}

bool UsbHidbus::IsFidoAllianceReportDescriptor(cpp20::span<const uint8_t> report_desc) {
  // Per USB HID 1.11 section 6.2.2.2 / 6.2.2.7 and FIDO U2F / CTAPHID specifications, FIDO
  // Alliance HID report descriptors begin with Global item Usage Page (0xF1D0), encoded either as
  // a 2-byte short item (0x06, 0xD0, 0xF1) or a 4-byte short item (0x07, 0xD0, 0xF1, 0x00, 0x00).
  if (report_desc.size() >= 3 && report_desc[0] == 0x06 && report_desc[1] == 0xd0 &&
      report_desc[2] == 0xf1) {
    return true;
  }
  if (report_desc.size() >= 5 && report_desc[0] == 0x07 && report_desc[1] == 0xd0 &&
      report_desc[2] == 0xf1 && report_desc[3] == 0x00 && report_desc[4] == 0x00) {
    return true;
  }
  return false;
}

zx::result<> UsbHidbus::Start(fdf::DriverContext context) {
  zx::result usb_fidl = context.incoming().Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("Failed to connect to usb fidl: {}", usb_fidl);
    return usb_fidl.take_error();
  }
  usb_ = std::move(usb_fidl).value();

  fidl::WireResult device_desc_result = fidl::WireCall(usb_)->GetDeviceDescriptor();
  if (!device_desc_result.ok()) {
    fdf::error("Failed to get USB device descriptor: {}", device_desc_result.FormatDescription());
    return zx::error(device_desc_result.status());
  }
  const fdescriptor::wire::UsbDeviceDescriptor& device_desc = device_desc_result->descriptor;
  auto info_builder = fhidbus::wire::HidInfo::Builder(arena_);
  info_builder.vendor_id(device_desc.id_vendor).product_id(device_desc.id_product).version(0);

  PopulateOptionalStringDescriptors(
      usb_.borrow(), device_desc, arena_, info_builder, [](std::string_view name, zx_status_t err) {
        fdf::warn("Failed to get {}: {}", name, zx_status_get_string(err));
      });

  zx::result<usb_descriptors::InterfaceList> interface_list =
      usb_descriptors::InterfaceList::Create(usb_.borrow(), /*skip_alt=*/true);
  if (interface_list.is_error()) {
    fdf::error("Failed to get USB interface list: {}", interface_list);
    return interface_list.take_error();
  }
  usb_interface_list_.emplace(std::move(*interface_list));

  auto interface_iter = usb_interface_list_->begin();
  if (interface_iter == usb_interface_list_->end()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  const usb_descriptors::Interface& interface = *interface_iter;

  const usb_hid_descriptor_t* hid_desc = nullptr;
  const usb_endpoint_info_descriptor_t* endptin = nullptr;
  const usb_endpoint_info_descriptor_t* endptout = nullptr;

  FindDescriptors(interface, &hid_desc, &endptin, &endptout);
  if (!hid_desc) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  if (!endptin) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  hid_desc_ = hid_desc;
  interface_ = interface.descriptor()->b_interface_number;
  for (int i = 0; i < hid_desc_->bNumDescriptors; i++) {
    if (hid_desc_->descriptors[i].bDescriptorType ==
        static_cast<uint16_t>(fhidbus::wire::HidDescriptorType::kReport)) {
      size_t desc_len = le16toh(hid_desc_->descriptors[i].wDescriptorLength);
      if (desc_len == 0) {
        break;
      }
      std::vector<uint8_t> desc(desc_len);
      size_t actual_len = 0;
      zx_status_t desc_status = UsbHidControlIn(
          kStandardInterfaceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
          usb_descriptor_w_value(static_cast<uint8_t>(fhidbus::wire::HidDescriptorType::kReport)),
          interface_, desc.data(), desc_len, &actual_len);
      // Leave FIDO security keys unclaimed so Starnix usbfs can claim their interrupt endpoints
      // directly.
      if (desc_status == ZX_OK && IsFidoAllianceReportDescriptor(cpp20::span<const uint8_t>(
                                      desc.data(), std::min(actual_len, desc.size())))) {
        fdf::info("Skipping usb-hid bind for FIDO Alliance HID interface {}", interface_);
        return zx::error(ZX_ERR_NOT_SUPPORTED);
      }
      break;
    }
  }
  // Calculation according to 9.6.6 of USB2.0 Spec for interrupt endpoints
  fidl::WireResult speed_result = fidl::WireCall(usb_)->GetDeviceSpeed();
  if (!speed_result.ok()) {
    fdf::error("Failed to get USB device speed: {}", speed_result.FormatDescription());
    return zx::error(speed_result.status());
  }
  switch (const fdescriptor::UsbSpeed speed = speed_result->speed) {
    case fdescriptor::UsbSpeed::kLow:
    case fdescriptor::UsbSpeed::kFull:
      if (endptin->b_interval > 255 || endptin->b_interval < 1) {
        fdf::error("bInterval for LOW/FULL Speed EPs must be between 1 and 255. bInterval = {}",
                   endptin->b_interval);
        return zx::error(ZX_ERR_OUT_OF_RANGE);
      }
      info_builder.polling_rate(zx::msec(endptin->b_interval).to_usecs());
      break;
    case fdescriptor::UsbSpeed::kHigh:
      if (endptin->b_interval > 16 || endptin->b_interval < 1) {
        fdf::error("bInterval for HIGH Speed EPs must be between 1 and 16. bInterval = {}",
                   endptin->b_interval);
        return zx::error(ZX_ERR_OUT_OF_RANGE);
      }
      info_builder.polling_rate((uint64_t{1} << (endptin->b_interval - 1)) *
                                zx::usec(125).to_usecs());
      break;
    default:
      fdf::error("Unrecognized USB Speed {}", fidl::ToUnderlying(speed));
      return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  zx_status_t status = ep_in_.Init(endptin->b_endpoint_address, usb_, dispatcher());
  if (status != ZX_OK) {
    fdf::error("Failed to init IN ep: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  if (endptout) {
    ep_out_.emplace(usb::EndpointType::INTERRUPT, this, std::mem_fn(&UsbHidbus::SetReportComplete));
    status = ep_out_->Init(endptout->b_endpoint_address, usb_, dispatcher());
    if (status != ZX_OK) {
      fdf::error("Failed to init IN ep {}", status);
      return zx::error(status);
    }
    auto actual = ep_out_->AddRequests(1, usb_ep_max_packet(endptout));
    if (actual == 0) {
      fdf::error("Could not add any requests!");
      return zx::error(ZX_ERR_INTERNAL);
    }
    if (actual != 1) {
      fdf::warn("Wanted {} request, got {} requests", 1, actual);
    }
  }

  info_builder.dev_num(interface_);
  if (interface.descriptor()->b_interface_protocol == fdescriptor::HidProtocol::kKbd) {
    info_builder.boot_protocol(fhidbus::wire::HidBootProtocol::kKbd);
  } else if (interface.descriptor()->b_interface_protocol == fdescriptor::HidProtocol::kMouse) {
    info_builder.boot_protocol(fhidbus::wire::HidBootProtocol::kPointer);
  } else {
    info_builder.boot_protocol(fhidbus::wire::HidBootProtocol::kNone);
  }
  info_ = info_builder.Build();

  auto actual = ep_in_.AddRequests(1, usb_ep_max_packet(endptin));
  if (actual == 0) {
    fdf::error("Could not add any requests!");
    return zx::error(ZX_ERR_INTERNAL);
  }
  if (actual != 1) {
    fdf::warn("Wanted {} request, got {} requests", 1, actual);
  }

  auto result = outgoing()->AddService<fhidbus::Service>(fhidbus::Service::InstanceHandler({
      .device = [this](fidl::ServerEnd<fhidbus::Hidbus> server_end) {
        if (binding_) {
          server_end.Close(ZX_ERR_ALREADY_BOUND);
          return;
        }
        binding_.emplace(dispatcher(), std::move(server_end), this, [this](fidl::UnbindInfo info) {
          StopHidbus();
          binding_.reset();
        });
      },
  }));
  if (result.is_error()) {
    fdf::error("Failed to add Hidbus protocol: {}", result);
    return result.take_error();
  }

  std::vector offers = {fdf::MakeOffer2<fhidbus::Service>()};
  zx::result child = AddChild(kChildNodeName, {}, offers);
  if (child.is_error()) {
    fdf::error("Failed to add child: {}", child);
    return child.take_error();
  }
  child_ = std::move(child.value());

  return zx::ok();
}

}  // namespace usb_hid

FUCHSIA_DRIVER_EXPORT2(usb_hid::UsbHidbus);
