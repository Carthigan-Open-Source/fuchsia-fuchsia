// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-virtual-bus/tests/virtual-bus-tester/host.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <lib/driver/compat/cpp/compat.h>

#include <limits>

#include <usb/descriptors.h>
#include <usb/request-cpp.h>

namespace virtualbus {
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

void Device::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  if (request.is_in()) {
    static const size_t kMaxControlDataSize = 100;
    size_t actual;
    std::vector<uint8_t> data(kMaxControlDataSize);
    auto status = usb_client_.ControlIn(kStandardInterfaceIn, 0xFF, 0xA, 0, ZX_TIME_INFINITE,
                                        data.data(), data.size(), &actual);
    if (status != ZX_OK) {
      completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
      return;
    }
    data.resize(actual);
    completer.Reply(zx::ok(std::move(data)));
    return;
  }

  auto status = usb_client_.ControlOut(kStandardInterfaceOut, 0xFF, 0xA, 0, ZX_TIME_INFINITE,
                                       request.out_data().data(), request.out_data().size());
  if (status != ZX_OK) {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }
  completer.Reply(zx::ok(std::vector<uint8_t>{}));
}

void Device::ControlRequestQueue(ControlRequestQueueRequest& request,
                                 ControlRequestQueueCompleter::Sync& completer) {
  static constexpr size_t kMaxControlInDataSize = 100;
  const bool is_in = request.is_in();
  const size_t length = is_in ? kMaxControlInDataSize : request.out_data().size();
  if (length > std::numeric_limits<uint16_t>::max()) {
    completer.Reply(zx::error(ZX_ERR_OUT_OF_RANGE));
    return;
  }
  const size_t parent_req_size = usb_client_.GetRequestSize();

  std::optional<usb::Request<void>> req;
  zx_status_t status = usb::Request<void>::Alloc(&req, length, 0, parent_req_size);
  if (status != ZX_OK || !req.has_value()) {
    completer.Reply(zx::error(status != ZX_OK ? status : ZX_ERR_INTERNAL));
    return;
  }

  usb::Request<void>& req_ref = *req;
  usb_request_t* raw_req = req_ref.request();
  raw_req->header.ep_address = 0;
  raw_req->header.length = length;
  raw_req->direct = request.direct();
  raw_req->setup.bm_request_type = is_in ? kStandardInterfaceIn : kStandardInterfaceOut;
  raw_req->setup.b_request = 0xFF;
  raw_req->setup.w_value = 0xA;
  raw_req->setup.w_index = 0;
  raw_req->setup.w_length = static_cast<uint16_t>(length);

  if (!is_in && length > 0) {
    const size_t copied = req_ref.CopyTo(request.out_data().data(), length, 0);
    if (copied != length) {
      completer.Reply(zx::error(ZX_ERR_IO));
      return;
    }
  }

  struct ControlQueueContext {
    ControlRequestQueueCompleter::Async completer;
    size_t parent_req_size;
    bool is_in;
  };
  auto* ctx = new ControlQueueContext{
      .completer = completer.ToAsync(),
      .parent_req_size = parent_req_size,
      .is_in = is_in,
  };
  const usb_request_complete_callback_t complete_cb = {
      .callback = [](void* raw_ctx, usb_request_t* completed_req) {
        std::unique_ptr<ControlQueueContext> ctx(static_cast<ControlQueueContext*>(raw_ctx));
        usb::Request<void> owned_req(completed_req, ctx->parent_req_size);
        const zx_status_t status = owned_req.request()->response.status;
        if (status != ZX_OK) {
          ctx->completer.Reply(zx::error(status));
          return;
        }
        std::vector<uint8_t> in_data;
        if (ctx->is_in) {
          const size_t actual = owned_req.request()->response.actual;
          in_data.resize(actual);
          if (actual > 0) {
            const size_t copied = owned_req.CopyFrom(in_data.data(), actual, 0);
            if (copied != actual) {
              ctx->completer.Reply(zx::error(ZX_ERR_IO));
              return;
            }
          }
        }
        ctx->completer.Reply(zx::ok(std::move(in_data)));
      },
      .ctx = ctx,
  };

  usb_client_.RequestQueue(req_ref.take(), &complete_cb);
}

void Device::Out(OutRequest& request, OutCompleter::Sync& completer) {
  if (out_completer_.has_value()) {
    completer.Close(ZX_ERR_BAD_STATE);
    return;
  }
  out_completer_ = completer.ToAsync();

  QueueOut(std::move(request.data()));
}

void Device::In(InRequest& request, InCompleter::Sync& completer) {
  if (in_completer_.has_value()) {
    completer.Close(ZX_ERR_BAD_STATE);
    return;
  }
  in_completer_ = completer.ToAsync();

  QueueIn(request.size());
}

zx::result<> Device::Start(fdf::DriverContext context) {
  if (!incoming_) {
    incoming_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());
  }
  zx::result<ddk::UsbProtocolClient> usb = compat::ConnectBanjo<ddk::UsbProtocolClient>(incoming());
  if (usb.is_error()) {
    fdf::error("Failed to connect function {}", usb);
    return usb.take_error();
  }
  usb_client_ = *usb;

  // Find our endpoints.
  std::optional<usb::InterfaceList> usb_interface_list;
  zx_status_t status = usb::InterfaceList::Create(usb_client_, true, &usb_interface_list);
  if (status != ZX_OK) {
    return zx::error(status);
  }

  for (auto& interface : *usb_interface_list) {
    for (auto ep_itr : interface.GetEndpointList()) {
      if (usb_ep_direction(ep_itr.descriptor()) == fdescriptor::EndpointDirection::kOut) {
        if (usb_ep_type(ep_itr.descriptor()) == fdescriptor::EndpointType::kBulk) {
          bulk_out_addr_ = ep_itr.descriptor()->b_endpoint_address;
        }
      }
      if (usb_ep_direction(ep_itr.descriptor()) == fdescriptor::EndpointDirection::kIn) {
        if (usb_ep_type(ep_itr.descriptor()) == fdescriptor::EndpointType::kBulk) {
          bulk_in_addr_ = ep_itr.descriptor()->b_endpoint_address;
        }
      }
    }
  }
  if (!bulk_out_addr_) {
    fdf::error("could not find bulk out endpoint");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  if (!bulk_in_addr_) {
    fdf::error("could not find bulk in endpoint");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  zx::result child = AddOwnedChild(kName);
  if (child.is_error()) {
    fdf::error("Failed to add child {}", child);
    return child.take_error();
  }
  child_ = std::move(*child);

  auto serve_result = outgoing()->AddService<fuchsia_hardware_usb_virtualbustest::BusTestService>(
      fuchsia_hardware_usb_virtualbustest::BusTestService::InstanceHandler({
          .device = bindings_.CreateHandler(this, dispatcher(), fidl::kIgnoreBindingClosure),
      }));
  if (serve_result.is_error()) {
    fdf::error("Failed to add Device service {}", serve_result);
    return serve_result.take_error();
  }

  return zx::ok();
}

}  // namespace virtualbus
