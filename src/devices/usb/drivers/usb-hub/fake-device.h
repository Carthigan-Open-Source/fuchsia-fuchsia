// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_HUB_FAKE_DEVICE_H_
#define SRC_DEVICES_USB_DRIVERS_USB_HUB_FAKE_DEVICE_H_

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/zx/channel.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>
#include <zircon/rights.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <cstring>
#include <map>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <usb/descriptors.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;
namespace fusb = fuchsia_hardware_usb;

enum class OperationType {
  kUsbBusDeviceAdded,
  kUsbBusDeviceRemoved,
  kUsbBusSetHubInterface,
  kHasOps,
  kConnectDevice,
  kDisconnectDevice,
  kResetPort,
  kResetPending,
  kInterrupt,
  kUnplug,
  kPowerOnEvent,
  kInitCompleteEvent,
  kExitEventLoop,
  kUnbindReplied,
  kSetChildContext,
};

class IOQueue;
struct IOEntry;
struct IOEntry : fbl::DoublyLinkedListable<std::unique_ptr<IOEntry>> {
  IOQueue* complete_queue;
  OperationType type;
  void* ctx;
  uint32_t port;
  zx_status_t status;
  usb_hub_descriptor_t hub_desc;
  usb_speed_t speed;
  usb_hub_interface_protocol_t hub_interface;
  bool multi_tt;
  IOEntry(IOQueue* complete_queue, OperationType type)
      : complete_queue(complete_queue), type(type) {}
};

class IOQueue {
 public:
  void Insert(std::unique_ptr<IOEntry> entry) {
    fbl::AutoLock l(&mutex_);
    entries_.push_back(std::move(entry));
    event_.Broadcast();
  }
  template <typename Callback>
  void StartThread(Callback callback) {
    thread_.emplace(callback);
  }
  void Join() {
    thread_->join();
    thread_.reset();
  }
  std::unique_ptr<IOEntry> Wait() {
    fbl::AutoLock l(&mutex_);
    while (entries_.is_empty()) {
      event_.Wait(&mutex_);
    }
    return entries_.pop_front();
  }
  ~IOQueue() {
    if (thread_) {
      auto entry = std::make_unique<IOEntry>(nullptr, OperationType::kExitEventLoop);
      Insert(std::move(entry));
      thread_->join();
    }
  }

 private:
  std::optional<std::thread> thread_;
  fbl::Mutex mutex_;
  fbl::ConditionVariable event_ __TA_GUARDED(mutex_);
  fbl::DoublyLinkedList<std::unique_ptr<IOEntry>> entries_ __TA_GUARDED(mutex_);
};

// Raw descriptor from SMAYS hub obtained via USB packet capture.
const uint8_t kSmaysHubDescriptor[] = {9, 2, 25, 0, 1, 1, 0, 224, 50, 9, 4, 0, 0,
                                       1, 9, 0,  0, 0, 7, 5, 129, 3,  1, 0, 12};
const uint8_t kSmaysHubDescriptor2[] = {9, 41, 4, 0, 0, 50, 100, 0, 255};
const uint8_t kSmaysDeviceDescriptor[] = {18, 1, 0, 2,  9, 0, 1, 64, 64,
                                          26, 1, 1, 17, 1, 0, 1, 0,  1};

// Descriptor from an unbranded USB hub frequently used with Pixelbook -- obtained through USB
// packet capture.
const uint8_t kUnbrandedHubDescriptor[] = {9, 2, 31, 0, 1,   1,  0, 224, 0, 9, 4,  0, 0, 1, 9, 0,
                                           0, 0, 7,  5, 129, 19, 2, 0,   8, 6, 48, 0, 0, 2, 0};
const uint8_t kUnbrandedHubDescriptor2[] = {12, 42, 4, 9, 0, 100, 0, 4, 250, 0, 0, 0};
const uint8_t kUnbrandedDeviceDescriptor[] = {18, 1,  16, 2,  9,   0, 1, 64, 9,
                                              33, 19, 40, 17, 144, 1, 2, 0,  1};

// Hub to emulate
enum class EmulationMode {
  // SMAYS OTG hub
  Smays = 0,
  // Unbranded USB type C hub that is frequently used with Pixelbook.
  Unbranded = 1,
};

struct EmulationMetadata {
  uint8_t port_count = 0;
  cpp20::span<const uint8_t> device_descriptor;
  cpp20::span<const uint8_t> secondary_descriptor;
  cpp20::span<const uint8_t> descriptor;
  usb_speed_t speed;
  EmulationMode mode;
  explicit EmulationMetadata(EmulationMode mode) : mode(mode) {
    switch (mode) {
      case EmulationMode::Smays:
        descriptor = cpp20::span(kSmaysHubDescriptor, sizeof(kSmaysHubDescriptor));
        secondary_descriptor = cpp20::span(kSmaysHubDescriptor2, sizeof(kSmaysHubDescriptor2));
        device_descriptor = cpp20::span(kSmaysDeviceDescriptor, sizeof(kSmaysDeviceDescriptor));
        port_count = 4;
        speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kHigh);
        break;
      case EmulationMode::Unbranded:
        descriptor = cpp20::span(kUnbrandedHubDescriptor, sizeof(kUnbrandedHubDescriptor));
        device_descriptor =
            cpp20::span(kUnbrandedDeviceDescriptor, sizeof(kUnbrandedDeviceDescriptor));
        secondary_descriptor =
            cpp20::span(kUnbrandedHubDescriptor2, sizeof(kUnbrandedHubDescriptor2));
        port_count = 4;
        speed = fidl::ToUnderlying(fdescriptor::UsbSpeed::kSuper);
        break;
    }
  }
};

enum class PortStatusBit : uint8_t {
  kConnected = 0,
  kEnabled = 1,
  kSuspended = 2,
  kOvercurrent = 3,
  kReset = 4,
  kBHPortReset = 5,
  kLinkState = 6,
  kConfigError = 7,
  kPower = 8,
  kLowSpeed = 9,
  kHighSpeed = 10,
  kTestMode = 11,
  kIndicatorControl = 12,
};

class PortStatus {
 public:
  // Returns the status mask in response to a GET_PORT_STATUS request
  // and clears the change mask.
  usb_port_status_t GetStatus() {
    fbl::AutoLock l(&mutex_);
    usb_port_status_t status_value;
    status_value.w_port_change = change_mask_;
    status_value.w_port_status = status_mask_;
    return status_value;
  }

  void ClearFeature(PortStatusBit bit) {
    fbl::AutoLock l(&mutex_);
    change_mask_ &= ~(1 << static_cast<uint8_t>(bit));
  }

  void SetBit(PortStatusBit bit) {
    fbl::AutoLock l(&mutex_);
    status_mask_ |= (1 << static_cast<uint8_t>(bit));
    // HighSpeed and LowSpeed bits don't generate change notifications
    if (!((bit == PortStatusBit::kHighSpeed) || (bit == PortStatusBit::kLowSpeed) ||
          (bit == PortStatusBit::kPower))) {
      change_mask_ |= (1 << static_cast<uint8_t>(bit));
    }
  }

  bool CheckBit(PortStatusBit bit) {
    fbl::AutoLock l(&mutex_);
    return status_mask_ & (1 << static_cast<uint8_t>(bit));
  }

  void ClearBit(PortStatusBit bit) {
    fbl::AutoLock l(&mutex_);
    status_mask_ &= ~(1 << static_cast<uint8_t>(bit));
    if (!((bit == PortStatusBit::kHighSpeed) || (bit == PortStatusBit::kLowSpeed) ||
          (bit == PortStatusBit::kPower))) {
      change_mask_ |= (1 << static_cast<uint8_t>(bit));
    }
  }

  void StartReset() {
    fbl::AutoLock l(&mutex_);
    status_mask_ &= static_cast<uint16_t>(~BitMask(PortStatusBit::kEnabled));
    status_mask_ |= BitMask(PortStatusBit::kReset);
  }

  void CompleteReset() {
    fbl::AutoLock l(&mutex_);
    status_mask_ &= static_cast<uint16_t>(~BitMask(PortStatusBit::kReset));
    status_mask_ |= BitMask(PortStatusBit::kEnabled);
    change_mask_ |= BitMask(PortStatusBit::kReset);
  }

  void AbortResetToDisabled() {
    fbl::AutoLock l(&mutex_);
    status_mask_ &= static_cast<uint16_t>(~BitMask(PortStatusBit::kEnabled));
    status_mask_ &= static_cast<uint16_t>(~BitMask(PortStatusBit::kReset));
    status_mask_ |= BitMask(PortStatusBit::kConnected);
    change_mask_ |= BitMask(PortStatusBit::kConnected);
  }

 private:
  static constexpr uint16_t BitMask(PortStatusBit bit) {
    return static_cast<uint16_t>(1u << std::to_underlying(bit));
  }

  fbl::Mutex mutex_;
  uint16_t status_mask_ __TA_GUARDED(mutex_) = 0;
  uint16_t change_mask_ __TA_GUARDED(mutex_) = 0;
};

static std::unique_ptr<IOEntry> MakeSyncEntry(OperationType type) {
  return std::make_unique<IOEntry>(nullptr, type);
}

static void Complete(std::unique_ptr<IOEntry> entry) {
  if (!entry->complete_queue) {
    return;
  }
  entry->complete_queue->Insert(std::move(entry));
}

// Thread-safe fake fuchsia.hardware.usb.endpoint/Endpoint server supporting mapped VMOs and fault
// injection. Owned via shared_ptr so asynchronous FIDL unbind callbacks cannot outlive it.
class FakeInterruptEndpoint : public fidl::Server<fendpoint::Endpoint>,
                              public std::enable_shared_from_this<FakeInterruptEndpoint> {
 public:
  enum class RegisterVmosMode : uint8_t {
    kNormal,
    kEmpty,
    kExtraVmo,
    kNoMapRight,
  };

  using SendCompletionFn = fit::function<void(std::vector<fendpoint::Completion>)>;
  // Invoked inside QueueRequests on the environment dispatcher with `lock_` released. Returning
  // true indicates the hook handled `req`; returning false proceeds with normal queueing.
  using InterruptQueueHook =
      fit::function<bool(frequest::Request&, zx::unowned_channel, SendCompletionFn)>;

  explicit FakeInterruptEndpoint(fit::function<uint8_t()> port_bitmask_fn)
      : port_bitmask_fn_(std::move(port_bitmask_fn)) {}

  void Bind(async_dispatcher_t* dispatcher, fidl::ServerEnd<fendpoint::Endpoint> server_end,
            size_t expected_max_packet) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> old_binding;
    {
      fbl::AutoLock l(&lock_);
      if (closed_) {
        return;
      }
      old_binding = std::move(binding_ref_);
      binding_ref_.reset();
      expected_max_packet_ = expected_max_packet;
      server_handle_ = server_end.channel().get();
      const uint64_t gen = ++binding_generation_;
      binding_ref_.emplace(fidl::BindServer(dispatcher, std::move(server_end), shared_from_this(),
                                            [gen](FakeInterruptEndpoint* self, fidl::UnbindInfo,
                                                  fidl::ServerEnd<fendpoint::Endpoint>) {
                                              fbl::AutoLock lock(&self->lock_);
                                              if (self->binding_generation_ == gen) {
                                                self->binding_ref_.reset();
                                                self->server_handle_ = ZX_HANDLE_INVALID;
                                              }
                                            }));
    }
    if (old_binding.has_value()) {
      old_binding->Unbind();
    }
  }

  void CloseBinding(std::optional<zx_status_t> epitaph = std::nullopt) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      fbl::AutoLock l(&lock_);
      local_binding = std::move(binding_ref_);
      binding_ref_.reset();
      server_handle_ = ZX_HANDLE_INVALID;
      ++binding_generation_;
    }
    if (local_binding.has_value()) {
      if (epitaph.has_value()) {
        local_binding->Close(*epitaph);
      } else {
        local_binding->Unbind();
      }
    }
  }

  void Shutdown() {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::shared_ptr<const InterruptQueueHook> old_hook;
    fit::function<uint8_t()> old_bitmask_fn;
    {
      fbl::AutoLock l(&lock_);
      closed_ = true;
      local_binding = std::move(binding_ref_);
      binding_ref_.reset();
      server_handle_ = ZX_HANDLE_INVALID;
      ++binding_generation_;
      old_hook = std::move(queue_hook_);
      old_bitmask_fn = std::move(port_bitmask_fn_);
    }
    if (local_binding.has_value()) {
      local_binding->Unbind();
    }
  }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }

  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    std::vector<fendpoint::VmoHandle> ret;
    {
      fbl::AutoLock l(&lock_);
      const RegisterVmosMode mode = register_vmos_mode_.load();
      if (mode != RegisterVmosMode::kEmpty) {
        auto allocate_one = [&](uint64_t id, size_t size) __TA_REQUIRES(lock_) {
          if (vmos_.contains(id) || size == 0) {
            return;
          }
          zx::vmo vmo;
          ZX_ASSERT(zx::vmo::create(size, 0, &vmo) == ZX_OK);
          zx_vaddr_t addr = 0;
          ZX_ASSERT(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, size,
                                               &addr) == ZX_OK);
          const zx_rights_t rights = (mode == RegisterVmosMode::kNoMapRight)
                                         ? (ZX_DEFAULT_VMO_RIGHTS & ~ZX_RIGHT_MAP)
                                         : ZX_RIGHT_SAME_RIGHTS;
          zx::vmo duplicate;
          ZX_ASSERT(vmo.duplicate(rights, &duplicate) == ZX_OK);
          vmos_.emplace(id, MappedVmo(std::move(vmo), addr, size));
          ret.push_back(std::move(fendpoint::VmoHandle().id(id).vmo(std::move(duplicate))));
        };
        for (const auto& vmo_info : request.vmo_ids()) {
          if (!vmo_info.id().has_value() || !vmo_info.size().has_value()) {
            continue;
          }
          const uint64_t id = *vmo_info.id();
          const size_t size = static_cast<size_t>(*vmo_info.size());
          allocate_one(id, size);
          if (mode == RegisterVmosMode::kExtraVmo) {
            uint64_t extra_id = id + 1;
            while (vmos_.contains(extra_id)) {
              ++extra_id;
            }
            allocate_one(extra_id, size);
          }
        }
      }
    }
    completer.Reply(std::move(ret));
  }

  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    fendpoint::EndpointUnregisterVmosResponse response;
    {
      fbl::AutoLock l(&lock_);
      for (const uint64_t vmo_id : request.vmo_ids()) {
        if (vmos_.erase(vmo_id) == 0) {
          response.failed_vmo_ids().push_back(vmo_id);
          response.errors().push_back(ZX_ERR_NOT_FOUND);
        }
      }
    }
    completer.Reply(std::move(response));
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    std::shared_ptr<const InterruptQueueHook> hook;
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    zx_handle_t server_handle = ZX_HANDLE_INVALID;
    {
      fbl::AutoLock l(&lock_);
      if (closed_) {
        return;
      }
      if (request.req().size() != 1) {
        invalid_request_count_++;
      }
      for (const auto& req : request.req()) {
        ValidateRequestLocked(req);
      }
      queue_count_ += static_cast<uint32_t>(request.req().size());
      hook = queue_hook_;
      local_binding = binding_ref_;
      server_handle = server_handle_;
    }

    for (auto& req : request.req()) {
      if (hook) {
        SendCompletionFn send = [local_binding](std::vector<fendpoint::Completion> completions) {
          if (local_binding.has_value()) {
            SendCompletions(*local_binding, std::move(completions));
          }
        };
        if ((*hook)(req, zx::unowned_channel(server_handle), std::move(send))) {
          continue;
        }
      }

      std::optional<fendpoint::Completion> completion;
      {
        fbl::AutoLock l(&lock_);
        if (closed_) {
          return;
        }
        local_binding = binding_ref_;
        if (unplugged_) {
          completion = std::move(fendpoint::Completion()
                                     .request(std::move(req))
                                     .status(ZX_ERR_IO_REFUSED)
                                     .transfer_size(0));
        } else {
          const uint8_t mask = port_bitmask_fn_ ? port_bitmask_fn_() : 0;
          if (interrupt_pending_ || mask != 0) {
            interrupt_pending_ = false;
            completion =
                BuildInterruptCompletionLocked(std::move(req), mask, interrupt_actual_.load());
          } else {
            ZX_ASSERT(!pending_request_.has_value());
            pending_request_.emplace(std::move(req));
            in_flight_.store(1, std::memory_order_release);
            park_count_++;
            park_cv_.Broadcast();
          }
        }
      }
      if (completion.has_value() && local_binding.has_value()) {
        std::vector<fendpoint::Completion> batch;
        batch.push_back(std::move(*completion));
        SendCompletions(*local_binding, std::move(batch));
      }
    }
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::optional<fendpoint::Completion> completion;
    zx_status_t status = ZX_OK;
    {
      fbl::AutoLock l(&lock_);
      cancel_all_count_++;
      status = cancel_all_status_.load();
      // A failed CancelAll() leaves the pending request in flight.
      if (status == ZX_OK && pending_request_.has_value()) {
        frequest::Request req = std::move(*pending_request_);
        pending_request_.reset();
        in_flight_.store(0, std::memory_order_release);
        local_binding = binding_ref_;
        completion = std::move(fendpoint::Completion()
                                   .request(std::move(req))
                                   .status(ZX_ERR_CANCELED)
                                   .transfer_size(0));
      }
    }
    if (completion.has_value() && local_binding.has_value()) {
      std::vector<fendpoint::Completion> batch;
      batch.push_back(std::move(*completion));
      SendCompletions(*local_binding, std::move(batch));
    }
    if (status != ZX_OK) {
      completer.Reply(fit::error(status));
      return;
    }
    completer.Reply(fit::ok());
  }

  void DeliverInterrupt(uint8_t mask) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::optional<fendpoint::Completion> completion;
    {
      fbl::AutoLock l(&lock_);
      if (pending_request_.has_value()) {
        frequest::Request req = std::move(*pending_request_);
        pending_request_.reset();
        in_flight_.store(0, std::memory_order_release);
        local_binding = binding_ref_;
        completion = BuildInterruptCompletionLocked(std::move(req), mask, interrupt_actual_.load());
      } else {
        interrupt_pending_ = true;
      }
    }
    if (completion.has_value() && local_binding.has_value()) {
      std::vector<fendpoint::Completion> batch;
      batch.push_back(std::move(*completion));
      SendCompletions(*local_binding, std::move(batch));
    }
  }

  void Unplug() {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::optional<fendpoint::Completion> completion;
    {
      fbl::AutoLock l(&lock_);
      unplugged_ = true;
      if (pending_request_.has_value()) {
        frequest::Request req = std::move(*pending_request_);
        pending_request_.reset();
        in_flight_.store(0, std::memory_order_release);
        local_binding = binding_ref_;
        completion = std::move(fendpoint::Completion()
                                   .request(std::move(req))
                                   .status(ZX_ERR_IO_REFUSED)
                                   .transfer_size(0));
      }
    }
    if (completion.has_value() && local_binding.has_value()) {
      std::vector<fendpoint::Completion> batch;
      batch.push_back(std::move(*completion));
      SendCompletions(*local_binding, std::move(batch));
    }
  }

  std::optional<frequest::Request> TakePendingRequest() {
    fbl::AutoLock l(&lock_);
    if (!pending_request_.has_value()) {
      return std::nullopt;
    }
    std::optional<frequest::Request> req = std::move(pending_request_);
    pending_request_.reset();
    in_flight_.store(0, std::memory_order_release);
    return req;
  }

  void WriteVmo(uint64_t vmo_id, size_t offset, cpp20::span<const uint8_t> data) {
    fbl::AutoLock l(&lock_);
    auto it = vmos_.find(vmo_id);
    ZX_ASSERT(it != vmos_.end());
    ZX_ASSERT(offset <= it->second.size && data.size() <= it->second.size - offset);
    if (data.empty()) {
      return;
    }
    auto* dst = reinterpret_cast<uint8_t*>(it->second.addr + offset);
    memcpy(dst, data.data(), data.size());
    ZX_ASSERT(zx_cache_flush(dst, data.size(), ZX_CACHE_FLUSH_DATA) == ZX_OK);
  }

  void SendCustomCompletions(std::vector<fendpoint::Completion> completions) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      fbl::AutoLock l(&lock_);
      local_binding = binding_ref_;
    }
    if (local_binding.has_value()) {
      SendCompletions(*local_binding, std::move(completions));
    }
  }

  void SetCancelAllStatus(zx_status_t status) { cancel_all_status_.store(status); }
  void SetRegisterVmosMode(RegisterVmosMode mode) { register_vmos_mode_.store(mode); }
  void SetInterruptActual(size_t actual) { interrupt_actual_.store(actual); }

  void SetQueueHook(InterruptQueueHook hook) {
    std::shared_ptr<const InterruptQueueHook> wrapped =
        hook ? std::make_shared<const InterruptQueueHook>(std::move(hook)) : nullptr;
    {
      fbl::AutoLock l(&lock_);
      std::swap(queue_hook_, wrapped);
    }
  }

  uint32_t cancel_all_count() const { return cancel_all_count_.load(); }
  uint32_t queue_count() const { return queue_count_.load(); }
  uint32_t invalid_request_count() const { return invalid_request_count_.load(); }
  int32_t in_flight() const { return in_flight_.load(std::memory_order_acquire); }

  uint32_t park_count() {
    fbl::AutoLock l(&lock_);
    return park_count_;
  }

  uint32_t WaitForParked(uint32_t target_count = 1) {
    fbl::AutoLock l(&lock_);
    while (park_count_ < target_count) {
      park_cv_.Wait(&lock_);
    }
    return park_count_;
  }

 private:
  struct MappedVmo {
    zx::vmo vmo;
    zx_vaddr_t addr = 0;
    size_t size = 0;

    MappedVmo() = default;
    MappedVmo(zx::vmo v, zx_vaddr_t a, size_t s) : vmo(std::move(v)), addr(a), size(s) {}
    ~MappedVmo() {
      if (addr != 0) {
        zx::vmar::root_self()->unmap(addr, size);
      }
    }
    MappedVmo(const MappedVmo&) = delete;
    MappedVmo& operator=(const MappedVmo&) = delete;
    MappedVmo(MappedVmo&& other) noexcept
        : vmo(std::move(other.vmo)), addr(other.addr), size(other.size) {
      other.addr = 0;
      other.size = 0;
    }
    MappedVmo& operator=(MappedVmo&& other) noexcept {
      if (this != &other) {
        if (addr != 0) {
          zx::vmar::root_self()->unmap(addr, size);
        }
        vmo = std::move(other.vmo);
        addr = other.addr;
        size = other.size;
        other.addr = 0;
        other.size = 0;
      }
      return *this;
    }
  };

  static void SendCompletions(const fidl::ServerBindingRef<fendpoint::Endpoint>& binding,
                              std::vector<fendpoint::Completion> completions) {
    fit::result<fidl::OneWayError> result =
        fidl::SendEvent(binding)->OnCompletion(std::move(completions));
    if (result.is_error() && result.error_value().status() != ZX_ERR_PEER_CLOSED &&
        result.error_value().status() != ZX_ERR_CANCELED) {
      ZX_PANIC("Unexpected OnCompletion send error: %s",
               result.error_value().FormatDescription().c_str());
    }
  }

  void ValidateRequestLocked(const frequest::Request& req) __TA_REQUIRES(lock_) {
    if (!req.data().has_value() || req.data()->size() != 1 || !req.information().has_value() ||
        !req.information()->interrupt().has_value() || req.defer_completion().value_or(false)) {
      invalid_request_count_++;
      return;
    }
    const frequest::BufferRegion& region = req.data()->at(0);
    if (!region.vmo_id().has_value() || !vmos_.contains(*region.vmo_id()) ||
        !region.offset().has_value() || *region.offset() != 0 || !region.size().has_value() ||
        *region.size() != expected_max_packet_) {
      invalid_request_count_++;
    }
  }

  fendpoint::Completion BuildInterruptCompletionLocked(frequest::Request req, uint8_t mask,
                                                       size_t actual) __TA_REQUIRES(lock_) {
    if (actual > 0 && req.data().has_value() && !req.data()->empty() &&
        req.data()->at(0).vmo_id().has_value()) {
      auto it = vmos_.find(*req.data()->at(0).vmo_id());
      if (it != vmos_.end()) {
        const size_t offset = static_cast<size_t>(req.data()->at(0).offset().value_or(0));
        if (offset < it->second.size) {
          const size_t write_len = std::min(actual, it->second.size - offset);
          auto* dst = reinterpret_cast<uint8_t*>(it->second.addr + offset);
          dst[0] = mask;
          if (write_len > 1) {
            memset(dst + 1, 0, write_len - 1);
          }
          ZX_ASSERT(zx_cache_flush(dst, write_len, ZX_CACHE_FLUSH_DATA) == ZX_OK);
        }
      }
    }
    return std::move(
        fendpoint::Completion().request(std::move(req)).status(ZX_OK).transfer_size(actual));
  }

  std::atomic<uint32_t> cancel_all_count_ = 0;
  std::atomic<uint32_t> queue_count_ = 0;
  std::atomic<uint32_t> invalid_request_count_ = 0;
  std::atomic<int32_t> in_flight_ = 0;
  std::atomic<zx_status_t> cancel_all_status_ = ZX_OK;
  std::atomic<RegisterVmosMode> register_vmos_mode_ = RegisterVmosMode::kNormal;
  std::atomic<size_t> interrupt_actual_ = 1;

  fbl::Mutex lock_;
  fbl::ConditionVariable park_cv_ __TA_GUARDED(lock_);
  uint32_t park_count_ __TA_GUARDED(lock_) = 0;
  fit::function<uint8_t()> port_bitmask_fn_ __TA_GUARDED(lock_);
  std::shared_ptr<const InterruptQueueHook> queue_hook_ __TA_GUARDED(lock_);
  std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding_ref_ __TA_GUARDED(lock_);
  zx_handle_t server_handle_ __TA_GUARDED(lock_) = ZX_HANDLE_INVALID;
  uint64_t binding_generation_ __TA_GUARDED(lock_) = 0;
  size_t expected_max_packet_ __TA_GUARDED(lock_) = 0;
  std::map<uint64_t, MappedVmo> vmos_ __TA_GUARDED(lock_);
  std::optional<frequest::Request> pending_request_ __TA_GUARDED(lock_);
  bool interrupt_pending_ __TA_GUARDED(lock_) = false;
  bool unplugged_ __TA_GUARDED(lock_) = false;
  bool closed_ __TA_GUARDED(lock_) = false;
};

class FakeUsbServer : public fidl::Server<fusb::Usb> {
 public:
  struct Handlers {
    fit::function<fdescriptor::UsbSpeed()> get_device_speed;
    fit::function<zx::result<std::vector<uint8_t>>()> get_descriptors;
    fit::function<zx::result<std::vector<uint8_t>>(const fdescriptor::UsbSetup&, zx_duration_t,
                                                   const std::vector<uint8_t>&)>
        control_transfer;
    fit::function<zx_status_t(const fdescriptor::UsbEndpointDescriptor&,
                              const fdescriptor::UsbSsEpCompDescriptor&, bool)>
        enable_endpoint;
  };

  FakeUsbServer(std::shared_ptr<FakeInterruptEndpoint> endpoint, Handlers handlers)
      : endpoint_(std::move(endpoint)), handlers_(std::move(handlers)) {}

  fidl::ProtocolHandler<fusb::Usb> CreateHandler(async_dispatcher_t* dispatcher) {
    dispatcher_ = dispatcher;
    return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  void Bind(async_dispatcher_t* dispatcher, fidl::ServerEnd<fusb::Usb> server) {
    dispatcher_ = dispatcher;
    bindings_.AddBinding(dispatcher, std::move(server), this, fidl::kIgnoreBindingClosure);
  }

  void SetExpectedEndpoint(uint8_t ep_addr, size_t max_packet) {
    expected_endpoint_.store(ep_addr);
    expected_max_packet_.store(max_packet);
  }

  void SetConnectStatus(zx_status_t status) { connect_status_.store(status); }

  void SetCloseOnGetDeviceSpeed(bool close) { close_on_get_device_speed_.store(close); }

  uint8_t last_connected_endpoint() const { return last_connected_endpoint_.load(); }
  uint32_t invalid_connect_endpoint_count() const { return invalid_connect_endpoint_count_.load(); }

  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override {
    const uint8_t ep_addr = request.ep_addr();
    last_connected_endpoint_.store(ep_addr);
    const uint8_t expected_ep = expected_endpoint_.load();
    if (expected_ep == 0 || ep_addr != expected_ep) {
      invalid_connect_endpoint_count_++;
      completer.Reply(fit::error(ZX_ERR_NOT_FOUND));
      return;
    }
    if (zx_status_t status = connect_status_.load(); status != ZX_OK) {
      completer.Reply(fit::error(status));
      return;
    }
    endpoint_->Bind(dispatcher_, std::move(request.ep()), expected_max_packet_.load());
    completer.Reply(fit::ok());
  }

  void GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) override {
    if (close_on_get_device_speed_.load()) {
      completer.Close(ZX_ERR_PEER_CLOSED);
      return;
    }
    completer.Reply(handlers_.get_device_speed());
  }
  void GetDeviceId(GetDeviceIdCompleter::Sync& completer) override { completer.Reply(0); }
  void GetDeviceDescriptor(GetDeviceDescriptorCompleter::Sync& completer) override {
    completer.Reply(fdescriptor::UsbDeviceDescriptor{});
  }
  void GetConfigurationDescriptor(GetConfigurationDescriptorRequest& request,
                                  GetConfigurationDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
    zx::result<std::vector<uint8_t>> result = handlers_.get_descriptors();
    if (result.is_error()) {
      completer.Reply(fit::error(result.error_value()));
      return;
    }
    completer.Reply(fit::ok(fusb::UsbGetDescriptorsResponse{{.descriptors = std::move(*result)}}));
  }
  void GetStringDescriptor(GetStringDescriptorRequest& request,
                           GetStringDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override { completer.Reply(0); }
  void SetConfiguration(SetConfigurationRequest& request,
                        SetConfigurationCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override {
    zx::result<std::vector<uint8_t>> result =
        handlers_.control_transfer(request.setup(), request.timeout_ns(), request.write_data());
    if (result.is_error()) {
      completer.Reply(fit::error(result.error_value()));
      return;
    }
    completer.Reply(fit::ok(fusb::UsbControlTransferResponse{{.read_data = std::move(*result)}}));
  }
  void EnableEndpoint(EnableEndpointRequest& request,
                      EnableEndpointCompleter::Sync& completer) override {
    zx_status_t status =
        handlers_.enable_endpoint(request.ep_desc(), request.ss_com_desc(), request.enable());
    if (status != ZX_OK) {
      completer.Reply(fit::error(status));
      return;
    }
    completer.Reply(fit::ok());
  }
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override { completer.Reply(0); }
  void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                          GetMaxTransferSizeCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fusb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  std::shared_ptr<FakeInterruptEndpoint> endpoint_;
  Handlers handlers_;
  async_dispatcher_t* dispatcher_ = nullptr;
  fidl::ServerBindingGroup<fusb::Usb> bindings_;
  std::atomic<uint8_t> expected_endpoint_ = 0;
  std::atomic<size_t> expected_max_packet_ = 0;
  std::atomic<zx_status_t> connect_status_ = ZX_OK;
  std::atomic<bool> close_on_get_device_speed_ = false;
  std::atomic<uint8_t> last_connected_endpoint_ = 0;
  std::atomic<uint32_t> invalid_connect_endpoint_count_ = 0;
};

class FakeDevice;
class FakeDevice : public ddk::UsbBusProtocol<FakeDevice> {
 public:
  using RegisterVmosMode = FakeInterruptEndpoint::RegisterVmosMode;
  using SendCompletionFn = FakeInterruptEndpoint::SendCompletionFn;
  using InterruptQueueHook = FakeInterruptEndpoint::InterruptQueueHook;
  using ControlInCallback = fit::function<zx_status_t(
      uint8_t request_type, uint8_t request, uint16_t value, uint16_t index, int64_t timeout,
      uint8_t* out_read_buffer, size_t read_size, size_t* out_read_actual)>;
  using ControlOutCallback = fit::function<zx_status_t(
      uint8_t request_type, uint8_t request, uint16_t value, uint16_t index, int64_t timeout,
      const uint8_t* write_buffer, size_t write_size)>;

  explicit FakeDevice(EmulationMode mode)
      : endpoint_(
            std::make_shared<FakeInterruptEndpoint>([this] { return GeneratePortBitmask(); })),
        usb_server_(
            endpoint_,
            FakeUsbServer::Handlers{
                .get_device_speed = [this] {
                  return static_cast<fdescriptor::UsbSpeed>(emulation_.speed);
                },
                .get_descriptors = [this] { return HandleGetDescriptors(); },
                .control_transfer = [this](const fdescriptor::UsbSetup& setup,
                                           zx_duration_t timeout_ns,
                                           const std::vector<uint8_t>& write_data) {
                  return HandleControlTransfer(setup, timeout_ns, write_data);
                },
                .enable_endpoint = [this](const fdescriptor::UsbEndpointDescriptor& ep_desc,
                                          const fdescriptor::UsbSsEpCompDescriptor& ss_com_desc,
                                          bool enable) {
                  return HandleEnableEndpoint(ep_desc, ss_com_desc, enable);
                },
            }),
        loop_(&kAsyncLoopConfigNeverAttachToThread),
        emulation_(mode) {
    queue_.StartThread(fit::bind_member(this, &FakeDevice::MessageLoop));
    outgoing_synchronous_methods_.StartThread(
        fit::bind_member(this, &FakeDevice::SynchronousDispatchThread));
    outgoing_asynchronous_methods_.StartThread(
        fit::bind_member(this, &FakeDevice::AsyncCompletionThread));
  }

  ~FakeDevice() { endpoint_->Shutdown(); }

  zx::result<> ServeUsbService(async_dispatcher_t* dispatcher,
                               fdf::OutgoingDirectory& to_driver_vfs) {
    return to_driver_vfs.AddService<fusb::UsbService>(fusb::UsbService::InstanceHandler({
        .device = usb_server_.CreateHandler(dispatcher),
    }));
  }

  void BindUsbServer(async_dispatcher_t* dispatcher, fidl::ServerEnd<fusb::Usb> server) {
    usb_server_.Bind(dispatcher, std::move(server));
  }

  void AsyncCompletionThread() {
    while (true) {
      auto message = outgoing_asynchronous_methods_.Wait();
      switch (message->type) {
        case OperationType::kExitEventLoop:
          Complete(std::move(message));
          return;
        default:
          abort();
      }
    }
  }

  void SynchronousDispatchThread() {
    while (true) {
      auto message = outgoing_synchronous_methods_.Wait();
      switch (message->type) {
        case OperationType::kResetPort:
          message->status = ResetPortDispatch(static_cast<uint8_t>(message->port));
          Complete(std::move(message));
          break;
        case OperationType::kExitEventLoop:
          Complete(std::move(message));
          return;
        default:
          abort();
      }
    }
  }

  void MessageLoop() {
    while (true) {
      auto message = queue_.Wait();
      switch (message->type) {
        case OperationType::kResetPort:
          outgoing_synchronous_methods_.Insert(std::move(message));
          break;
        case OperationType::kInitCompleteEvent:
          state_change_queue_.Insert(std::move(message));
          break;
        case OperationType::kConnectDevice:
          ConnectDeviceDispatch(static_cast<uint8_t>(message->port), message->speed);
          Complete(std::move(message));
          break;
        case OperationType::kDisconnectDevice:
          DisconnectDeviceDispatch(static_cast<uint8_t>(message->port));
          Complete(std::move(message));
          break;
        case OperationType::kUsbBusDeviceAdded:
          UsbBusDeviceAddedDispatch(std::move(message));
          break;
        case OperationType::kUsbBusDeviceRemoved:
          UsbBusDeviceRemovedDispatch(std::move(message));
          break;
        case OperationType::kExitEventLoop:
          Complete(std::move(message));
          return;
        case OperationType::kHasOps:
          message->ctx = const_cast<void*>(static_cast<const void*>(ctx_));
          Complete(std::move(message));
          break;
        case OperationType::kInterrupt:
          InterruptDispatch();
          Complete(std::move(message));
          break;
        case OperationType::kUnbindReplied:
        case OperationType::kPowerOnEvent:
          // Invalid within this context
          abort();
          break;
        case OperationType::kResetPending:
          message->port = ResetPendingDispatch(static_cast<uint8_t>(message->port));
          Complete(std::move(message));
          break;
        case OperationType::kSetChildContext:
          SetChildContextDispatch(message->ctx);
          Complete(std::move(message));
          break;
        case OperationType::kUnplug:
          UnplugDispatch();
          Complete(std::move(message));
          break;
        case OperationType::kUsbBusSetHubInterface:
          UsbBusSetHubInterfaceDispatch(std::move(message));
          break;
      }
    }
  }

  void SetChildContextDispatch(void* ctx) { ctx_ = ctx; }

  zx_status_t UsbBusConfigureHub(usb_speed_t speed, const usb_hub_descriptor_t* desc,
                                 bool multi_tt) {
    configure_hub_seq_ = op_seq_.fetch_add(1) + 1;
    if (configure_hub_status_ != ZX_OK) {
      return configure_hub_status_;
    }
    if (desc->b_nbr_ports != emulation_.port_count) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (speed != emulation_.speed) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (multi_tt) {
      return ZX_ERR_INVALID_ARGS;
    }
    return ZX_OK;
  }

  void UsbBusDeviceAddedDispatch(std::unique_ptr<IOEntry> entry) {
    state_change_queue_.Insert(std::move(entry));
  }

  zx_status_t UsbBusDeviceAdded(uint32_t port, usb_speed_t speed) {
    auto entry = MakeSyncEntry(OperationType::kUsbBusDeviceAdded);
    entry->port = port;
    entry->speed = speed;
    return SendMessageSync(std::move(entry))->status;
  }

  void UsbBusDeviceRemovedDispatch(std::unique_ptr<IOEntry> entry) {
    state_change_queue_.Insert(std::move(entry));
  }

  zx_status_t UsbBusDeviceRemoved(uint32_t port) {
    auto entry = MakeSyncEntry(OperationType::kUsbBusDeviceRemoved);
    entry->port = port;
    return SendMessageSync(std::move(entry))->status;
  }

  void UsbBusSetHubInterfaceDispatch(std::unique_ptr<IOEntry> entry) {
    set_hub_interface_seq_ = op_seq_.fetch_add(1) + 1;
    hub_protocol_ = entry->hub_interface;
    entry->status = ZX_OK;
    Complete(std::move(entry));
  }

  zx_status_t UsbBusSetHubInterface(const usb_hub_interface_protocol_t* hub) {
    auto entry = MakeSyncEntry(OperationType::kUsbBusSetHubInterface);
    entry->hub_interface = *hub;
    return SendMessageSync(std::move(entry))->status;
  }

  void UsbBusRequestQueue(usb_request_t* req, const usb_request_complete_callback_t* complete_cb) {
    banjo_bus_request_queue_count_++;
    if (req != nullptr) {
      req->response.status = ZX_ERR_NOT_SUPPORTED;
      req->response.actual = 0;
    }
    if (complete_cb != nullptr && complete_cb->callback != nullptr) {
      complete_cb->callback(complete_cb->ctx, req);
    }
  }

  // FIDL USB protocol handlers
  zx::result<std::vector<uint8_t>> HandleControlTransfer(const fdescriptor::UsbSetup& setup,
                                                         zx_duration_t timeout_ns,
                                                         const std::vector<uint8_t>& write_data) {
    if (usb_request_is_in(setup.bm_request_type())) {
      if (!write_data.empty()) {
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      const size_t read_size = setup.w_length();
      std::vector<uint8_t> buf(read_size);
      size_t actual = 0;
      zx_status_t status = ZX_OK;
      bool handled = false;
      if (synthetic_) {
        fbl::AutoLock l(&callback_mutex_);
        if (control_in_callback_) {
          status =
              (*control_in_callback_)(setup.bm_request_type(), setup.b_request(), setup.w_value(),
                                      setup.w_index(), timeout_ns, buf.data(), read_size, &actual);
          handled = true;
        }
      }
      if (!handled) {
        status = ControlIn(setup.bm_request_type(), setup.b_request(), setup.w_value(),
                           setup.w_index(), timeout_ns, buf.data(), read_size, &actual);
      }
      if (status != ZX_OK) {
        return zx::error(status);
      }
      if (actual > fusb::kMaxControlRequestLen) {
        return zx::error(ZX_ERR_IO_OVERRUN);
      }
      // Preserve actual > read_size so ControlIn overrun tests exercise driver-side rejection.
      buf.resize(actual);
      return zx::ok(std::move(buf));
    }

    if (write_data.size() != setup.w_length()) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    const uint8_t* write_ptr = write_data.empty() ? nullptr : write_data.data();
    zx_status_t status = ZX_OK;
    bool handled = false;
    if (synthetic_) {
      fbl::AutoLock l(&callback_mutex_);
      if (control_out_callback_) {
        status =
            (*control_out_callback_)(setup.bm_request_type(), setup.b_request(), setup.w_value(),
                                     setup.w_index(), timeout_ns, write_ptr, write_data.size());
        handled = true;
      }
    }
    if (!handled) {
      status = ControlOut(setup.bm_request_type(), setup.b_request(), setup.w_value(),
                          setup.w_index(), timeout_ns, write_ptr, write_data.size());
    }
    if (status != ZX_OK) {
      return zx::error(status);
    }
    return zx::ok(std::vector<uint8_t>{});
  }

  uint8_t GeneratePortBitmask() {
    uint8_t mask = 0;
    size_t i = 1;
    for (auto& port : port_status_) {
      if (port.GetStatus().w_port_change) {
        mask |= (1 << i);
      }
      i++;
    }
    return mask;
  }

  zx_status_t ControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                         int64_t timeout, const void* write_buffer, size_t write_size) {
    enum class Opcode : uint16_t {
      SetFeature = 0x323,
      ClearFeature = 0x123,
      ClearTtBuffer = 0x823,
    };
    auto request_opcode = static_cast<Opcode>(request_type | (request << 8));
    switch (request_opcode) {
      case Opcode::ClearTtBuffer: {
        fbl::AutoLock l(&trace_mutex_);
        clear_tt_buffer_calls_.push_back(ClearTtBufferCall{.value = value, .index = index});
        return ZX_OK;
      }
      case Opcode::SetFeature: {
        switch (value) {
          case USB_FEATURE_PORT_POWER: {
            if ((index != power_on_expected_) || (index > emulation_.port_count)) {
              return ZX_ERR_INVALID_ARGS;
            }
            if (power_on_seq_ == 0) {
              power_on_seq_ = op_seq_.fetch_add(1) + 1;
            }
            port_status_[index - 1].SetBit(PortStatusBit::kPower);
            power_on_expected_++;
            if (power_on_expected_ > emulation_.port_count) {
              auto msg = std::make_unique<IOEntry>(nullptr, OperationType::kPowerOnEvent);
              state_change_queue_.Insert(std::move(msg));
            }
            InterruptDispatch();
            return ZX_OK;
          } break;
          case USB_FEATURE_PORT_RESET: {
            port_reset_count_++;
            if (zx_status_t status = next_port_reset_status_.exchange(ZX_OK); status != ZX_OK) {
              return status;
            }
            if (disconnect_on_next_port_reset_.exchange(false)) {
              DisconnectDeviceDispatch(static_cast<uint8_t>(index - 1));
              InterruptDispatch();
              return ZX_OK;
            }
            if (port_status_[index - 1].CheckBit(PortStatusBit::kConnected)) {
              switch (next_port_reset_mode_.exchange(PortResetMode::kImmediateEnable)) {
                case PortResetMode::kImmediateEnable:
                  port_status_[index - 1].CompleteReset();
                  break;
                case PortResetMode::kStayResetting:
                  port_status_[index - 1].StartReset();
                  return ZX_OK;
                case PortResetMode::kAbortToDisabled:
                  port_status_[index - 1].AbortResetToDisabled();
                  break;
              }
            } else {
              port_status_[index - 1].SetBit(PortStatusBit::kReset);
            }
            InterruptDispatch();
            return ZX_OK;
          } break;
        }
      } break;
      case Opcode::ClearFeature: {
        switch (value) {
          case USB_FEATURE_PORT_ENABLE:
            clear_port_enable_count_++;
            if (emulation_.speed == fdescriptor::UsbSpeed::kSuper ||
                emulation_.speed == fdescriptor::UsbSpeed::kEnhancedSuper) {
              return ZX_ERR_IO_REFUSED;
            }
            port_status_[index - 1].ClearBit(PortStatusBit::kEnabled);
            port_status_[index - 1].ClearFeature(PortStatusBit::kEnabled);
            return ZX_OK;
          case USB_FEATURE_C_PORT_CONNECTION:
            port_status_[index - 1].ClearFeature(PortStatusBit::kConnected);
            return ZX_OK;
          case USB_FEATURE_C_PORT_ENABLE:
            port_status_[index - 1].ClearFeature(PortStatusBit::kEnabled);
            return ZX_OK;
          case USB_FEATURE_C_PORT_SUSPEND:
            port_status_[index - 1].ClearFeature(PortStatusBit::kSuspended);
            return ZX_OK;
          case USB_FEATURE_C_PORT_OVER_CURRENT:
            port_status_[index - 1].ClearFeature(PortStatusBit::kOvercurrent);
            return ZX_OK;
          case USB_FEATURE_C_PORT_RESET:
            port_status_[index - 1].ClearFeature(PortStatusBit::kReset);
            return ZX_OK;
          case USB_C_BH_PORT_RESET:
            port_status_[index - 1].ClearFeature(PortStatusBit::kBHPortReset);
            return ZX_OK;
          case USB_FEATURE_C_PORT_LINK_STATE:
            port_status_[index - 1].ClearFeature(PortStatusBit::kLinkState);
            return ZX_OK;
          case USB_FEATURE_C_PORT_CONFIG_ERROR:
            port_status_[index - 1].ClearFeature(PortStatusBit::kConfigError);
            return ZX_OK;
        }
      } break;
    }
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t ControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                        int64_t timeout, void* out_read_buffer, size_t read_size,
                        size_t* out_read_actual) {
    enum class Opcode : uint16_t {
      GetClassDescriptor = 0x6A0,
      GetStandardDescriptor = 0x680,
      GetPortStatus = 0xA3,
    };

    auto request_opcode = static_cast<Opcode>(request_type | (request << 8));

    switch (request_opcode) {
      case Opcode::GetClassDescriptor: {
        // Type field
        switch (value >> 8) {
          case fidl::ToUnderlying(fdescriptor::DescriptorType::kHubSuperSpeed):
            if (emulation_.speed != fdescriptor::UsbSpeed::kSuper) {
              break;
            }
            __FALLTHROUGH;
          case fidl::ToUnderlying(fdescriptor::DescriptorType::kHub):
            if (read_size < emulation_.secondary_descriptor.size()) {
              return ZX_ERR_BUFFER_TOO_SMALL;
            }
            // Fetch secondary hub descriptor
            memcpy(out_read_buffer, emulation_.secondary_descriptor.data(),
                   emulation_.secondary_descriptor.size());
            *out_read_actual = emulation_.secondary_descriptor.size();
            return ZX_OK;
        }
      } break;
      case Opcode::GetStandardDescriptor: {
        switch (usb_descriptor_type_from_w_value(value)) {
          case fdescriptor::DescriptorType::kDevice: {
            if (read_size < emulation_.device_descriptor.size()) {
              return ZX_ERR_BUFFER_TOO_SMALL;
            }
            memcpy(out_read_buffer, emulation_.device_descriptor.data(),
                   emulation_.device_descriptor.size());
            *out_read_actual = emulation_.device_descriptor.size();
          }
            return ZX_OK;
          default:
            break;
        }
      } break;
      case Opcode::GetPortStatus: {
        get_port_status_count_++;
        if (zx_status_t status = get_port_status_status_.load(); status != ZX_OK) {
          return status;
        }
        auto status = port_status_[index - 1].GetStatus();
        if (read_size < sizeof(status)) {
          return ZX_ERR_BUFFER_TOO_SMALL;
        }
        memcpy(out_read_buffer, &status, sizeof(status));
        *out_read_actual = sizeof(status);
        return ZX_OK;
      } break;
    }
    return ZX_ERR_NOT_SUPPORTED;
  }

  struct ClearTtBufferCall {
    uint16_t value;
    uint16_t index;
  };

  zx_status_t HandleEnableEndpoint(const fdescriptor::UsbEndpointDescriptor& ep_desc,
                                   const fdescriptor::UsbSsEpCompDescriptor& ss_com_desc,
                                   bool enable) {
    constexpr uint8_t kReservedMask = 0x70u;
    const uint8_t ep_addr = ep_desc.b_endpoint_address();
    const uint8_t ep_num = ep_addr & 0x7fu;
    if (ep_num == 0 || ep_num > 15 || (ep_addr & kReservedMask) != 0 ||
        ep_desc.b_length() < sizeof(usb_endpoint_info_descriptor_t) ||
        ep_desc.b_descriptor_type() != fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint)) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (!enable) {
      if (ep_addr != interrupt_endpoint_.load()) {
        return ZX_ERR_INVALID_ARGS;
      }
      disable_endpoint_count_++;
      interrupt_endpoint_enabled_ = false;
      return ZX_OK;
    }
    enable_endpoint_seq_ = op_seq_.fetch_add(1) + 1;
    if (enable_endpoint_status_ != ZX_OK) {
      return enable_endpoint_status_;
    }
    interrupt_endpoint_ = ep_addr;
    interrupt_endpoint_enabled_ = true;
    usb_server_.SetExpectedEndpoint(ep_addr, usb_ep_max_packet(ep_desc));
    {
      fbl::AutoLock l(&trace_mutex_);
      if (ss_com_desc.b_length() >= sizeof(usb_ss_ep_comp_descriptor_info_t) &&
          ss_com_desc.b_descriptor_type() ==
              fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion)) {
        enabled_ss_companion_ = ss_com_desc;
      } else {
        enabled_ss_companion_ = std::nullopt;
      }
    }
    return ZX_OK;
  }

  zx::result<std::vector<uint8_t>> HandleGetDescriptors() {
    if (zx_status_t status = get_descriptors_status_.load(); status != ZX_OK) {
      return zx::error(status);
    }
    const auto desc = descriptor_override_.value_or(emulation_.descriptor);
    return zx::ok(std::vector<uint8_t>(desc.begin(), desc.end()));
  }

  usb_hub::UsbHubDevice* device() { return static_cast<usb_hub::UsbHubDevice*>(ctx_); }

  zx_status_t GetProtocol(uint32_t proto, void* protocol) {
    switch (proto) {
      case ZX_PROTOCOL_USB_BUS: {
        auto bus_proto = static_cast<usb_bus_protocol_t*>(protocol);
        bus_proto->ctx = this;
        bus_proto->ops = &usb_bus_protocol_ops_;
      }
        return ZX_OK;
      default:
        return ZX_ERR_PROTOCOL_NOT_SUPPORTED;
    }
  }

  void ConnectDeviceDispatch(uint8_t port, usb_speed_t speed) {
    // We use zero-based indexing for ports, USB uses 1-based indexing.
    if (speed == fdescriptor::UsbSpeed::kHigh) {
      port_status_[port].SetBit(PortStatusBit::kHighSpeed);
    }
    if (speed == fdescriptor::UsbSpeed::kLow) {
      port_status_[port].SetBit(PortStatusBit::kLowSpeed);
    }
    port_status_[port].SetBit(PortStatusBit::kConnected);
  }

  void DisconnectDeviceDispatch(uint8_t port) {
    port_status_[port].ClearBit(PortStatusBit::kConnected);
    port_status_[port].ClearBit(PortStatusBit::kEnabled);
    port_status_[port].ClearBit(PortStatusBit::kReset);
  }

  zx_status_t ResetPortDispatch(uint8_t port) {
    return hub_protocol_.ops->reset_port(hub_protocol_.ctx, port + 1);
  }

  bool ResetPendingDispatch(uint8_t port) {
    return port_status_[port].CheckBit(PortStatusBit::kReset);
  }

  void InterruptDispatch() { endpoint_->DeliverInterrupt(GeneratePortBitmask()); }

  void UnplugDispatch() { endpoint_->Unplug(); }

  void SetSynthetic(bool synthetic) { synthetic_ = synthetic; }

  bool IsSynthetic() const { return synthetic_; }

  void SendMessage(std::unique_ptr<IOEntry> entry) { queue_.Insert(std::move(entry)); }

  std::unique_ptr<IOEntry> SendMessageSync(std::unique_ptr<IOEntry> entry) {
    IOQueue sync_queue;
    entry->complete_queue = &sync_queue;
    queue_.Insert(std::move(entry));
    return sync_queue.Wait();
  }

  bool HasOps() {
    auto entry = SendMessageSync(MakeSyncEntry(OperationType::kHasOps));
    return entry->ctx;
  }

  void ConnectDevice(uint8_t port, usb_speed_t speed) {
    auto message = MakeSyncEntry(OperationType::kConnectDevice);
    message->port = port;
    message->speed = speed;
    SendMessageSync(std::move(message));
  }

  void Interrupt() { SendMessageSync(MakeSyncEntry(OperationType::kInterrupt)); }

  void Unplug() { SendMessageSync(MakeSyncEntry(OperationType::kUnplug)); }

  void SetChildContext(void* ctx) {
    auto entry = MakeSyncEntry(OperationType::kSetChildContext);
    entry->ctx = ctx;
    SendMessageSync(std::move(entry));
  }

  zx_status_t ResetPort(uint8_t port) {
    auto message = MakeSyncEntry(OperationType::kResetPort);
    message->port = port;
    message = SendMessageSync(std::move(message));
    return message->status;
  }

  bool ResetPending(uint8_t port) {
    auto message = MakeSyncEntry(OperationType::kResetPending);
    message->port = port;
    message = SendMessageSync(std::move(message));
    return message->port;
  }

  void InitComplete() { queue_.Insert(MakeSyncEntry(OperationType::kInitCompleteEvent)); }

  void NotifyRemoved() {
    auto entry = MakeSyncEntry(OperationType::kUnbindReplied);
    state_change_queue_.Insert(std::move(entry));
  }

  void DisconnectDevice(uint8_t port) {
    auto message = MakeSyncEntry(OperationType::kDisconnectDevice);
    message->port = port;
    SendMessageSync(std::move(message));
  }

  IOQueue& GetStateChangeQueue() { return state_change_queue_; }

  void SetControlInCallback(ControlInCallback callback) {
    ZX_ASSERT(synthetic_);
    fbl::AutoLock l(&callback_mutex_);
    control_in_callback_ = std::move(callback);
  }

  void SetControlOutCallback(ControlOutCallback callback) {
    ZX_ASSERT(synthetic_);
    fbl::AutoLock l(&callback_mutex_);
    control_out_callback_ = std::move(callback);
  }

  void SetServeUsbService(bool serve) { serve_usb_service_ = serve; }
  bool serve_usb_service() const { return serve_usb_service_.load(); }

  void SetConnectToEndpointStatus(zx_status_t status) { usb_server_.SetConnectStatus(status); }

  void SetGetDescriptorsStatus(zx_status_t status) { get_descriptors_status_ = status; }

  void SetCloseOnGetDeviceSpeed(bool close) { usb_server_.SetCloseOnGetDeviceSpeed(close); }

  void SetRegisterVmosMode(RegisterVmosMode mode) { endpoint_->SetRegisterVmosMode(mode); }

  void CloseInterruptEndpoint(std::optional<zx_status_t> epitaph = std::nullopt) {
    endpoint_->CloseBinding(epitaph);
  }

  std::optional<frequest::Request> TakePendingInterruptRequest() {
    return endpoint_->TakePendingRequest();
  }

  void WriteInterruptVmo(uint64_t vmo_id, size_t offset, cpp20::span<const uint8_t> data) {
    endpoint_->WriteVmo(vmo_id, offset, data);
  }

  void SendInterruptCompletions(std::vector<fendpoint::Completion> completions) {
    endpoint_->SendCustomCompletions(std::move(completions));
  }

  void SetConfigureHubStatus(zx_status_t status) { configure_hub_status_ = status; }

  void SetEnableEndpointStatus(zx_status_t status) { enable_endpoint_status_ = status; }

  void SetCancelAllStatus(zx_status_t status) { endpoint_->SetCancelAllStatus(status); }

  // Sets the status returned by GetPortStatus control transfers.
  void SetGetPortStatusStatus(zx_status_t status) { get_port_status_status_ = status; }

  // Sets the status returned by the next USB_FEATURE_PORT_RESET transfer only.
  void SetNextPortResetStatus(zx_status_t status) { next_port_reset_status_ = status; }

  // Simulates a port disconnect inside the next USB_FEATURE_PORT_RESET
  // transfer instead of enabling the port.
  void SetDisconnectOnNextPortReset(bool disconnect) {
    disconnect_on_next_port_reset_ = disconnect;
  }

  enum class PortResetMode : uint8_t {
    kImmediateEnable,
    kStayResetting,
    kAbortToDisabled,
  };

  // Controls how the next PORT_RESET on a connected port transitions status.
  void SetNextPortResetMode(PortResetMode mode) { next_port_reset_mode_ = mode; }

  // Completes a port reset previously held in kStayResetting. Callers trigger
  // Interrupt() or InterruptAndWaitUntilParked() to deliver the change.
  void CompletePortReset(uint8_t port) { port_status_[port].CompleteReset(); }

  // Sets the length that completed interrupt requests report.
  void SetInterruptActual(size_t actual) { endpoint_->SetInterruptActual(actual); }

  void SetInterruptQueueHook(InterruptQueueHook hook) { endpoint_->SetQueueHook(std::move(hook)); }

  void SetDescriptorOverride(cpp20::span<const uint8_t> descriptor) {
    descriptor_override_ = descriptor;
  }

  uint32_t set_hub_interface_seq() const { return set_hub_interface_seq_.load(); }
  uint32_t configure_hub_seq() const { return configure_hub_seq_.load(); }
  uint32_t enable_endpoint_seq() const { return enable_endpoint_seq_.load(); }
  uint32_t power_on_seq() const { return power_on_seq_.load(); }
  uint32_t cancel_all_count() const { return endpoint_->cancel_all_count(); }
  uint32_t interrupt_queue_count() const { return endpoint_->queue_count(); }
  uint32_t invalid_interrupt_request_count() const { return endpoint_->invalid_request_count(); }
  uint8_t last_connected_endpoint() const { return usb_server_.last_connected_endpoint(); }
  uint32_t invalid_connect_endpoint_count() const {
    return usb_server_.invalid_connect_endpoint_count();
  }
  uint32_t disable_endpoint_count() const { return disable_endpoint_count_.load(); }
  bool interrupt_endpoint_enabled() const { return interrupt_endpoint_enabled_.load(); }
  uint32_t banjo_bus_request_queue_count() const { return banjo_bus_request_queue_count_.load(); }
  uint32_t get_port_status_count() const { return get_port_status_count_.load(); }
  uint32_t port_reset_count() const { return port_reset_count_.load(); }
  // Queued interrupt requests not yet handed to their completion callback.
  int32_t interrupt_requests_in_flight() const { return endpoint_->in_flight(); }
  uint32_t interrupt_park_count() const { return endpoint_->park_count(); }
  // Waits until at least `target_count` interrupt requests have been parked
  // and returns the observed count.
  uint32_t WaitForInterruptParked(uint32_t target_count = 1) {
    return endpoint_->WaitForParked(target_count);
  }
  uint32_t clear_port_enable_count() const { return clear_port_enable_count_.load(); }
  uint8_t interrupt_endpoint() const { return interrupt_endpoint_.load(); }
  std::optional<fdescriptor::UsbSsEpCompDescriptor> enabled_ss_companion() {
    fbl::AutoLock l(&trace_mutex_);
    return enabled_ss_companion_;
  }

  bool PortEnabled(uint8_t port) { return port_status_[port].CheckBit(PortStatusBit::kEnabled); }

  uint16_t PortChangeMask(uint8_t port) { return port_status_[port].GetStatus().w_port_change; }

  std::vector<ClearTtBufferCall> GetClearTtBufferCalls() {
    fbl::AutoLock l(&trace_mutex_);
    return clear_tt_buffer_calls_;
  }

 private:
  std::atomic<uint32_t> op_seq_ = 0;
  std::atomic<uint32_t> set_hub_interface_seq_ = 0;
  std::atomic<uint32_t> configure_hub_seq_ = 0;
  std::atomic<uint32_t> enable_endpoint_seq_ = 0;
  std::atomic<uint32_t> power_on_seq_ = 0;
  std::atomic<uint32_t> disable_endpoint_count_ = 0;
  std::atomic<bool> interrupt_endpoint_enabled_ = false;
  std::atomic<bool> serve_usb_service_ = true;
  std::atomic<uint32_t> banjo_bus_request_queue_count_ = 0;
  std::atomic<uint32_t> clear_port_enable_count_ = 0;
  std::atomic<zx_status_t> configure_hub_status_ = ZX_OK;
  std::atomic<zx_status_t> enable_endpoint_status_ = ZX_OK;
  std::atomic<zx_status_t> get_descriptors_status_ = ZX_OK;
  std::atomic<zx_status_t> get_port_status_status_ = ZX_OK;
  std::atomic<zx_status_t> next_port_reset_status_ = ZX_OK;
  std::atomic<bool> disconnect_on_next_port_reset_ = false;
  std::atomic<PortResetMode> next_port_reset_mode_ = PortResetMode::kImmediateEnable;
  std::atomic<uint32_t> get_port_status_count_ = 0;
  std::atomic<uint32_t> port_reset_count_ = 0;
  std::shared_ptr<FakeInterruptEndpoint> endpoint_;
  FakeUsbServer usb_server_;
  std::optional<cpp20::span<const uint8_t>> descriptor_override_;
  fbl::Mutex trace_mutex_;
  std::optional<fdescriptor::UsbSsEpCompDescriptor> enabled_ss_companion_
      __TA_GUARDED(trace_mutex_);
  std::vector<ClearTtBufferCall> clear_tt_buffer_calls_ __TA_GUARDED(trace_mutex_);
  fbl::Mutex callback_mutex_;
  // State change queue which is read from by a test
  IOQueue state_change_queue_;
  // Incoming request queue
  IOQueue queue_;
  // Queue for outgoing synchronous method invocations
  IOQueue outgoing_synchronous_methods_;
  // Queue for outgoing calls to async methods.
  IOQueue outgoing_asynchronous_methods_;
  // Indicates whether or not this test is synthetic.
  // Thread-safety: Must only be written during object construction.
  // May be read safely from any thread.
  bool synthetic_ = false;
  async::Loop loop_;
  fit::function<zx_status_t(uint32_t, usb_speed_t)> connect_callback_;
  // Whether or not power on is expected (simulated hardware register)
  uint8_t power_on_expected_ = 1;
  // Port status (simulated hardware register)
  PortStatus port_status_[7];
  // Interrupt endpoint set by HandleEnableEndpoint
  std::atomic<uint8_t> interrupt_endpoint_ = 0;
  void* ctx_;
  EmulationMetadata emulation_;
  usb_hub_interface_protocol_t hub_protocol_;
  std::optional<ControlInCallback> control_in_callback_ __TA_GUARDED(callback_mutex_);
  std::optional<ControlOutCallback> control_out_callback_ __TA_GUARDED(callback_mutex_);
};

#endif  // SRC_DEVICES_USB_DRIVERS_USB_HUB_FAKE_DEVICE_H_
