// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-bus/usb-device.h"

#include <fidl/fuchsia.driver.framework/cpp/natural_types.h>
#include <fidl/fuchsia.hardware.usb.device/cpp/wire.h>
#include <fuchsia/hardware/usb/bus/c/banjo.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/fpromise/promise.h>
#include <lib/utf_conversion/utf_conversion.h>
#include <lib/zx/time.h>
#include <stdio.h>
#include <zircon/status.h>

#include <algorithm>
#include <atomic>
#include <format>
#include <string>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <fbl/alloc_checker.h>
#include <fbl/auto_lock.h>
#include <usb/usb.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_bus {

namespace {

// Delay between retry attempts during UsbDevice::Init(). By the time Init() runs, port reset has
// already completed and the HCI driver has already read the device descriptor during address
// assignment; post-attach debounce (tATTDB >= 100 ms, USB 2.0 section 7.1.7.3) and post-reset
// recovery (tRSTRCY = 10 ms, USB 2.0 section 7.1.7.5) belong to the hub/port layer prior to
// enumeration. This shorter 10 ms pause (on the scale of tRSTRCY) gives slow USB 1.x peripherals
// and High-Speed hub Transaction Translators a brief recovery window between back-to-back EP0
// control transfers when an initial request transiently STALLs or returns incomplete data.
constexpr zx::duration kInitRetryDelay = zx::msec(10);

// Initial interval, maximum backoff interval, and attempt cap when cancelling a timed-out EP0
// transfer via `hci_.CancelAll(device_id_, 0)` on `ZX_ERR_IO` (e.g. xHCI Stop Endpoint
// `ContextStateError`). Once `CancelAll(0)` returns `ZX_OK`, `CancelControlTransfer()` waits once
// for `kCancelRetryInitialInterval` before abandoning instead of re-issuing `CancelAll(0)`.
constexpr zx::duration kCancelRetryInitialInterval = zx::msec(10);
constexpr zx::duration kCancelRetryMaxInterval = zx::msec(250);
constexpr size_t kMaxCancelAttempts = 10;

uint8_t IndexToEndpointAddress(uint8_t index) {
  if (index == 0) {
    return 0;
  }
  if (index % 2 == 1) {
    return static_cast<uint8_t>(((index + 1) / 2) |
                                fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut));
  }
  return static_cast<uint8_t>((index / 2) |
                              fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn));
}

// Per USB 2.0 section 9.6.6 (Table 9-13), bEndpointAddress bits [6:4] are
// reserved and must be zero; bit 7 is ignored for control endpoints, and
// matching xhci we require EP0 to be addressed as 0x00 (0x80 is rejected).
bool IsValidEndpointAddress(uint8_t ep_address) {
  constexpr uint8_t kReservedMask = static_cast<uint8_t>(
      ~(uint32_t{fdescriptor::kEndpointDirectionMask} | fdescriptor::kEndpointNumberMask));
  const uint8_t ep_num = ep_address & fdescriptor::kEndpointNumberMask;
  return (ep_address & kReservedMask) == 0 && (ep_num != 0 || ep_address == 0);
}

static_assert(2 * fdescriptor::kEndpointNumberMask < USB_MAX_EPS,
              "Max GetEndpoint() index must fit in UsbDevice::eps_");

}  // namespace

class UsbWaiterImpl : public UsbWaiterInterface {
 public:
  zx_status_t Wait(sync_completion_t* completion, zx_duration_t duration) {
    return sync_completion_wait(completion, duration);
  }
};

// By default we create devices for the interfaces on the first configuration.
// This table allows us to specify a different configuration for certain devices
// based on their VID and PID.
//
// TODO(voydanoff) Find a better way of handling this. For example, we could query to see
// if any interfaces on the first configuration have drivers that can bind to them.
// If not, then we could try the other configurations automatically instead of having
// this hard coded list of VID/PID pairs
struct UsbConfigOverride {
  uint16_t vid;
  uint16_t pid;
  uint8_t configuration;
};

static const UsbConfigOverride config_overrides[] = {
    {0x0bda, 0x8153, 2},  // Realtek ethernet dongle has CDC interface on configuration 2
    {0x0BDA, 0x8152, 2},
    {0x13b1, 0x0041, 2},  // Linksys USB3GIGV1 ethernet dongle has CDC interface on configuration 2
    {0, 0, 0},
};

// Requests from our client are completed on |callback_dispatcher_|. We do this on a separate
// dispatcher because it is unsafe to call out on our own completion callback, which is called on
// the main thread of the USB HCI driver.
void UsbDevice::CompleteQueuedRequests() {
  TRACE_DURATION("usb-bus", "UsbDevice::ProcessCallbacks", "device_id", device_id_);
  UnownedRequestQueue temp_queue;
  {
    fbl::AutoLock lock(&callback_lock_);
    // Copy completed requests to a temp list so we can process them outside of our lock.
    temp_queue = std::move(completed_reqs_);
    callback_queue_depth_.store(0, std::memory_order_relaxed);
  }

  // Call completion callbacks outside of the lock.
  for (auto req = temp_queue.pop(); req; req = temp_queue.pop()) {
    if (req->operation()->reset) {
      req->Complete(UsbResetEndpoint(req->operation()->reset_address), 0,
                    req->private_storage()->silent_completions_count);
      continue;
    }
    const auto& response = req->request()->response;
    req->Complete(response.status, response.actual,
                  req->private_storage()->silent_completions_count);
  }
}

zx_status_t UsbDevice::StartCallbackDispatcher() {
  // TODO(voydanoff) Once we have a way of knowing when a driver has bound to us, move the
  // dispatcher creation there so we don't have to create one unless we know we will need it.
  //
  // Client completion callbacks may block, so allow sync calls.
  zx::result dispatcher = fdf::SynchronizedDispatcher::Create(
      fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "usb-device-callback",
      [this](fdf_dispatcher_t*) { sync_completion_signal(&callback_dispatcher_shutdown_); });
  if (dispatcher.is_error()) {
    fdf::error("Failed to create callback dispatcher: {}", dispatcher);
    return dispatcher.status_value();
  }
  callback_dispatcher_ = std::move(*dispatcher);
  return ZX_OK;
}

void UsbDevice::StopCallbackDispatcher() {
  if (callback_dispatcher_.get() == nullptr) {
    return;
  }

  {
    fbl::AutoLock lock(&callback_lock_);
    callback_stopped_ = true;
  }

  callback_dispatcher_.ShutdownAsync();
  sync_completion_wait(&callback_dispatcher_shutdown_, ZX_TIME_INFINITE);
  callback_dispatcher_.reset();

  // Complete any requests whose drain task was cancelled by the shutdown.
  CompleteQueuedRequests();

  for (uint8_t i = 0; i < USB_MAX_EPS; i++) {
    bool has_pending;
    {
      fbl::AutoLock lock(&eps_[i].lock);
      has_pending = eps_[i].pending_reqs.size() > 0;
    }
    if (i == 0 && (has_abandoned_control_.exchange(false, std::memory_order_acq_rel) ||
                   active_direct_ep0_reqs_.load(std::memory_order_acquire) > 0)) {
      has_pending = true;
    }

    // Avoid holding lock here.
    if (has_pending) {
      const uint8_t ep_addr = IndexToEndpointAddress(i);
      const zx_status_t status =
          ep_addr == 0 ? CancelEp0InHci() : hci_.CancelAll(device_id_, ep_addr);
      if (status != ZX_OK) {
        if (status == ZX_ERR_IO_NOT_PRESENT) {
          fdf::debug("CancelAll(device_id={}, ep={:#x}) during stop returned {}", device_id_,
                     ep_addr, zx_status_get_string(status));
        } else {
          fdf::warn("CancelAll(device_id={}, ep={:#x}) during stop failed: {}", device_id_, ep_addr,
                    zx_status_get_string(status));
        }
      }
    }
  }

  // Shut down |hci_dispatcher_| after cancelling EP0 so no in-flight FIDL Control callbacks can
  // race with |pending_reqs.Release()| below.
  StopHciDispatcher();

  // CancelAll may have failed, leaving requests whose completion callbacks never ran. Drain and
  // discard any remaining requests on each endpoint.
  for (auto& ep : eps_) {
    fbl::AutoLock lock(&ep.lock);
    ep.pending_reqs.Release();
  }
}

void UsbDevice::StopHciDispatcher() {
  if (hci_dispatcher_.get() == nullptr) {
    return;
  }
  hci_dispatcher_.ShutdownAsync();
  sync_completion_wait(&hci_dispatcher_shutdown_, ZX_TIME_INFINITE);
  hci_dispatcher_.reset();
}

zx_status_t UsbDevice::DrainHciDispatcher() {
  if (hci_dispatcher_.get() == nullptr) {
    return ZX_ERR_BAD_STATE;
  }
  if (fdf::Dispatcher::GetCurrent()->get() == hci_dispatcher_.get()) {
    return ZX_OK;
  }
  sync_completion_t done;
  auto drain = [this](auto& self, fit::deferred_callback signal) -> void {
    if (hci_event_handler_.HasUnreadMessages()) {
      // Wait for the FIDL ChannelWaiter on |hci_dispatcher_| to read and dispatch all cancelled
      // UsbHci.Control replies already queued in the channel before releasing the barrier.
      if (async::PostTask(hci_dispatcher_.async_dispatcher(),
                          [self, signal = std::move(signal)]() mutable {
                            self(self, std::move(signal));
                          }) == ZX_OK) {
        return;
      }
    }
    // |signal| runs on scope exit (or if PostTask fails / is cancelled by dispatcher shutdown).
  };
  zx_status_t status = async::PostTask(hci_dispatcher_.async_dispatcher(),
                                       [drain, signal = fit::defer_callback([&done]() {
                                                 sync_completion_signal(&done);
                                               })]() mutable { drain(drain, std::move(signal)); });
  if (status != ZX_OK) {
    return status;
  }
  sync_completion_wait(&done, ZX_TIME_INFINITE);
  return ZX_OK;
}

UsbDevice::Endpoint* UsbDevice::GetEndpoint(uint8_t ep_address) {
  if (!IsValidEndpointAddress(ep_address)) {
    return nullptr;
  }
  uint8_t index = 0;
  if (ep_address > 0) {
    index = static_cast<uint8_t>(2 * (ep_address & fdescriptor::kEndpointNumberMask));
    if ((ep_address & fdescriptor::kEndpointDirectionMask) ==
        fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut)) {
      index--;
    }
  }
  return &eps_[index];
}

bool UsbDevice::UpdateEndpoint(Endpoint* ep, usb_request_t* completed_req) {
  fbl::AutoLock lock(&ep->lock);

  auto unowned = UnownedRequest(completed_req, parent_req_size_, /* allow_destruct */ false);

  std::optional<size_t> completed_req_idx = ep->pending_reqs.find(&unowned);
  if (!completed_req_idx.has_value()) {
    fdf::error("could not find completed req {} in pending list of endpoint: {:#x}",
               static_cast<void*>(unowned.request()), completed_req->header.ep_address);
    // This should never happen, but we should probably still do a callback.
    return true;
  }

  auto* storage = unowned.private_storage();
  storage->ready_for_client = true;

  auto opt_prev = ep->pending_reqs.prev(&unowned);
  // If all requests in the pending list prior to this one are ready for a callback,
  // then this request has completed in order. Since we do an immediate callback
  // for out of order requests, we just have to check the request before this one.
  bool completed_in_order = !opt_prev.has_value() || opt_prev->private_storage()->ready_for_client;

  if (!storage->require_callback && completed_in_order && completed_req->response.status == ZX_OK) {
    // Skipping unwanted callback since the request completed successfully and in order.
    // Don't remove the request from the list until we do the next callback.
    return false;
  }

  if (completed_in_order) {
    // Remove all requests up to the current request from the pending list.
    auto opt_req = ep->pending_reqs.begin();
    while (opt_req) {
      auto req = *std::move(opt_req);
      auto opt_next = ep->pending_reqs.next(&req);

      ZX_DEBUG_ASSERT(req.private_storage()->ready_for_client);

      ep->pending_reqs.erase(&req);
      if (req.request() == completed_req) {
        break;
      }
      opt_req = std::move(opt_next);
    }
  } else {
    // The request completed out of order. Only remove the single request.
    ep->pending_reqs.erase(&unowned);
    // If this request was supposed to do a callback, make sure the previous request
    // will do a callback.
    ZX_DEBUG_ASSERT(opt_prev.has_value());  // Must be populated if we completed out of order.
    if (unowned.private_storage()->require_callback) {
      opt_prev->private_storage()->require_callback = true;
    }
  }
  unowned.private_storage()->silent_completions_count =
      completed_in_order ? completed_req_idx.value() : 0;
  return true;
}

// usb request completion for the requests passed down to the HCI driver
void UsbDevice::RequestComplete(usb_request_t* req) {
  if (req->reset) {
    QueueCallback(req);
    return;
  }
  auto* ep = GetEndpoint(req->header.ep_address);
  if (!ep) {
    fdf::error("could not find endpoint with address {:#x}", req->header.ep_address);
    // This should never happen, but we should probably still do a callback.
    QueueCallback(req);
    return;
  }

  bool do_callback = UpdateEndpoint(ep, req);
  if (do_callback) {
    QueueCallback(req);
  }
}

void UsbDevice::QueueCallback(usb_request_t* req) {
  fbl::AutoLock lock(&callback_lock_);
  if (callback_stopped_) {
    return;
  }

  // move original request to completed_reqs list so it can be completed on the
  // callback_dispatcher
  completed_reqs_.push(UnownedRequest(req, parent_req_size_));
  const size_t depth = callback_queue_depth_.load(std::memory_order_relaxed) + 1;
  callback_queue_depth_.store(depth, std::memory_order_relaxed);
  if (depth > max_callback_queue_depth_) {
    max_callback_queue_depth_ = depth;
    if (inspect_node_) {
      max_callback_queue_depth_property_.Set(max_callback_queue_depth_);
    }
  }
  if (callback_task_pending_) {
    return;
  }
  callback_task_pending_ = true;
  zx_status_t status = async::PostTask(callback_dispatcher_.async_dispatcher(), [this]() {
    {
      fbl::AutoLock lock(&callback_lock_);
      callback_task_pending_ = false;
    }
    CompleteQueuedRequests();
  });
  if (status != ZX_OK) {
    callback_task_pending_ = false;
    // The dispatcher is shutting down. StopCallbackDispatcher() completes the queued requests.
    fdf::warn("Failed to post callback task: {}", zx_status_get_string(status));
  }
}

void UsbDevice::SetHubInterface(const usb_hub_interface_protocol_t* hub_intf) {
  if (hub_intf) {
    hub_intf_ = hub_intf;
  } else {
    hub_intf_.clear();
  }
}

const usb_configuration_descriptor_t* UsbDevice::GetConfigDesc(uint8_t config) {
  for (auto& desc_array : config_descs_) {
    auto* desc = reinterpret_cast<usb_configuration_descriptor_t*>(desc_array.data());
    if (desc->b_configuration_value == config) {
      return desc;
    }
  }
  return nullptr;
}

zx_status_t UsbDevice::UsbBusConfigureHub(usb_speed_t speed, const usb_hub_descriptor_t* desc,
                                          bool multi_tt) {
  return hci_.ConfigureHub(device_id_, speed, desc, multi_tt);
}

zx_status_t UsbDevice::UsbBusDeviceAdded(uint32_t port, usb_speed_t speed) {
  return hci_.HubDeviceAdded(device_id_, port, speed);
}

zx_status_t UsbDevice::UsbBusDeviceRemoved(uint32_t port) {
  return hci_.HubDeviceRemoved(device_id_, port);
}

zx_status_t UsbDevice::UsbBusSetHubInterface(const usb_hub_interface_protocol_t* hub) {
  SetHubInterface(hub);
  return ZX_OK;
}

UsbDevice::~UsbDevice() {
  if (controller_.is_valid() && !node_removed_) {
    fidl::OneWayStatus result = fidl::WireCall(controller_)->Remove();
    if (!result.ok()) {
      fdf::debug("Failed to remove node {}: {}", name_, result.FormatDescription());
    }
  }
  StopServing();
  StopCallbackDispatcher();
  StopHciDispatcher();
}

void UsbDevice::StopServing() {
  compat_server_.reset();
  if (outgoing_ != nullptr) {
    if (zx::result result = outgoing_->RemoveService<fuchsia_hardware_usb::UsbService>(name_);
        result.is_error()) {
      fdf::warn("Failed to remove UsbService instance {}: {}", name_, result);
    }
    outgoing_.reset();
  }
}

void UsbDevice::ServeDevfs(fidl::ServerEnd<fuchsia_hardware_usb_device::Device> server) {
  device_bindings_.AddBinding(dispatcher_, std::move(server), this, fidl::kIgnoreBindingClosure);
}

zx_status_t UsbDevice::AddChild(fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
                                const std::shared_ptr<fdf::OutgoingDirectory>& outgoing,
                                RemovedCallback on_removed) {
  if (controller_.is_valid()) {
    return ZX_ERR_ALREADY_BOUND;
  }

  char name[16];
  snprintf(name, sizeof(name), "%03d", device_id_);
  name_ = name;

  // Serve the Banjo protocols that DFv1 returned from DdkGetProtocol(). Child drivers bind to us as
  // ZX_PROTOCOL_USB_DEVICE, which also exposes the USB protocol.
  compat::DeviceServer::BanjoConfig banjo_config{.default_proto_id = ZX_PROTOCOL_USB_DEVICE};
  banjo_config.callbacks[ZX_PROTOCOL_USB_DEVICE] = usb_banjo_server_.callback();
  banjo_config.callbacks[ZX_PROTOCOL_USB] = usb_banjo_server_.callback();
  banjo_config.callbacks[ZX_PROTOCOL_USB_BUS] = usb_bus_banjo_server_.callback();
  compat_server_.emplace();
  compat_server_->Initialize(name_, std::nullopt, std::move(banjo_config));
  if (zx_status_t status = compat_server_->Serve(dispatcher_, outgoing.get()); status != ZX_OK) {
    fdf::error("Failed to serve compat device server: {}", zx_status_get_string(status));
    return status;
  }

  zx::result result = outgoing->AddService<fuchsia_hardware_usb::UsbService>(
      fuchsia_hardware_usb::UsbService::InstanceHandler({
          .device = usb_server_.CreateHandler(dispatcher_),
      }),
      name_);
  if (result.is_error()) {
    fdf::error("Failed to add service: {}", result);
    return result.status_value();
  }
  outgoing_ = outgoing;

  zx::result connector = devfs_connector_.Bind(dispatcher_);
  if (connector.is_error()) {
    fdf::error("Failed to bind devfs connector: {}", connector);
    return connector.status_value();
  }

  std::vector offers = compat_server_->CreateOffers2();
  offers.push_back(fdf::MakeOffer2<fuchsia_hardware_usb::UsbService>(name_));

  std::vector properties = {
      fdf::MakeProperty2(bind_fuchsia::PROTOCOL, bind_fuchsia_usb::BIND_PROTOCOL_DEVICE),
      fdf::MakeProperty2(bind_fuchsia_usb::VID, static_cast<uint32_t>(device_desc_.id_vendor)),
      fdf::MakeProperty2(bind_fuchsia_usb::PID, static_cast<uint32_t>(device_desc_.id_product)),
      fdf::MakeProperty2(bind_fuchsia_usb::CLASS,
                         static_cast<uint32_t>(device_desc_.b_device_class)),
      fdf::MakeProperty2(bind_fuchsia_usb::SUBCLASS,
                         static_cast<uint32_t>(device_desc_.b_device_sub_class)),
      fdf::MakeProperty2(bind_fuchsia_usb::PROTOCOL,
                         static_cast<uint32_t>(device_desc_.b_device_protocol)),
  };

  fuchsia_driver_framework::NodeAddArgs args{{
      .name = name_,
      .devfs_args = fuchsia_driver_framework::DevfsAddArgs{{
          .connector = std::move(*connector),
          .class_name = "usb-device",
      }},
      .offers2 = std::move(offers),
      .bus_info = fuchsia_driver_framework::BusInfo{{
          .bus = fuchsia_driver_framework::BusType::kUsb,
          .address = fuchsia_driver_framework::DeviceAddress::WithIntValue(
              static_cast<uint8_t>(device_id_)),
          .address_stability =
              fuchsia_driver_framework::DeviceAddressStability::kUnstableBetweenBoot,
      }},
      .properties2 = std::move(properties),
  }};

  auto [controller_client_end, controller_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  fidl::Result add_child_result =
      fidl::Call(parent)->AddChild({std::move(args), std::move(controller_server_end), {}});
  if (add_child_result.is_error()) {
    fdf::error("Failed to add child {}: {}", name_,
               add_child_result.error_value().FormatDescription());
    return add_child_result.error_value().is_framework_error()
               ? add_child_result.error_value().framework_error().status()
               : ZX_ERR_INTERNAL;
  }

  controller_ = std::move(controller_client_end);
  on_removed_ = std::move(on_removed);
  controller_wait_.set_object(controller_.channel().get());
  controller_wait_.set_trigger(ZX_CHANNEL_PEER_CLOSED);
  if (zx_status_t status = controller_wait_.Begin(dispatcher_); status != ZX_OK) {
    fdf::error("Failed to wait on node controller for {}: {}", name_, zx_status_get_string(status));
    // The destructor removes the node, since |controller_| is valid.
    return status;
  }
  return ZX_OK;
}

void UsbDevice::AsyncRemove() {
  if (!controller_.is_valid() || node_removed_) {
    return;
  }
  fidl::OneWayStatus result = fidl::WireCall(controller_)->Remove();
  if (!result.ok()) {
    fdf::warn("Failed to remove node {}: {}", name_, result.FormatDescription());
  }
}

void UsbDevice::OnControllerClosed(async_dispatcher_t* dispatcher, async::WaitBase* wait,
                                   zx_status_t status, const zx_packet_signal_t* signal) {
  if (status != ZX_OK) {
    // The wait was cancelled, e.g. because the dispatcher is shutting down.
    return;
  }
  node_removed_ = true;
  // Stop serving now so that a replacement device with the same name can be published from
  // |on_removed_|.
  StopServing();
  // This may destroy |this|, so it must be the last thing done here. That is safe from within
  // OnControllerClosed() because |controller_wait_| is no longer pending when its handler runs.
  RemovedCallback on_removed = std::move(on_removed_);
  if (on_removed) {
    on_removed(this);
  }
}

// Completion state of one EP0 transfer, shared with the async FIDL UsbHci::Control callback so
// `Control()` can abandon an unreturned transfer without leaving the callback pointing into its
// stack frame.
struct UsbDevice::ControlCompletion : public fbl::RefCounted<ControlCompletion> {
  enum class State : uint8_t {
    kPending,
    // The HCI has returned the response.
    kCompleted,
    // `Control()` stopped waiting; the callback ignores the result if it ever runs.
    kAbandoned,
  };

  // Moves a pending transfer to `kAbandoned`; returns true if this call performed the transition.
  bool TryAbandon() {
    State expected = State::kPending;
    return state.compare_exchange_strong(expected, State::kAbandoned, std::memory_order_acq_rel,
                                         std::memory_order_acquire);
  }

  // Signaled when the FIDL callback transitions `state` to `kCompleted`.
  sync_completion_t completion;
  std::atomic<State> state = State::kPending;
  zx_status_t status = ZX_ERR_INTERNAL;
  std::vector<uint8_t> read_data;
};

zx_status_t UsbDevice::CancelEp0InHci() {
  fbl::AutoLock cancel_op_lock(&ep0_cancel_lock_);
  return hci_.CancelAll(device_id_, 0);
}

zx_status_t UsbDevice::CancelControlTransfer(ControlCompletion& control) {
  zx_status_t last_cancel_status = ZX_ERR_CANCELED;
  zx::duration retry_interval = kCancelRetryInitialInterval;
  zx_status_t last_warn_status = ZX_OK;
  size_t attempts = 0;
  for (; attempts < kMaxCancelAttempts; ++attempts) {
    std::optional<zx_status_t> status;
    {
      fbl::AutoLock cancel_op_lock(&ep0_cancel_lock_);
      if (control.state.load(std::memory_order_acquire) == ControlCompletion::State::kPending) {
        status = hci_.CancelAll(device_id_, 0);
      }
    }
    if (!status.has_value()) {
      break;
    }
    last_cancel_status = *status;
    if (*status == ZX_OK) {
      // The HCI accepted the cancel; give an asynchronous completion one brief window to arrive
      // before abandoning, rather than re-issuing `CancelAll(0)` onto unrelated transfers.
      // `control.TryAbandon()` below atomically determines whether completion won the race.
      [[maybe_unused]] const zx_status_t drain_status =
          waiter_->Wait(&control.completion, kCancelRetryInitialInterval.get());
      ++attempts;
      break;
    }
    if (*status != ZX_ERR_IO_NOT_PRESENT && *status != last_warn_status) {
      last_warn_status = *status;
      fdf::warn("CancelAll(device_id={}, ep=0) during timeout recovery failed: {}", device_id_,
                zx_status_get_string(*status));
    }
    if (*status != ZX_ERR_IO) {
      break;
    }
    if (waiter_->Wait(&control.completion, retry_interval.get()) != ZX_ERR_TIMED_OUT) {
      break;
    }
    retry_interval = std::min(retry_interval * 2, kCancelRetryMaxInterval);
  }
  if (control.TryAbandon() && (last_cancel_status == ZX_OK || attempts == kMaxCancelAttempts)) {
    fdf::warn(
        "EP0 transfer for device_id={} still in flight after {} cancel attempt(s) during "
        "timeout recovery (last={}); abandoning it",
        device_id_, attempts, zx_status_get_string(last_cancel_status));
  }
  return last_cancel_status;
}

zx_status_t UsbDevice::Control(uint8_t request_type, uint8_t request, uint16_t value,
                               uint16_t index, zx_duration_t timeout, const void* write_buffer,
                               size_t write_size, void* out_read_buffer, size_t read_size,
                               size_t* out_read_actual) {
  size_t length;
  bool out = usb_request_is_out(request_type);
  if (out) {
    length = write_size;
  } else {
    length = read_size;
  }
  if (length > fuchsia_hardware_usb_hci::kMaxControlRequestLen) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  if (out) {
    if (length > 0 && write_buffer == nullptr) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (length > write_size) {
      return ZX_ERR_BUFFER_TOO_SMALL;
    }
  } else {
    if (length > 0 && out_read_buffer == nullptr) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (length > read_size) {
      return ZX_ERR_BUFFER_TOO_SMALL;
    }
  }

  fdescriptor::UsbSetup setup{{
      .bm_request_type = request_type,
      .b_request = request,
      .w_value = value,
      .w_index = index,
      .w_length = static_cast<uint16_t>(length),
  }};

  std::vector<uint8_t> write_data;
  if (out && length > 0) {
    const auto* bytes = static_cast<const uint8_t*>(write_buffer);
    write_data.assign(bytes, bytes + length);
  }

  fbl::AllocChecker ac;
  auto control = fbl::MakeRefCountedChecked<ControlCompletion>(&ac);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  hci_new_
      ->Control({{
          .device_id = device_id_,
          .setup = setup,
          .write = std::move(write_data),
      }})
      .Then([control](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
        if (result.is_error()) {
          const auto& err = result.error_value();
          control->status =
              err.is_domain_error() ? err.domain_error() : err.framework_error().status();
        } else {
          control->status = ZX_OK;
          control->read_data = std::move(result->read());
        }
        ControlCompletion::State expected = ControlCompletion::State::kPending;
        if (control->state.compare_exchange_strong(expected, ControlCompletion::State::kCompleted,
                                                   std::memory_order_acq_rel,
                                                   std::memory_order_acquire)) {
          sync_completion_signal(&control->completion);
        }
      });

  auto status = waiter_->Wait(&control->completion, timeout);

  zx_status_t cancel_status = ZX_ERR_CANCELED;
  if (status == ZX_ERR_TIMED_OUT) {
    cancel_status = CancelControlTransfer(*control);
  }

  const ControlCompletion::State final_state = control->state.load(std::memory_order_acquire);
  if (final_state == ControlCompletion::State::kAbandoned) {
    has_abandoned_control_.store(true, std::memory_order_release);
    if (inspect_node_) {
      control_transfer_errors_property_.Add(1);
    }
    return cancel_status == ZX_OK ? ZX_ERR_TIMED_OUT : cancel_status;
  }
  ZX_ASSERT(final_state == ControlCompletion::State::kCompleted);

  if (status == ZX_OK) {
    status = control->status;
  } else if (status == ZX_ERR_TIMED_OUT) {
    const zx_status_t req_status = control->status;
    // Preserve hardware status when the transfer completed before `CancelAll()`
    // ran (`cancel_status` stays `ZX_ERR_CANCELED`), succeeded (`ZX_OK`, keeping
    // `current_config_index_` in sync), or STALLed (`ZX_ERR_IO_REFUSED`,
    // clearing xHCI `ring.stalled()`). Otherwise:
    // - disconnect (`ZX_ERR_IO_NOT_PRESENT`) from either side takes precedence;
    // - if `CancelAll()` succeeded (`ZX_OK`), report `ZX_ERR_TIMED_OUT` with no
    //   EP0 reset (xHCI `StopEndpoint` completes active TRBs with `ZX_ERR_IO_INVALID`);
    // - if `CancelAll()` failed and the transfer returned `ZX_ERR_CANCELED`,
    //   surface `cancel_status` (preserving non-cancel errors like
    //   `ZX_ERR_IO_INVALID` so EP0 reset runs).
    status = req_status;
    if (req_status != ZX_OK && req_status != ZX_ERR_IO_REFUSED) {
      if (req_status == ZX_ERR_IO_NOT_PRESENT || cancel_status == ZX_ERR_IO_NOT_PRESENT) {
        status = ZX_ERR_IO_NOT_PRESENT;
      } else if (cancel_status == ZX_OK) {
        status = ZX_ERR_TIMED_OUT;
      } else if (req_status == ZX_ERR_CANCELED) {
        status = cancel_status;
      }
    }
  }

  if (status == ZX_ERR_IO_REFUSED || status == ZX_ERR_IO_INVALID) {
    // See `Control()` in `usb-device.h` for status preservation vs. reset-error propagation.
    // TODO(https://fxbug.dev/489061889): Recover halted xHCI EP0 on Babble/Transaction Errors so
    // `ResetEndpoint(0)` does not skip non-STALL halts.
    const zx_status_t reset_status = UsbResetEndpoint(0);
    if (reset_status == ZX_OK || reset_status == ZX_ERR_INVALID_ARGS ||
        reset_status == ZX_ERR_NOT_SUPPORTED) {
      if (status == ZX_ERR_IO_INVALID) {
        fdf::warn("Control transfer failed with {}; endpoint 0 reset returned {}",
                  zx_status_get_string(status), zx_status_get_string(reset_status));
      } else {
        fdf::debug("Control transfer failed with {}; endpoint 0 reset returned {}",
                   zx_status_get_string(status), zx_status_get_string(reset_status));
      }
    } else {
      if (reset_status == ZX_ERR_IO_NOT_PRESENT) {
        fdf::debug(
            "Control transfer failed with {} during disconnect; endpoint 0 reset returned {}",
            zx_status_get_string(status), zx_status_get_string(reset_status));
      } else {
        fdf::error("Control transfer failed with {}; failed to reset endpoint 0: {}",
                   zx_status_get_string(status), zx_status_get_string(reset_status));
      }
      status = reset_status;
    }
  }
  if (status != ZX_OK && inspect_node_) {
    control_transfer_errors_property_.Add(1);
  }
  if (status == ZX_OK && !out) {
    const size_t actual = std::min(control->read_data.size(), length);
    if (actual > 0) {
      memcpy(out_read_buffer, control->read_data.data(), actual);
    }
    if (out_read_actual != nullptr) {
      *out_read_actual = actual;
    }
  }

  return status;
}

zx_status_t UsbDevice::UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value,
                                     uint16_t index, int64_t timeout, const uint8_t* write_buffer,
                                     size_t write_size) {
  if (!usb_request_is_out(request_type)) {
    return ZX_ERR_INVALID_ARGS;
  }
  return Control(request_type, request, value, index, timeout, write_buffer, write_size, nullptr, 0,
                 nullptr);
}

zx_status_t UsbDevice::UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value,
                                    uint16_t index, int64_t timeout, uint8_t* out_read_buffer,
                                    size_t read_size, size_t* out_read_actual) {
  if (!usb_request_is_in(request_type)) {
    return ZX_ERR_INVALID_ARGS;
  }
  return Control(request_type, request, value, index, timeout, nullptr, 0, out_read_buffer,
                 read_size, out_read_actual);
}

void UsbDevice::ControlRequestQueue(usb_request_t* req,
                                    const usb_request_complete_callback_t* complete_cb) {
  auto fail = [&](zx_status_t status) {
    if (req->direct) {
      usb_request_complete(req, status, 0, complete_cb);
      return;
    }
    UnownedRequest request(req, *complete_cb, parent_req_size_);
    *request.private_storage() = {
        .ready_for_client = false,
        .require_callback = !req->cb_on_error_only,
        .silent_completions_count = 0,
    };
    req->response.status = status;
    req->response.actual = 0;
    QueueCallback(request.take());
  };

  const usb_setup_t& banjo_setup = req->setup;
  const bool is_in = usb_request_is_in(banjo_setup.bm_request_type);
  const uint16_t length = banjo_setup.w_length;
  if (length > fuchsia_hardware_usb_hci::kMaxControlRequestLen) {
    fail(ZX_ERR_OUT_OF_RANGE);
    return;
  }
  if (length > 0 && (req->header.length < length || req->virt == 0 || req->offset > req->size ||
                     req->size - req->offset < length)) {
    fail(ZX_ERR_BUFFER_TOO_SMALL);
    return;
  }

  fdescriptor::UsbSetup setup{{
      .bm_request_type = banjo_setup.bm_request_type,
      .b_request = banjo_setup.b_request,
      .w_value = banjo_setup.w_value,
      .w_index = banjo_setup.w_index,
      .w_length = length,
  }};

  std::vector<uint8_t> write_data;
  if (!is_in && length > 0) {
    write_data.resize(length);
    const size_t copied = usb_request_copy_from(req, write_data.data(), length, 0);
    if (copied != length) {
      fail(ZX_ERR_IO);
      return;
    }
  }

  const bool direct = req->direct;
  usb_request_complete_callback_t direct_cb = {};
  usb_request_t* raw_req = req;
  if (direct) {
    direct_cb = *complete_cb;
    active_direct_ep0_reqs_.fetch_add(1, std::memory_order_acq_rel);
  } else {
    UnownedRequest request(req, *complete_cb, parent_req_size_);
    *request.private_storage() = {
        .ready_for_client = false,
        .require_callback = !req->cb_on_error_only,
        .silent_completions_count = 0,
    };

    auto* ep = GetEndpoint(0);
    {
      fbl::AutoLock lock(&ep->lock);
      ep->pending_reqs.push_back(&request);
    }
    raw_req = request.take();
  }

  auto release_direct = fit::defer([this, direct] {
    if (direct) {
      active_direct_ep0_reqs_.fetch_sub(1, std::memory_order_acq_rel);
    }
  });

  hci_new_
      ->Control({{
          .device_id = device_id_,
          .setup = setup,
          .write = std::move(write_data),
      }})
      .Then([this, raw_req, direct, direct_cb, is_in, length,
             release_direct = std::move(release_direct)](
                fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) mutable {
        zx_status_t status = ZX_OK;
        size_t actual = 0;
        if (result.is_error()) {
          const auto& err = result.error_value();
          status = err.is_domain_error() ? err.domain_error() : err.framework_error().status();
        } else if (is_in && length > 0) {
          const auto& read = result->read();
          actual = std::min<size_t>(read.size(), length);
          if (actual > 0) {
            const size_t copied = usb_request_copy_to(raw_req, read.data(), actual, 0);
            if (copied != actual) {
              status = ZX_ERR_IO;
              actual = 0;
            }
          }
        } else {
          actual = is_in ? 0 : length;
        }

        if (direct) {
          release_direct.call();
          usb_request_complete(raw_req, status, actual, &direct_cb);
          return;
        }
        raw_req->response.status = status;
        raw_req->response.actual = actual;
        RequestComplete(raw_req);
      });
}

void UsbDevice::UsbRequestQueue(usb_request_t* req,
                                const usb_request_complete_callback_t* complete_cb) {
  TRACE_DURATION("usb-bus", "UsbDevice::UsbRequestQueue", "device_id", device_id_, "ep",
                 req->header.ep_address);
  req->header.device_id = device_id_;
  if (req->reset) {
    // Save client's callback in private storage.
    UnownedRequest request(req, *complete_cb, parent_req_size_);
    *request.private_storage() = {
        .ready_for_client = false,
        .require_callback = !req->cb_on_error_only,
        .silent_completions_count = 0,
    };
    RequestComplete(request.take());
    return;
  }
  if (req->header.ep_address == 0) {
    ControlRequestQueue(req, complete_cb);
    return;
  }
  if (req->direct) {
    hci_.RequestQueue(req, complete_cb);
    return;
  }

  // Queue to HCI driver with our own completion callback so we can call client's completion
  // on our own thread, to avoid drivers from deadlocking the HCI driver's interrupt thread.
  usb_request_complete_callback_t complete = {
      .callback = [](void* ctx, usb_request_t* req) {
        static_cast<UsbDevice*>(ctx)->RequestComplete(req);
      },
      .ctx = this,
  };

  // Save client's callback in private storage.
  UnownedRequest request(req, *complete_cb, parent_req_size_);
  *request.private_storage() = {
      .ready_for_client = false,
      .require_callback = !req->cb_on_error_only,
      .silent_completions_count = 0,
  };

  auto* ep = GetEndpoint(req->header.ep_address);
  if (!ep) {
    fdf::warn("could not find endpoint with address {:#x}", req->header.ep_address);
    req->response.status = ZX_ERR_INVALID_ARGS;
    req->response.actual = 0;
    QueueCallback(request.take());
    return;
  }

  {
    // RequestQueue may callback before it returns, so make sure to release the endpoint lock.
    fbl::AutoLock lock(&ep->lock);
    ep->pending_reqs.push_back(&request);
  }

  // Queue with our callback instead.
  hci_.RequestQueue(request.take(), &complete);
}

usb_speed_t UsbDevice::UsbGetSpeed() { return speed_; }

zx_status_t UsbDevice::SetInterface(uint8_t interface_number, uint8_t alt_setting,
                                    zx_duration_t timeout) {
  return Control(kStandardInterfaceOut,
                 fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), alt_setting,
                 interface_number, timeout, nullptr, 0, nullptr, 0, nullptr);
}

zx_status_t UsbDevice::UsbSetInterface(uint8_t interface_number, uint8_t alt_setting) {
  return SetInterface(interface_number, alt_setting, ZX_TIME_INFINITE);
}

uint8_t UsbDevice::UsbGetConfiguration() {
  fbl::AutoLock lock(&state_lock_);
  auto* descriptor = reinterpret_cast<usb_configuration_descriptor_t*>(
      config_descs_[current_config_index_].data());
  return descriptor->b_configuration_value;
}

zx_status_t UsbDevice::SetConfiguration(uint8_t configuration, zx_duration_t timeout) {
  uint8_t index = 0;
  for (auto& desc_array : config_descs_) {
    auto* descriptor = reinterpret_cast<usb_configuration_descriptor_t*>(desc_array.data());
    if (descriptor->b_configuration_value == configuration) {
      fbl::AutoLock config_lock(&set_config_lock_);

      zx_status_t status = Control(
          kStandardDeviceOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
          configuration, 0, timeout, nullptr, 0, nullptr, 0, nullptr);
      if (status == ZX_OK) {
        {
          fbl::AutoLock state_lock(&state_lock_);
          current_config_index_ = index;
        }
        if (inspect_node_) {
          current_config_property_.Set(configuration);
        }
      }
      return status;
    }
    index++;
  }
  return ZX_ERR_INVALID_ARGS;
}

zx_status_t UsbDevice::UsbSetConfiguration(uint8_t configuration) {
  return SetConfiguration(configuration, ZX_TIME_INFINITE);
}

zx_status_t UsbDevice::UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                         const usb_ss_ep_comp_descriptor_t* ss_com_desc,
                                         bool enable) {
  return hci_.EnableEndpoint(device_id_, ep_desc, ss_com_desc, enable);
}

zx_status_t UsbDevice::UsbResetEndpoint(uint8_t ep_address) {
  if (inspect_node_) {
    endpoint_resets_property_.Add(1);
  }
  if (ep_address == 0) {
    // Serialize EP0 resets under `ep0_cancel_lock_` (see invariant in `usb-device.h`).
    fbl::AutoLock reset_op_lock(&ep0_cancel_lock_);
    return hci_.ResetEndpoint(device_id_, ep_address);
  }
  return hci_.ResetEndpoint(device_id_, ep_address);
}

zx_status_t UsbDevice::UsbResetDevice() {
  {
    fbl::AutoLock lock(&state_lock_);

    if (resetting_) {
      fdf::error("{}: resetting_ already set", __func__);
      return ZX_ERR_BAD_STATE;
    }
    resetting_ = true;
  }

  return hci_.ResetDevice(hub_id_, device_id_);
}

size_t UsbDevice::UsbGetMaxTransferSize(uint8_t ep_address) {
  return hci_.GetMaxTransferSize(device_id_, ep_address);
}

uint32_t UsbDevice::UsbGetDeviceId() { return device_id_; }

void UsbDevice::UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) {
  memcpy(out_desc, &device_desc_, sizeof(usb_device_descriptor_t));
}

zx_status_t UsbDevice::UsbGetConfigurationDescriptorLength(uint8_t configuration,
                                                           size_t* out_length) {
  for (auto& desc_array : config_descs_) {
    auto* config_desc = reinterpret_cast<usb_configuration_descriptor_t*>(desc_array.data());
    if (config_desc->b_configuration_value == configuration) {
      *out_length = le16toh(config_desc->w_total_length);
      return ZX_OK;
    }
  }
  *out_length = 0;
  return ZX_ERR_INVALID_ARGS;
}

zx_status_t UsbDevice::UsbGetConfigurationDescriptor(uint8_t configuration,
                                                     uint8_t* out_desc_buffer, size_t desc_size,
                                                     size_t* out_desc_actual) {
  for (auto& desc_array : config_descs_) {
    auto* config_desc = reinterpret_cast<usb_configuration_descriptor_t*>(desc_array.data());
    if (config_desc->b_configuration_value == configuration) {
      size_t length = le16toh(config_desc->w_total_length);
      if (length > desc_size) {
        length = desc_size;
      }
      memcpy(out_desc_buffer, config_desc, length);
      *out_desc_actual = length;
      return ZX_OK;
    }
  }
  return ZX_ERR_INVALID_ARGS;
}

size_t UsbDevice::UsbGetDescriptorsLength() {
  fbl::AutoLock lock(&state_lock_);
  auto* config_desc = reinterpret_cast<usb_configuration_descriptor_t*>(
      config_descs_[current_config_index_].data());
  return le16toh(config_desc->w_total_length);
}

void UsbDevice::UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size,
                                  size_t* out_descs_actual) {
  fbl::AutoLock lock(&state_lock_);
  auto* config_desc = reinterpret_cast<usb_configuration_descriptor_t*>(
      config_descs_[current_config_index_].data());
  size_t length = le16toh(config_desc->w_total_length);
  if (length > descs_size) {
    length = descs_size;
  }

  memcpy(out_descs_buffer, config_desc, length);
  *out_descs_actual = length;
}

zx_status_t UsbDevice::UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id,
                                              uint16_t* out_actual_lang_id, uint8_t* buf,
                                              size_t buflen, size_t* out_actual) {
  if (buflen > 0 && buf == nullptr) {
    return ZX_ERR_INVALID_ARGS;
  }
  usb_langid_desc_t lang_ids;
  {
    fbl::AutoLock lock(&lang_ids_lock_);
    // If we have never attempted to load our language ID table, do so now.
    if (!lang_ids_.has_value()) {
      usb_langid_desc_t id_desc = {};
      size_t actual = 0;
      auto result = GetDescriptor(fdescriptor::DescriptorType::kString, 0, 0, &id_desc,
                                  sizeof(id_desc), &actual);
      if (result == ZX_ERR_IO_REFUSED) {
        fdf::warn(
            "Failed to get string descriptor language list due to error {}; assuming US English.",
            zx_status_get_string(result));
        // `Control()` already attempted endpoint-0 reset after the STALL; some devices do not
        // support fetching the language list, in which case assume US English (0x0409).
        id_desc.b_length = 4;
        id_desc.w_lang_ids[0] = htole16(0x0409);
        actual = 4;
      } else if (result != ZX_OK) {
        return result;
      } else if ((actual < 4) || (actual > sizeof(id_desc)) || (actual != id_desc.b_length) ||
                 (actual & 0x1)) {
        return ZX_ERR_INTERNAL;
      }

      // So, if we have managed to fetch/synthesize a language ID table,
      // go ahead and perform a bit of fixup.  Redefine b_length to be the
      // valid number of entries in the table, and fixup the endianness of
      // all the entries in the table.  Then, attempt to swap in the new
      // language ID table.
      id_desc.b_length = static_cast<uint8_t>((id_desc.b_length - 2) >> 1);
#if BYTE_ORDER != LITTLE_ENDIAN
      for (uint8_t i = 0; i < id_desc.b_length; ++i) {
        id_desc.w_lang_ids[i] = letoh16(id_desc.w_lang_ids[i]);
      }
#endif
      lang_ids_ = id_desc;
      lang_ids = id_desc;
    } else {
      lang_ids = *lang_ids_;
    }
  }

  // Handle the special case that the user asked for the language ID table.
  if (desc_id == 0) {
    size_t table_sz = (lang_ids.b_length << 1);
    buflen &= ~1;
    size_t actual = (table_sz < buflen ? table_sz : buflen);
    if (actual > 0) {
      memcpy(buf, lang_ids.w_lang_ids, actual);
    }
    *out_actual = actual;
    return ZX_OK;
  }
  // Search for the requested language ID.
  uint32_t lang_ndx;
  for (lang_ndx = 0; lang_ndx < lang_ids.b_length; ++lang_ndx) {
    if (lang_id == lang_ids.w_lang_ids[lang_ndx]) {
      break;
    }
  }

  // If we didn't find it, default to the first entry in the table.
  if (lang_ndx >= lang_ids.b_length) {
    ZX_DEBUG_ASSERT(lang_ids.b_length >= 1);
    lang_id = lang_ids.w_lang_ids[0];
  }

  usb_string_desc_t string_desc = {};
  fdf::debug("Fetching string descriptor with lang_id {}", lang_id);
  size_t actual = 0;
  auto result = GetDescriptor(fdescriptor::DescriptorType::kString, desc_id, le16toh(lang_id),
                              &string_desc, sizeof(string_desc), &actual);

  // Retry only on STALL (`ZX_ERR_IO_REFUSED`, where `Control()` already attempted EP0 reset).
  // Non-STALL transfer errors (`ZX_ERR_IO_INVALID`) do not mark xHCI's transfer ring stalled, so
  // `ResetEndpoint(0)` returns `ZX_ERR_INVALID_ARGS` and retrying with `ZX_TIME_INFINITE` would
  // submit onto an unrecovered EP0 ring.
  if (result == ZX_ERR_IO_REFUSED) {
    fdf::warn("Fetching string descriptor failed with error {}; retrying",
              zx_status_get_string(result));
    // `Control()` already attempted endpoint-0 reset after the STALL.
    result = GetDescriptor(fdescriptor::DescriptorType::kString, desc_id, le16toh(lang_id),
                           &string_desc, sizeof(string_desc), &actual);
    if (result == ZX_ERR_IO_REFUSED) {
      fdf::warn("Fetching string descriptor after retry failed with error {}",
                zx_status_get_string(result));
    }
  }

  if (result != ZX_OK) {
    return result;
  }

  if ((actual < 2) || (actual > sizeof(string_desc)) || (actual != string_desc.b_length)) {
    result = ZX_ERR_INTERNAL;
  } else {
    // Success! Convert this result from UTF16LE to UTF8 and store the
    // language ID we actually fetched (if it was not what the user
    // requested).  Note that the conversion may take more buffer space
    // than what was provided by the user.  This is a checked error, and
    // in this situation, the minimum required buffersize will be
    // communicated back via out_actual.
    size_t utf8_actual = buflen;
    *out_actual_lang_id = lang_id;
    result = utf16_to_utf8(string_desc.code_points, (string_desc.b_length >> 1) - 1,
                           static_cast<uint8_t*>(buf), &utf8_actual,
                           UTF_CONVERT_FLAG_FORCE_LITTLE_ENDIAN);

    *out_actual = utf8_actual;

    if (utf8_actual > buflen) {
      fdf::error("insufficient space for UTF8 conversion");
      return ZX_ERR_BUFFER_TOO_SMALL;
    }
  }

  return result;
}

zx_status_t UsbDevice::UsbCancelAll(uint8_t ep_address) {
  zx_status_t status = ep_address == 0 ? CancelEp0InHci() : hci_.CancelAll(device_id_, ep_address);
  if (status != ZX_OK) {
    return status;
  }
  if (ep_address == 0) {
    status = DrainHciDispatcher();
    if (status != ZX_OK) {
      return status;
    }
  }
  // Complete all outstanding requests (host controller should have invoked all of the callbacks
  // at this layer in the stack) before returning. The drain runs on the callback dispatcher so
  // that it is serialized with, and ordered after, any callbacks already in flight.
  if (callback_dispatcher_.get() == nullptr) {
    return ZX_ERR_BAD_STATE;
  }
  if (fdf::Dispatcher::GetCurrent()->get() == callback_dispatcher_.get()) {
    CompleteQueuedRequests();
  } else {
    sync_completion_t done;
    // |signal| runs whether the task runs or is cancelled by dispatcher shutdown.
    status = async::PostTask(callback_dispatcher_.async_dispatcher(),
                             [this, signal = fit::defer([&done]() {
                                      sync_completion_signal(&done);
                                    })]() { CompleteQueuedRequests(); });
    if (status != ZX_OK) {
      return status;
    }
    sync_completion_wait(&done, ZX_TIME_INFINITE);
  }

  // TODO(jocelyndang): after cancelling, we should check if the ep pending_reqs has any items.
  // We may have to do callbacks now if the requests already completed before the cancel
  // occurred, but the client did not request any callbacks.

  return ZX_OK;
}

uint64_t UsbDevice::UsbGetCurrentFrame() { return hci_.GetCurrentFrame(); }

size_t UsbDevice::UsbGetRequestSize() { return UnownedRequest::RequestSize(parent_req_size_); }

void UsbDevice::GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) {
  completer.Reply(speed_);
}

void UsbDevice::GetDeviceDescriptor(GetDeviceDescriptorCompleter::Sync& completer) {
  fidl::Array<uint8_t, sizeof(device_desc_)> data;
  memcpy(data.data(), &device_desc_, sizeof(device_desc_));
  completer.Reply(std::move(data));
}

void UsbDevice::GetConfigurationDescriptorSize(
    GetConfigurationDescriptorSizeRequestView request,
    GetConfigurationDescriptorSizeCompleter::Sync& completer) {
  auto* descriptor = GetConfigDesc(request->config);
  if (!descriptor) {
    completer.Reply(ZX_ERR_INVALID_ARGS, 0);
    return;
  }

  auto length = le16toh(descriptor->w_total_length);
  completer.Reply(ZX_OK, length);
}

void UsbDevice::GetConfigurationDescriptor(GetConfigurationDescriptorRequestView request,
                                           GetConfigurationDescriptorCompleter::Sync& completer) {
  auto* descriptor = GetConfigDesc(request->config);
  if (!descriptor) {
    completer.Reply(ZX_ERR_INVALID_ARGS, fidl::VectorView<uint8_t>());
    return;
  }

  size_t length = le16toh(descriptor->w_total_length);
  completer.Reply(ZX_OK,
                  fidl::VectorView<uint8_t>::FromExternal(
                      const_cast<uint8_t*>(reinterpret_cast<const uint8_t*>(descriptor)), length));
}

void UsbDevice::GetStringDescriptor(GetStringDescriptorRequestView request,
                                    GetStringDescriptorCompleter::Sync& completer) {
  char buffer[fuchsia_hardware_usb_device::wire::kMaxStringDescSize];
  size_t actual = 0;
  auto status = UsbGetStringDescriptor(request->desc_id, request->lang_id, &request->lang_id,
                                       reinterpret_cast<uint8_t*>(buffer), sizeof(buffer), &actual);
  completer.Reply(status, fidl::StringView::FromExternal(buffer, actual), request->lang_id);
}

void UsbDevice::SetInterface(SetInterfaceRequestView request,
                             SetInterfaceCompleter::Sync& completer) {
  auto status = UsbSetInterface(request->interface_number, request->alt_setting);
  completer.Reply(status);
}

void UsbDevice::GetDeviceId(GetDeviceIdCompleter::Sync& completer) { completer.Reply(device_id_); }

void UsbDevice::GetHubDeviceId(GetHubDeviceIdCompleter::Sync& completer) {
  completer.Reply(hub_id_);
}

void UsbDevice::GetConfiguration(GetConfigurationCompleter::Sync& completer) {
  fbl::AutoLock lock(&state_lock_);

  auto* descriptor = reinterpret_cast<usb_configuration_descriptor_t*>(
      config_descs_[current_config_index_].data());
  completer.Reply(descriptor->b_configuration_value);
}

void UsbDevice::SetConfiguration(SetConfigurationRequestView request,
                                 SetConfigurationCompleter::Sync& completer) {
  auto status = UsbSetConfiguration(request->configuration);
  completer.Reply(status);
}

void UsbDevice::UsbProtocolServer::ConnectToEndpoint(ConnectToEndpointRequest& request,
                                                     ConnectToEndpointCompleter::Sync& completer) {
  constexpr uint32_t kMask = 0x7FU;
  constexpr uint32_t kReservedMask = 0x70U;
  const uint32_t ep_addr = request.ep_addr();
  const uint32_t ep_num = ep_addr & kMask;
  if (ep_num == 0 || ep_num > 15 || (ep_addr & kReservedMask) != 0) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  owner_->hci_new_
      ->ConnectToEndpoint({{
          .device_id = owner_->device_id_,
          .ep_addr = request.ep_addr(),
          .ep = std::move(request.ep()),
      }})
      .ThenExactlyOnce(
          [completer = completer.ToAsync()](
              fidl::Result<fuchsia_hardware_usb_hci::UsbHci::ConnectToEndpoint>& result) mutable {
            if (result.is_error()) {
              const auto& err = result.error_value();
              if (err.is_domain_error()) {
                fdf::error("ConnectToEndpoint() error: {}",
                           zx_status_get_string(err.domain_error()));
                completer.Reply(fit::as_error(err.domain_error()));
                return;
              }
              fdf::error("Failed to call ConnectToEndpoint(): {}", err.FormatDescription());
              completer.Reply(fit::as_error(err.framework_error().status()));
              return;
            }
            completer.Reply(fit::ok());
          });
}

void UsbDevice::UsbProtocolServer::GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) {
  completer.Reply({{.speed = static_cast<fdescriptor::UsbSpeed>(owner_->speed_)}});
}

void UsbDevice::UsbProtocolServer::GetDeviceId(GetDeviceIdCompleter::Sync& completer) {
  completer.Reply({{.device_id = owner_->device_id_}});
}

void UsbDevice::UsbProtocolServer::GetDeviceDescriptor(
    GetDeviceDescriptorCompleter::Sync& completer) {
  fdescriptor::UsbDeviceDescriptor desc{{
      .b_length = owner_->device_desc_.b_length,
      .b_descriptor_type = owner_->device_desc_.b_descriptor_type,
      .bcd_usb = le16toh(owner_->device_desc_.bcd_usb),
      .b_device_class = owner_->device_desc_.b_device_class,
      .b_device_sub_class = owner_->device_desc_.b_device_sub_class,
      .b_device_protocol = owner_->device_desc_.b_device_protocol,
      .b_max_packet_size0 = owner_->device_desc_.b_max_packet_size0,
      .id_vendor = le16toh(owner_->device_desc_.id_vendor),
      .id_product = le16toh(owner_->device_desc_.id_product),
      .bcd_device = le16toh(owner_->device_desc_.bcd_device),
      .i_manufacturer = owner_->device_desc_.i_manufacturer,
      .i_product = owner_->device_desc_.i_product,
      .i_serial_number = owner_->device_desc_.i_serial_number,
      .b_num_configurations = owner_->device_desc_.b_num_configurations,
  }};
  completer.Reply({{.descriptor = desc}});
}

void UsbDevice::UsbProtocolServer::GetConfigurationDescriptor(
    GetConfigurationDescriptorRequest& request,
    GetConfigurationDescriptorCompleter::Sync& completer) {
  const usb_configuration_descriptor_t* descriptor = owner_->GetConfigDesc(request.config());
  if (!descriptor) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  size_t length = le16toh(descriptor->w_total_length);
  if (length > fuchsia_hardware_usb::kMaxDescriptorLen) {
    completer.Reply(fit::as_error(ZX_ERR_OUT_OF_RANGE));
    return;
  }
  const auto* raw = reinterpret_cast<const uint8_t*>(descriptor);
  completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetConfigurationDescriptorResponse{
      {.descriptor = std::vector<uint8_t>(raw, raw + length)}}));
}

void UsbDevice::UsbProtocolServer::GetDescriptors(GetDescriptorsCompleter::Sync& completer) {
  zx::result<std::vector<uint8_t>> descriptors = [&]() -> zx::result<std::vector<uint8_t>> {
    fbl::AutoLock lock(&owner_->state_lock_);
    if (owner_->current_config_index_ >= owner_->config_descs_.size()) {
      return zx::error(ZX_ERR_BAD_STATE);
    }
    const fbl::Array<uint8_t>& config_buf = owner_->config_descs_[owner_->current_config_index_];
    if (config_buf.size() < sizeof(usb_configuration_descriptor_t)) {
      return zx::error(ZX_ERR_INTERNAL);
    }
    const auto* config_desc =
        reinterpret_cast<const usb_configuration_descriptor_t*>(config_buf.data());
    const size_t length = le16toh(config_desc->w_total_length);
    if (length != config_buf.size()) {
      return zx::error(ZX_ERR_INTERNAL);
    }
    if (length > fuchsia_hardware_usb::kMaxDescriptorLen) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    return zx::ok(std::vector<uint8_t>(config_buf.data(), config_buf.data() + length));
  }();
  if (descriptors.is_error()) {
    completer.Reply(fit::as_error(descriptors.error_value()));
    return;
  }
  completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetDescriptorsResponse{
      {.descriptors = std::move(descriptors).value()}}));
}

void UsbDevice::UsbProtocolServer::GetStringDescriptor(
    GetStringDescriptorRequest& request, GetStringDescriptorCompleter::Sync& completer) {
  if (request.desc_id() == 0) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  uint8_t buffer[fuchsia_hardware_usb::kMaxStringDescLen];
  uint16_t actual_lang_id = 0;
  size_t actual = 0;
  zx_status_t status = owner_->UsbGetStringDescriptor(
      request.desc_id(), request.lang_id(), &actual_lang_id, buffer, sizeof(buffer), &actual);
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  if (actual > sizeof(buffer)) {
    completer.Reply(fit::as_error(ZX_ERR_INTERNAL));
    return;
  }
  completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetStringDescriptorResponse{{
      .descriptor = std::string(reinterpret_cast<const char*>(buffer), actual),
      .actual_lang_id = actual_lang_id,
  }}));
}

void UsbDevice::UsbProtocolServer::GetConfiguration(GetConfigurationCompleter::Sync& completer) {
  completer.Reply({{.configuration = owner_->UsbGetConfiguration()}});
}

void UsbDevice::UsbProtocolServer::SetConfiguration(SetConfigurationRequest& request,
                                                    SetConfigurationCompleter::Sync& completer) {
  zx_status_t status = owner_->UsbSetConfiguration(request.configuration());
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void UsbDevice::UsbProtocolServer::SetInterface(SetInterfaceRequest& request,
                                                SetInterfaceCompleter::Sync& completer) {
  zx_status_t status = owner_->UsbSetInterface(request.interface_number(), request.alt_setting());
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void UsbDevice::UsbProtocolServer::EnableEndpoint(EnableEndpointRequest& request,
                                                  EnableEndpointCompleter::Sync& completer) {
  constexpr uint32_t kMask = 0x7FU;
  constexpr uint32_t kReservedMask = 0x70U;
  const uint32_t ep_addr = request.ep_desc().b_endpoint_address();
  const uint32_t ep_num = ep_addr & kMask;
  if (ep_num == 0 || ep_num > 15 || (ep_addr & kReservedMask) != 0 ||
      request.ep_desc().b_length() < sizeof(usb_endpoint_descriptor_t) ||
      request.ep_desc().b_descriptor_type() !=
          static_cast<uint8_t>(fdescriptor::DescriptorType::kEndpoint)) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  const usb_endpoint_descriptor_t ep_desc = {
      .b_length = request.ep_desc().b_length(),
      .b_descriptor_type = request.ep_desc().b_descriptor_type(),
      .b_endpoint_address = request.ep_desc().b_endpoint_address(),
      .bm_attributes = request.ep_desc().bm_attributes(),
      .w_max_packet_size = htole16(request.ep_desc().w_max_packet_size()),
      .b_interval = request.ep_desc().b_interval(),
  };
  const usb_ss_ep_comp_descriptor_t ss_com_desc = {
      .b_length = request.ss_com_desc().b_length(),
      .b_descriptor_type = request.ss_com_desc().b_descriptor_type(),
      .b_max_burst = request.ss_com_desc().b_max_burst(),
      .bm_attributes = request.ss_com_desc().bm_attributes(),
      .w_bytes_per_interval = htole16(request.ss_com_desc().w_bytes_per_interval()),
  };
  const usb_ss_ep_comp_descriptor_t* ss_com_ptr =
      (ss_com_desc.b_length >= sizeof(usb_ss_ep_comp_descriptor_t) &&
       ss_com_desc.b_descriptor_type ==
           static_cast<uint8_t>(fdescriptor::DescriptorType::kSsEpCompanion))
          ? &ss_com_desc
          : nullptr;
  zx_status_t status = owner_->UsbEnableEndpoint(&ep_desc, ss_com_ptr, request.enable());
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void UsbDevice::UsbProtocolServer::ResetEndpoint(ResetEndpointRequest& request,
                                                 ResetEndpointCompleter::Sync& completer) {
  if (!IsValidEndpointAddress(request.ep_address())) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  zx_status_t status = owner_->UsbResetEndpoint(request.ep_address());
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void UsbDevice::UsbProtocolServer::GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) {
  completer.Reply({{.frame = owner_->UsbGetCurrentFrame()}});
}

void UsbDevice::UsbProtocolServer::GetMaxTransferSize(
    GetMaxTransferSizeRequest& request, GetMaxTransferSizeCompleter::Sync& completer) {
  if (!IsValidEndpointAddress(request.ep_address())) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  const size_t size = owner_->UsbGetMaxTransferSize(request.ep_address());
  if (size == 0) {
    completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }
  completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetMaxTransferSizeResponse{{.size = size}}));
}

void UsbDevice::UsbProtocolServer::ControlTransfer(ControlTransferRequest& request,
                                                   ControlTransferCompleter::Sync& completer) {
  // USB 2.0 specification, section 9.2.6.4 specifies a 5-second timeout for control transfers.
  const zx_duration_t timeout = request.timeout_ns() > 0 ? request.timeout_ns() : ZX_SEC(5);
  const fdescriptor::UsbSetup& setup = request.setup();
  const bool is_in = usb_request_is_in(setup.bm_request_type());
  if (is_in) {
    if (setup.w_length() > fuchsia_hardware_usb::kMaxControlRequestLen ||
        !request.write_data().empty()) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
    std::vector<uint8_t> buf(setup.w_length());
    size_t actual = 0;
    zx_status_t status =
        owner_->Control(setup.bm_request_type(), setup.b_request(), setup.w_value(),
                        setup.w_index(), timeout, nullptr, 0, buf.data(), buf.size(), &actual);
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    buf.resize(std::min(actual, buf.size()));
    completer.Reply(
        fit::ok(fuchsia_hardware_usb::UsbControlTransferResponse{{.read_data = std::move(buf)}}));
    return;
  }

  if (request.write_data().size() != setup.w_length()) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (setup.bm_request_type() == kStandardDeviceOut &&
      setup.b_request() == fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration)) {
    if (setup.w_length() != 0 || setup.w_index() != 0 || setup.w_value() > UINT8_MAX) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
    zx_status_t status = owner_->SetConfiguration(static_cast<uint8_t>(setup.w_value()), timeout);
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    completer.Reply(fit::ok(fuchsia_hardware_usb::UsbControlTransferResponse{{.read_data = {}}}));
    return;
  }

  if (setup.bm_request_type() == kStandardInterfaceOut &&
      setup.b_request() == fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface)) {
    if (setup.w_length() != 0 || setup.w_index() > UINT8_MAX || setup.w_value() > UINT8_MAX) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
    zx_status_t status = owner_->SetInterface(static_cast<uint8_t>(setup.w_index()),
                                              static_cast<uint8_t>(setup.w_value()), timeout);
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    completer.Reply(fit::ok(fuchsia_hardware_usb::UsbControlTransferResponse{{.read_data = {}}}));
    return;
  }

  zx_status_t status = owner_->Control(setup.bm_request_type(), setup.b_request(), setup.w_value(),
                                       setup.w_index(), timeout, request.write_data().data(),
                                       request.write_data().size(), nullptr, 0, nullptr);
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
    return;
  }
  completer.Reply(fit::ok(fuchsia_hardware_usb::UsbControlTransferResponse{{.read_data = {}}}));
}

void UsbDevice::UsbProtocolServer::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::warn("unknown fuchsia.hardware.usb/Usb method ordinal {}", metadata.method_ordinal);
}

zx_status_t UsbDevice::HubResetPort(uint32_t port) {
  if (!hub_intf_.is_valid()) {
    fdf::error("hub interface not set in usb_bus_reset_hub_port");
    return ZX_ERR_BAD_STATE;
  }
  return hub_intf_.ResetPort(port);
}

zx::result<fbl::RefPtr<UsbDevice>> UsbDevice::Create(
    const ddk::UsbHciProtocolClient& hci, fidl::ClientEnd<fuchsia_hardware_usb_hci::UsbHci> hci_new,
    uint32_t device_id, uint32_t hub_id, usb_speed_t speed, async_dispatcher_t* dispatcher,
    inspect::Node inspect_node, inspect::UintProperty* descriptor_errors) {
  fbl::AllocChecker ac;
  auto device = fbl::MakeRefCountedChecked<UsbDevice>(
      &ac, hci, std::move(hci_new), device_id, hub_id, speed, fbl::MakeRefCounted<UsbWaiterImpl>(),
      dispatcher, std::move(inspect_node));
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  auto status = device->Init(descriptor_errors);
  if (status != ZX_OK) {
    fdf::error("Device {} (hub {}, speed {}): Failed to Init UsbDevice: {}", device_id, hub_id,
               speed, zx_status_get_string(status));
    return zx::error(status);
  }
  return zx::ok(std::move(device));
}

zx_status_t UsbDevice::Init(inspect::UintProperty* descriptor_errors) {
  TRACE_DURATION("usb-bus", "UsbDevice::Init", "device_id", device_id_, "speed", speed_);

  auto record_descriptor_error = [&] {
    if (descriptor_errors != nullptr) {
      descriptor_errors->Add(1);
    }
  };

  if (inspect_node_) {
    hub_id_property_ = inspect_node_.CreateUint("hub_id", hub_id_);
    speed_property_ = inspect_node_.CreateString(
        "speed", std::format("{}", static_cast<fdescriptor::UsbSpeed>(speed_)));
    endpoint_resets_property_ = inspect_node_.CreateUint("endpoint_resets", 0);
    control_transfer_errors_property_ = inspect_node_.CreateUint("control_transfer_errors", 0);
    reinit_without_reset_errors_property_ =
        inspect_node_.CreateUint("reinit_without_reset_errors", 0);
    descriptor_retries_property_ = inspect_node_.CreateUint("descriptor_retries", 0);
    max_callback_queue_depth_property_ = inspect_node_.CreateUint("max_callback_queue_depth", 0);
    callback_queue_lazy_values_ = inspect_node_.CreateLazyValues("callback_queue", [this] {
      inspect::Inspector inspector;
      inspector.GetRoot().CreateUint("callback_queue_depth",
                                     callback_queue_depth_.load(std::memory_order_relaxed),
                                     &inspector);
      return fpromise::make_ok_promise(std::move(inspector));
    });
  }

  parent_req_size_ = hci_.GetRequestSize();

  // read device descriptor
  auto get_descriptor_with_retry = [&](fdescriptor::DescriptorType type, uint8_t index, void* data,
                                       size_t length, size_t* out_actual) -> zx_status_t {
    zx_status_t desc_status = ZX_ERR_INTERNAL;
    for (size_t attempt = 0; attempt < kGetDescriptorMaxAttempts; ++attempt) {
      *out_actual = 0;
      desc_status = GetDescriptor(type, index, 0, data, length, out_actual);
      if (desc_status == ZX_OK && *out_actual == length &&
          static_cast<uint8_t*>(data)[1] == fidl::ToUnderlying(type)) {
        return ZX_OK;
      }
      // Retry only short reads, replies carrying the wrong descriptor type, and STALLs. Control()
      // resets EP0 after a STALL, but other transfer errors can leave EP0 halted, and a request
      // queued to it never completes.
      if (desc_status == ZX_OK) {
        desc_status = ZX_ERR_IO;
      } else if (desc_status != ZX_ERR_IO_REFUSED) {
        return desc_status;
      }
      if (attempt + 1 < kGetDescriptorMaxAttempts) {
        if (inspect_node_) {
          descriptor_retries_property_.Add(1);
        }
        fdf::warn(
            "Init: GetDescriptor(type=0x{:02x}, index={}, len={}) failed ({}, actual={}, "
            "bDescriptorType=0x{:02x}) on attempt {}/{}; retrying",
            fidl::ToUnderlying(type), index, length, zx_status_get_string(desc_status), *out_actual,
            *out_actual > 1 ? static_cast<uint8_t*>(data)[1] : 0, attempt + 1,
            kGetDescriptorMaxAttempts);
        zx::nanosleep(zx::deadline_after(kInitRetryDelay));
      }
    }
    return desc_status;
  };

  size_t actual;
  auto status = get_descriptor_with_retry(fdescriptor::DescriptorType::kDevice, 0, &device_desc_,
                                          sizeof(device_desc_), &actual);
  if (status != ZX_OK) {
    record_descriptor_error();
    fdf::error("Device {} (hub {}, speed {}): GetDescriptor(kDevice) failed: {}", device_id_,
               hub_id_, speed_, zx_status_get_string(status));
    return status;
  }

  if (inspect_node_) {
    vid_property_ = inspect_node_.CreateUint("vid", le16toh(device_desc_.id_vendor));
    pid_property_ = inspect_node_.CreateUint("pid", le16toh(device_desc_.id_product));
    device_class_property_ = inspect_node_.CreateUint("device_class", device_desc_.b_device_class);
    device_subclass_property_ =
        inspect_node_.CreateUint("device_subclass", device_desc_.b_device_sub_class);
    device_protocol_property_ =
        inspect_node_.CreateUint("device_protocol", device_desc_.b_device_protocol);
  }

  const uint8_t num_configurations = device_desc_.b_num_configurations;
  fbl::AllocChecker ac;
  config_descs_.reset(new (&ac) fbl::Array<uint8_t>[num_configurations], num_configurations);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  for (uint8_t config = 0; config < num_configurations; config++) {
    // read configuration descriptor header to determine size
    usb_configuration_descriptor_t config_desc_header;
    size_t actual;
    status = get_descriptor_with_retry(fdescriptor::DescriptorType::kConfiguration, config,
                                       &config_desc_header, sizeof(config_desc_header), &actual);
    if (status != ZX_OK) {
      record_descriptor_error();
      fdf::error("Device {}: GetDescriptor(kConfiguration) config {} failed: {}", device_id_,
                 config, zx_status_get_string(status));
      return status;
    }
    uint16_t config_desc_size = letoh16(config_desc_header.w_total_length);
    if (config_desc_size < sizeof(config_desc_header)) {
      record_descriptor_error();
      fdf::error(
          "{}: GetDescriptor(kConfiguration) gave length shorter than self: "
          "expected at least {}, got {}",
          __func__, sizeof(config_desc_header), config_desc_size);
      return ZX_ERR_IO;
    }
    auto* config_desc = new (&ac) uint8_t[config_desc_size];
    if (!ac.check()) {
      return ZX_ERR_NO_MEMORY;
    }
    config_descs_[config].reset(config_desc, config_desc_size);

    // read full configuration descriptor
    status = get_descriptor_with_retry(fdescriptor::DescriptorType::kConfiguration, config,
                                       config_desc, config_desc_size, &actual);
    if (status != ZX_OK) {
      record_descriptor_error();
      fdf::error("Device {}: GetDescriptor(kConfiguration) config {} full read failed: {}",
                 device_id_, config, zx_status_get_string(status));
      return status;
    }

    // Guard against the device being evil in a couple ways here.

    // If the actual number of bytes we read for this descriptor doesn't
    // match the number of bytes the descriptor said we should
    // expect when we first asked for the descriptor header, return an error.
    if (actual != config_desc_size) {
      record_descriptor_error();
      fdf::error("{} GetDescriptor(kConfiguration) config {} expected {} bytes, got {}", __func__,
                 config, config_desc_size, actual);
      return ZX_ERR_IO;
    }

    // Similarly, if the second time we read the descriptor, the field
    // inside the descriptor we just read says that it's a different size from
    // what we expected or what we read the first time, return an error.
    uint16_t config_desc_size_on_second_read =
        letoh16(reinterpret_cast<usb_configuration_descriptor_t*>(config_desc)->w_total_length);
    if (actual != config_desc_size_on_second_read) {
      record_descriptor_error();
      fdf::error(
          "{} GetDescriptor(kConfiguration) config {} length changed between reads: "
          "was {} bytes, then became {}",
          __func__, config, config_desc_size, config_desc_size_on_second_read);
      return ZX_ERR_IO;
    }
  }
  // we will create devices for interfaces on the first configuration by default
  uint8_t configuration = 1;
  const UsbConfigOverride* override = config_overrides;
  while (override->configuration) {
    if (override->vid == le16toh(device_desc_.id_vendor) &&
        override->pid == le16toh(device_desc_.id_product)) {
      fdf::info("Overriding {:x}:{:x} with configuration number {}", override->vid, override->pid,
                override->configuration);
      configuration = override->configuration;
      break;
    }
    override++;
  }
  if (configuration > num_configurations) {
    fdf::error(
        "usb_device_add: override configuration number ({}) out of range (num_configurations {})",
        configuration, num_configurations);
    return ZX_ERR_INTERNAL;
  }
  uint8_t config_value = 0;
  {
    fbl::AutoLock lock(&state_lock_);
    current_config_index_ = static_cast<uint8_t>(configuration - 1);
    auto* config_desc = reinterpret_cast<usb_configuration_descriptor_t*>(
        config_descs_[current_config_index_].data());
    config_value = config_desc->b_configuration_value;
  }

  // set configuration
  // Unlike the descriptor reads above, SET_CONFIGURATION is not retried. By this point the device
  // has answered several EP0 requests, so a STALL here is the device rejecting the configuration
  // value rather than a transient post-reset failure.
  status = UsbControlOut(kStandardDeviceOut,
                         fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
                         config_value, 0, ZX_TIME_INFINITE, nullptr, 0);
  if (status != ZX_OK) {
    fdf::error("Device {}: kSetConfiguration to {} failed: {}", device_id_, config_value,
               zx_status_get_string(status));
    return status;
  }
  if (inspect_node_) {
    current_config_property_ = inspect_node_.CreateUint("current_configuration", config_value);
  }
  fdf::info("* found USB device (0x{:04x}:0x{:04x}, USB {:x}.{:x}) config {}",
            device_desc_.id_vendor, device_desc_.id_product, device_desc_.bcd_usb >> 8,
            device_desc_.bcd_usb & 0xff, configuration);

  // Callback dispatcher must be created before the child node is added since drivers may bind to it
  // immediately.
  return StartCallbackDispatcher();
}

zx_status_t UsbDevice::Reinitialize() {
  fbl::AutoLock config_lock(&set_config_lock_);
  bool resetting = false;
  uint8_t config_value = 0;
  {
    fbl::AutoLock state_lock(&state_lock_);
    resetting = resetting_;
    if (resetting) {
      auto* descriptor = reinterpret_cast<usb_configuration_descriptor_t*>(
          config_descs_[current_config_index_].data());
      config_value = descriptor->b_configuration_value;
    }
  }
  if (!resetting) {
    if (inspect_node_) {
      reinit_without_reset_errors_property_.Add(1);
    }
    fdf::error("{}: Device {}: reinitialize failed, resetting_ not set", __func__, device_id_);
    return ZX_ERR_BAD_STATE;
  }
  // Keep `resetting_ = true` across the SET_CONFIGURATION EP0 transfer so a concurrent
  // `UsbResetDevice()` cannot start another reset while configuration restoration is in flight,
  // while leaving `state_lock_` unlocked for fast `GetConfiguration()` queries.
  auto clear_resetting = fit::defer([this] {
    fbl::AutoLock state_lock(&state_lock_);
    resetting_ = false;
  });

  auto status = UsbControlOut(kStandardDeviceOut,
                              fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
                              config_value, 0, ZX_TIME_INFINITE, nullptr, 0);
  if (status != ZX_OK) {
    if (status == ZX_ERR_IO_NOT_PRESENT) {
      fdf::debug("could not restore configuration to {}: {}", config_value,
                 zx_status_get_string(status));
    } else {
      fdf::error("could not restore configuration to {}, got err: {}", config_value,
                 zx_status_get_string(status));
    }
    return status;
  }

  // TODO(jocelyndang): should we notify the interfaces that the device has been reset?
  // TODO(jocelyndang): we should re-enable endpoints and restore alternate settings.
  return ZX_OK;
}

zx_status_t UsbDevice::GetDescriptor(uint16_t type, uint8_t index, uint16_t language, void* data,
                                     size_t length, size_t* out_actual) {
  return UsbControlIn(kStandardDeviceIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
                      usb_descriptor_w_value(type, index), language, ZX_TIME_INFINITE,
                      reinterpret_cast<uint8_t*>(data), length, out_actual);
}

}  // namespace usb_bus
