// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-bus/tests/common.h"

#include <algorithm>
#include <memory>
#include <vector>

#include <usb/descriptors.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_bus {

const char16_t* kStringDescriptors[][2] = {{u"Fuchsia", u"Fucsia"}, {u"Device", u"Dispositivo"}};

FakeHci::FakeHci(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {
  proto_.ops = &usb_hci_protocol_ops_;
  proto_.ctx = this;
}

FakeHci::~FakeHci() { pending_requests_.CompleteAll(ZX_ERR_CANCELED, 0); }

zx_status_t FakeHci::UsbHciResetEndpoint(uint32_t device_id, uint8_t ep_address) {
  if (device_id == kDeviceId) {
    reset_endpoint_.store(ep_address);
  }
  reset_endpoint_count_.fetch_add(1);
  if (auto hook = reset_endpoint_hook_.Load()) {
    return (*hook)(device_id, ep_address);
  }
  return ZX_OK;
}

zx_status_t FakeHci::UsbHciResetDevice(uint32_t hub_address, uint32_t device_id) {
  if (device_id == kDeviceId) {
    device_reset_.store(true);
  }
  return ZX_OK;
}

zx_status_t FakeHci::UsbHciCancelAll(uint32_t device_id, uint8_t ep_address) {
  {
    fbl::AutoLock lock(&cancel_all_lock_);
    last_cancel_all_ = {device_id, ep_address};
  }
  cancel_all_count_.fetch_add(1);
  if (auto hook = cancel_all_hook_.Load()) {
    return (*hook)(device_id, ep_address);
  }
  if (zx_status_t status = cancel_all_status_.load(); status != ZX_OK) {
    return status;
  }
  auto requests = pending_requests();
  for (auto req = requests.pop(); req; req = requests.pop()) {
    if (req->request()->header.device_id == device_id &&
        req->request()->header.ep_address == ep_address) {
      req->Complete(ZX_ERR_CANCELED, 0);
    } else {
      pending_requests_.push(*std::move(req));
    }
  }
  return ZX_OK;
}

void FakeHci::UsbHciRequestQueue(usb_request_t* usb_request_,
                                 const usb_request_complete_callback_t* complete_cb_) {
  request_queue_count_.fetch_add(1);
  usb::BorrowedRequest<void> request(usb_request_, *complete_cb_, sizeof(usb_request_t));
  zx_status_t err = error_state_.load();
  if (err != ZX_OK) {
    request.Complete(err, 0);
    return;
  }
  if (should_return_empty_.load()) {
    request.Complete(ZX_OK, 0);
    return;
  }
  if ((request.request()->header.ep_address == 0) && !custom_control_.load()) {
    if (request.request()->setup.bm_request_type == kStandardDeviceIn &&
        request.request()->setup.b_request == fdescriptor::StandardRequest::kGetDescriptor) {
      auto type = usb_descriptor_type_from_w_value(request.request()->setup.w_value);
      uint8_t index = usb_descriptor_index_from_w_value(request.request()->setup.w_value);
      switch (type) {
        case fdescriptor::DescriptorType::kDevice: {
          usb_device_descriptor_t* descriptor;
          request.Mmap(reinterpret_cast<void**>(&descriptor));
          descriptor->b_length = sizeof(*descriptor);
          descriptor->b_descriptor_type =
              static_cast<uint8_t>(fdescriptor::DescriptorType::kDevice);
          descriptor->b_num_configurations = 2;
          descriptor->id_vendor = kVendorId;
          descriptor->id_product = kProductId;
          descriptor->b_device_class = kDeviceClass;
          descriptor->b_device_sub_class = kDeviceSubclass;
          descriptor->b_device_protocol = kDeviceProtocol;
          request.Complete(ZX_OK, sizeof(*descriptor));
        }
          return;
        case fdescriptor::DescriptorType::kConfiguration: {
          if (include_endpoints_in_config_.load()) {
            // Full USB Configuration descriptor bundle (USB 2.0 §9.4.3 & §9.6.3).
            // A USB configuration response concatenates the Configuration descriptor
            // followed by all Interface and Endpoint descriptors.
            //
            // This mock configuration defines:
            // - Interface 0, Alt-Setting 0:
            //     EP 0x81 (IN):  Interrupt, max packet size = 64 bytes, interval = 5ms
            //     EP 0x01 (OUT): Interrupt, max packet size = 64 bytes, interval = 5ms
            // - Interface 0, Alt-Setting 1:
            //     EP 0x81 (IN):  Bulk, max packet size = 512 bytes (0x0200), interval = 0
            //     EP 0x01 (OUT): Bulk, max packet size = 512 bytes (0x0200), interval = 0
            //
            // This allows testing dynamic endpoint reconfiguration when switching
            // alternate settings via SetInterface.
            static const uint8_t kFullConfigDesc[55] = {
                // --- Configuration Descriptor (9 bytes) ---
                9,  // bLength
                2,  // bDescriptorType (Configuration = 2)
                55,
                0,     // wTotalLength (55 bytes total, little-endian)
                1,     // bNumInterfaces (1 interface)
                1,     // bConfigurationValue (overridden with index + 1 below)
                0,     // iConfiguration (no string index)
                0x80,  // bmAttributes (Bus-powered, bit 7 reserved = 1)
                50,    // bMaxPower (50 * 2mA = 100mA)

                // --- Interface 0, Alternate Setting 0 (9 bytes) ---
                9,     // bLength
                4,     // bDescriptorType (Interface = 4)
                0,     // bInterfaceNumber (0)
                0,     // bAlternateSetting (0)
                2,     // bNumEndpoints (2 endpoints)
                0xff,  // bInterfaceClass (Vendor specific)
                0,     // bInterfaceSubClass
                0,     // bInterfaceProtocol
                0,     // iInterface (no string index)

                // Endpoint 1 IN (Interrupt, 64-byte max packet) (7 bytes)
                7,     // bLength
                5,     // bDescriptorType (Endpoint = 5)
                0x81,  // bEndpointAddress (EP 1, IN: 0x80 | 1)
                3,     // bmAttributes (Interrupt = 3)
                64,
                0,  // wMaxPacketSize (64 bytes, little-endian)
                5,  // bInterval (5ms)

                // Endpoint 1 OUT (Interrupt, 64-byte max packet) (7 bytes)
                7,     // bLength
                5,     // bDescriptorType (Endpoint = 5)
                0x01,  // bEndpointAddress (EP 1, OUT: 0x00 | 1)
                3,     // bmAttributes (Interrupt = 3)
                64,
                0,  // wMaxPacketSize (64 bytes, little-endian)
                5,  // bInterval (5ms)

                // --- Interface 0, Alternate Setting 1 (9 bytes) ---
                9,     // bLength
                4,     // bDescriptorType (Interface = 4)
                0,     // bInterfaceNumber (0)
                1,     // bAlternateSetting (1)
                2,     // bNumEndpoints (2 endpoints)
                0xff,  // bInterfaceClass (Vendor specific)
                0,     // bInterfaceSubClass
                0,     // bInterfaceProtocol
                0,     // iInterface (no string index)

                // Endpoint 1 IN (Bulk, 512-byte max packet) (7 bytes)
                7,     // bLength
                5,     // bDescriptorType (Endpoint = 5)
                0x81,  // bEndpointAddress (EP 1, IN: 0x80 | 1)
                2,     // bmAttributes (Bulk = 2)
                0x00,
                0x02,  // wMaxPacketSize (512 bytes = 0x0200, little-endian)
                0,     // bInterval (ignored for bulk)

                // Endpoint 1 OUT (Bulk, 512-byte max packet) (7 bytes)
                7,     // bLength
                5,     // bDescriptorType (Endpoint = 5)
                0x01,  // bEndpointAddress (EP 1, OUT: 0x00 | 1)
                2,     // bmAttributes (Bulk = 2)
                0x00,
                0x02,  // wMaxPacketSize (512 bytes = 0x0200, little-endian)
                0,     // bInterval (ignored for bulk)
            };
            void* mapped;
            request.Mmap(&mapped);
            size_t copy_len =
                std::min<size_t>(request.request()->header.length, sizeof(kFullConfigDesc));
            memcpy(mapped, kFullConfigDesc, copy_len);
            auto* descriptor = static_cast<usb_configuration_descriptor_t*>(mapped);
            descriptor->b_configuration_value = static_cast<uint8_t>(index + 1);
            request.Complete(ZX_OK, copy_len);
            return;
          }
          usb_configuration_descriptor_t* descriptor;
          request.Mmap(reinterpret_cast<void**>(&descriptor));
          descriptor->b_length = sizeof(*descriptor);
          descriptor->b_descriptor_type =
              static_cast<uint8_t>(fdescriptor::DescriptorType::kConfiguration);
          descriptor->w_total_length = sizeof(*descriptor);
          descriptor->b_configuration_value = static_cast<uint8_t>(index + 1);
          request.Complete(ZX_OK, sizeof(*descriptor));
        }
          return;
        case fdescriptor::DescriptorType::kString: {
          if (index == 0) {
            // Fetch language table
            usb_langid_desc_t* languages;
            request.Mmap(reinterpret_cast<void**>(&languages));
            languages->b_length = 2 + (2 * 2);
            languages->w_lang_ids[0] = MakeConstant<uint16_t, 2>("EN");
            languages->w_lang_ids[1] = MakeConstant<uint16_t, 2>("ES");
            request.Complete(ZX_OK, languages->b_length);
            return;
          }
          index--;
          uint16_t lang = request.request()->setup.w_index;
          switch (lang) {
            case MakeConstant<uint16_t, 2>("EN"):
              lang = 0;
              break;
            case MakeConstant<uint16_t, 2>("ES"):
              lang = 1;
              break;
          }
          if ((index < 2) && (lang < 2)) {
            usb_string_desc_t* descriptor;
            request.Mmap(reinterpret_cast<void**>(&descriptor));
            descriptor->b_length = static_cast<uint8_t>(
                2 + (2 * std::char_traits<char16_t>::length(kStringDescriptors[index][lang])));
            memcpy(descriptor->code_points, kStringDescriptors[index][lang],
                   descriptor->b_length - 2);
            request.Complete(ZX_OK, descriptor->b_length);
            return;
          }
          break;
        }
        default:
          break;
      }
    }
    if ((request.request()->setup.bm_request_type == kStandardDeviceOut) &&
        (request.request()->setup.b_request ==
         fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration))) {
      selected_configuration_.store(static_cast<uint8_t>(request.request()->setup.w_value));
      request.Complete(ZX_OK, 0);
      return;
    }
    request.Complete(ZX_ERR_INVALID_ARGS, 0);
    return;
  }
  pending_requests_.push(std::move(request));
  pending_enqueued_count_.fetch_add(1, std::memory_order_release);
  sync_completion_signal(&request_queued_completion_);
}

zx_status_t FakeHci::UsbHciEnableEndpoint(uint32_t device_id,
                                          const usb_endpoint_descriptor_t* ep_desc,
                                          const usb_ss_ep_comp_descriptor_t* ss_com_desc,
                                          bool enable) {
  if (auto hook = enable_endpoint_hook_.Load()) {
    return (*hook)(device_id, ep_desc, ss_com_desc, enable);
  }
  return ZX_ERR_BAD_STATE;
}

void FakeHci::SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) {
  if (zx_status_t status = set_interface_status_.load(); status != ZX_OK) {
    completer.Reply(zx::error(status));
    return;
  }
  class EventHandler
      : public fidl::WireAsyncEventHandler<fuchsia_hardware_usb_hci::UsbHciInterface> {
   public:
    EventHandler(std::shared_ptr<libsync::Completion> closed,
                 std::shared_ptr<std::atomic<zx_status_t>> status)
        : closed_(std::move(closed)), status_(std::move(status)) {}

    void on_fidl_error(fidl::UnbindInfo info) override {
      status_->store(info.status(), std::memory_order_release);
      closed_->Signal();
    }

   private:
    std::shared_ptr<libsync::Completion> closed_;
    std::shared_ptr<std::atomic<zx_status_t>> status_;
  };
  hci_interface_closed_ = std::make_shared<libsync::Completion>();
  hci_interface_close_status_ = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
  hci_interface_client_ = fidl::WireSharedClient<fuchsia_hardware_usb_hci::UsbHciInterface>(
      std::move(request.interface()), dispatcher_,
      std::make_unique<EventHandler>(hci_interface_closed_, hci_interface_close_status_));
  completer.Reply(zx::ok());
}

void FakeHci::ConnectToEndpoint(ConnectToEndpointRequest& request,
                                ConnectToEndpointCompleter::Sync& completer) {
  connect_to_endpoint_count_.fetch_add(1);
  if (auto hook = connect_to_endpoint_hook_.Load()) {
    zx_status_t status = (*hook)(request.device_id(), request.ep_addr());
    if (status != ZX_OK) {
      completer.Reply(zx::error(status));
      return;
    }
  }
  completer.Reply(zx::ok());
}

void FakeHci::GetMaxDeviceCount(GetMaxDeviceCountCompleter::Sync& completer) {
  completer.Reply(UsbHciGetMaxDeviceCount());
}

void FakeHci::EnableEndpoint(EnableEndpointRequest& request,
                             EnableEndpointCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

void FakeHci::GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) {
  completer.Reply(UsbHciGetCurrentFrame());
}

void FakeHci::ConfigureHub(ConfigureHubRequest& request, ConfigureHubCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

void FakeHci::HubDeviceAdded(HubDeviceAddedRequest& request,
                             HubDeviceAddedCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

void FakeHci::HubDeviceRemoved(HubDeviceRemovedRequest& request,
                               HubDeviceRemovedCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

void FakeHci::HubDeviceReset(HubDeviceResetRequest& request,
                             HubDeviceResetCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

void FakeHci::ResetEndpoint(ResetEndpointRequest& request,
                            ResetEndpointCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

void FakeHci::ResetDevice(ResetDeviceRequest& request, ResetDeviceCompleter::Sync& completer) {
  completer.Reply(zx::ok());
}

void FakeHci::GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                                 GetMaxTransferSizeCompleter::Sync& completer) {
  completer.Reply(zx::ok(UsbHciGetMaxTransferSize(request.device_id(), request.ep_address())));
}

void FakeHci::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  const auto& setup = request.setup();
  const bool is_in = usb_request_is_in(setup.bm_request_type());
  const uint16_t length = setup.w_length();
  const size_t data_size = is_in ? length : std::max<size_t>(length, request.write().size());
  const size_t parent_req_size = UsbHciGetRequestSize();

  std::optional<usb::Request<void>> req;
  zx_status_t status = usb::Request<void>::Alloc(&req, data_size, 0, parent_req_size);
  if (status != ZX_OK || !req.has_value()) {
    completer.Reply(zx::error(status != ZX_OK ? status : ZX_ERR_INTERNAL));
    return;
  }

  usb_request_t* raw_req = req->request();
  raw_req->header.device_id = request.device_id();
  raw_req->header.ep_address = 0;
  raw_req->header.length = length;
  raw_req->setup.bm_request_type = setup.bm_request_type();
  raw_req->setup.b_request = setup.b_request();
  raw_req->setup.w_value = setup.w_value();
  raw_req->setup.w_index = setup.w_index();
  raw_req->setup.w_length = length;

  if (!is_in && !request.write().empty()) {
    const size_t copied = req->CopyTo(request.write().data(), request.write().size(), 0);
    if (copied != request.write().size()) {
      completer.Reply(zx::error(ZX_ERR_IO));
      return;
    }
  }

  struct ControlContext {
    ControlCompleter::Async completer;
    size_t parent_req_size;
    bool is_in;
    uint16_t length;
  };
  auto* ctx = new ControlContext{
      .completer = completer.ToAsync(),
      .parent_req_size = parent_req_size,
      .is_in = is_in,
      .length = length,
  };
  const usb_request_complete_callback_t complete_cb = {
      .callback = [](void* raw_ctx, usb_request_t* completed_req) {
        std::unique_ptr<ControlContext> ctx(static_cast<ControlContext*>(raw_ctx));
        usb::Request<void> owned_req(completed_req, ctx->parent_req_size);
        const zx_status_t req_status = owned_req.request()->response.status;
        if (req_status != ZX_OK) {
          ctx->completer.Reply(zx::error(req_status));
          return;
        }
        std::vector<uint8_t> read_data;
        if (ctx->is_in && ctx->length > 0) {
          const size_t actual = std::min<size_t>(owned_req.request()->response.actual, ctx->length);
          if (actual > 0) {
            read_data.resize(actual);
            const size_t copied = owned_req.CopyFrom(read_data.data(), actual, 0);
            if (copied != actual) {
              ctx->completer.Reply(zx::error(ZX_ERR_IO));
              return;
            }
          }
        }
        ctx->completer.Reply(fit::ok(
            fuchsia_hardware_usb_hci::UsbHciControlResponse{{.read = std::move(read_data)}}));
      },
      .ctx = ctx,
  };

  UsbHciRequestQueue(req->take(), &complete_cb);
}

void FakeHci::CancelControl(CancelControlRequest& request,
                            CancelControlCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void FakeHci::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_usb_hci::UsbHci> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {}

}  // namespace usb_bus
