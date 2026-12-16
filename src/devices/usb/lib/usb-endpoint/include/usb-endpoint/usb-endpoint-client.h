// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_USB_ENDPOINT_CLIENT_H_
#define SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_USB_ENDPOINT_CLIENT_H_

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>

#include <condition_variable>
#include <cstddef>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <thread>
#include <vector>

#include <usb/request-fidl.h>

namespace usb {

namespace internal {

// EndpointClientBase is self contained helps manage common functionality for the client side of
// `fuchsia_hardware_usb_endpoint::Endpoint` without needing any references outside.
// EndpointClientBase should only be inherited by EndpointClient and should not be used
// independently. One of the largest uses of EndpointClientBase is managing mapped VMOs.
class EndpointClientBase {
 public:
  explicit EndpointClientBase(usb::EndpointType ep_type) : ep_type_(ep_type) {}
  // Upon destruction, EndpointClientBase ensures that all allocated requests have been freed and
  // unmaps VMOs.
  ~EndpointClientBase();

  // Only allow access to client_. Generally this should only be used to call GetInfo, CancelAll,
  // or client().wire()->QueueRequests() for caller-managed non-pool requests; prefer
  // QueueRequest/QueueRequests/QueueFreeRequest for pool requests so failed sends recycle requests
  // back into the pool, and RegisterVmos/UnregisterVmos are managed by AddRequests/DeleteRequest.
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint>& operator->() { return client_; }
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint>& client() { return client_; }

  // Helper functions that manage access to the request pool. Buffer regions of a request will be
  // mapped upon addition to the pool. Note that all functions specified in EndpointClient expect
  // that the requests have been previously mapped and the mapped addresses are saved and managed
  // by EndpointClient.
  size_t AddRequests(size_t req_count, size_t size) __TA_EXCLUDES(mutex_);
  std::optional<usb::FidlRequest> GetRequest() { return free_reqs_.Get(); }
  void PutRequest(usb::FidlRequest&& request) { free_reqs_.Put(std::move(request)); }

  // Removes and unmaps all requests currently in the free pool and unregisters their VMOs with the
  // endpoint server in batches of at most `kVmoVectorMax`. Requests currently in flight (not in the
  // free pool) are unaffected. Mappings still held through a live `usb::MappedVmo` stay mapped
  // until the last owner releases them. When unbound or after `Close()` initiates teardown, server
  // VMO unregistration is skipped (relying on server unbind to reclaim VMOs) and `ZX_OK` is
  // returned.
  zx_status_t DeleteFreeRequests() __TA_EXCLUDES(mutex_);

  // Queues `requests` on the endpoint via the wire client. All requests must originate from
  // `GetRequest()`, because if `client_` is unbound or the one-way FIDL send fails, all requests
  // are returned to `free_reqs_` via `PutRequest()`. Callers managing their own non-pool requests
  // should use `client().wire()->QueueRequests()` instead.
  // Note: because `Endpoint::QueueRequests` is one-way, FIDL intentionally reports
  // `ZX_ERR_PEER_CLOSED` as `ZX_OK`; observe `SetOnUnbind()` to handle peer closure.
  fidl::OneWayStatus QueueRequests(
      fidl::VectorView<fuchsia_hardware_usb_request::wire::Request> requests);
  fidl::OneWayStatus QueueRequests(std::span<usb::FidlRequest> requests);
  fidl::OneWayStatus QueueRequests(std::vector<usb::FidlRequest>&& requests) {
    return QueueRequests(std::span<usb::FidlRequest>(requests));
  }
  fidl::OneWayStatus QueueRequest(usb::FidlRequest&& request) {
    return QueueRequests(std::span<usb::FidlRequest>(&request, 1));
  }

  // Pops a free request from `free_reqs_`, invokes `prepare(usb::FidlRequest&)`, and queues it via
  // `QueueRequest()`. Returns `ZX_ERR_SHOULD_WAIT` if no free request is available. If `prepare`
  // fails or `QueueRequest()` fails, the request is automatically returned to `free_reqs_`.
  template <typename PrepareFn>
  zx::result<> QueueFreeRequest(PrepareFn&& prepare) {
    std::optional<usb::FidlRequest> req = GetRequest();
    if (!req.has_value()) {
      return zx::error(ZX_ERR_SHOULD_WAIT);
    }
    if (zx::result<> prep_status = prepare(*req); prep_status.is_error()) {
      PutRequest(std::move(*req));
      return prep_status;
    }
    fidl::OneWayStatus status = QueueRequest(std::move(*req));
    if (!status.ok()) {
      return zx::error(status.status());
    }
    return zx::ok();
  }

  // Pops a free request from `free_reqs_` and queues it directly via `QueueRequest()`.
  // Returns `ZX_ERR_SHOULD_WAIT` if no free request is available. On queue failure, the request is
  // automatically returned to `free_reqs_`.
  zx::result<> QueueFreeRequest() {
    return QueueFreeRequest([](usb::FidlRequest&) { return zx::ok(); });
  }
  bool RequestsFull() { return free_reqs_.Full(); }
  bool RequestsEmpty() { return free_reqs_.Empty(); }
  size_t GetInFlightCount() { return free_reqs_.GetInFlightCount(); }
  size_t GetTotalCount() { return free_reqs_.GetTotalCount(); }
  std::pair<size_t, size_t> GetPoolCounts() { return free_reqs_.GetPoolCounts(); }
  // Helper function that deletes a request from the pool. If this function is not called when
  // deleting a request from the pool, it will stay mapped (and registered) until the endpoint is
  // destructed. Mappings of the request's VMOs that are still held through a usb::MappedVmo from
  // GetMapped() or GetMappedRegion() are unmapped once the last such usb::MappedVmo is released.
  zx_status_t DeleteRequest(usb::FidlRequest&& request) __TA_REQUIRES(mutex_);

  std::mutex& mutex() __TA_RETURN_CAPABILITY(mutex_) { return mutex_; }

  // Returns a callback that resolves a registered VMO ID to this client's mapping of that VMO, for
  // use with the usb::FidlRequest copy and cache helpers. The returned usb::MappedVmo::owner keeps
  // the mapping alive until it is released, so a concurrent DeleteRequest(), Close(), Init()
  // rebinding, or destruction of this client cannot unmap memory that a caller is still accessing.
  // The callback captures |this|, so it must not be invoked after this client has been destroyed.
  constexpr auto GetMapped() {
    return [this](fuchsia_hardware_usb_request::VmoId vmo_id) {
      std::lock_guard<std::mutex> _(mutex_);
      return get_mapped(vmo_id);
    };
  }

  // Returns this client's mapping of buffer region |idx| of |request|. `addr` is the address of the
  // region's `offset` within its VMO mapping, and `size` is the number of mapped bytes from `addr`
  // to the end of the VMO (the region's `size` field is not applied). Returns std::nullopt if the
  // region has no vmo_id, its VMO is not mapped by this client, or its offset is at or beyond the
  // end of the VMO. The returned usb::MappedVmo::owner keeps the VMO mapped, so hold the returned
  // value for as long as `addr` is accessed.
  [[nodiscard]] std::optional<usb::MappedVmo> GetMappedRegion(
      const fuchsia_hardware_usb_request::Request& request, size_t idx) __TA_EXCLUDES(mutex_) {
    if (!request.data().has_value() || idx >= request.data()->size()) {
      return std::nullopt;
    }
    const fuchsia_hardware_usb_request::BufferRegion& region = request.data()->at(idx);
    if (!region.vmo_id().has_value()) {
      return std::nullopt;
    }
    zx::result<usb::MappedVmo> mapped = zx::error(ZX_ERR_NOT_FOUND);
    {
      std::lock_guard<std::mutex> _(mutex_);
      mapped = get_mapped(*region.vmo_id());
    }
    if (mapped.is_error()) {
      return std::nullopt;
    }
    const size_t offset = region.offset().value_or(0);
    zx_vaddr_t addr;
    if (offset >= mapped->size || __builtin_add_overflow(mapped->addr, offset, &addr)) {
      return std::nullopt;
    }
    mapped->addr = addr;
    mapped->size -= offset;
    return std::move(mapped.value());
  }

 protected:
  // Unmaps free requests and initiates asynchronous teardown of |client_|. Called by
  // EndpointClient::Close() while holding |mutex()| after callbacks have been disabled and drained.
  zx_status_t CloseBaseLocked() __TA_REQUIRES(mutex_);

  // Replaces any existing FIDL client (draining and unmapping stale free requests when rebinding),
  // resets the single-shot teardown flag, and binds |client_| while holding |mutex()|. Returns any
  // displaced SharedClient so the caller can destroy it after releasing |mutex()|.
  [[nodiscard]] fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> BindClientLocked(
      fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> client_end,
      async_dispatcher_t* dispatcher,
      fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint>* event_handler,
      fidl::AnyTeardownObserver teardown_observer, bool drain_existing) __TA_REQUIRES(mutex_);

 private:
  // Owns the VMAR mapping of one registered VMO. Defined in usb-endpoint-client.cc.
  struct MappedVmoEntry;

  // Unmaps and removes all requests currently in |free_reqs_|.
  zx_status_t UnmapFreeRequestsLocked() __TA_REQUIRES(mutex_);

  // Drains all requests currently in |free_reqs_|, erasing their entries from |vmo_mapped_addrs_|
  // and returning both the VMO IDs to unregister and the extracted mapping owners to drop outside
  // |mutex_|.
  std::pair<std::vector<uint64_t>, std::vector<std::shared_ptr<MappedVmoEntry>>>
  DrainFreeRequestsLocked(zx_status_t* unmap_status) __TA_REQUIRES(mutex_);

  // Synchronously unregisters |vmo_ids| on |client| in chunks of at most `kVmoVectorMax`.
  // Callers should clone |client_| under |mutex_| and invoke this without holding |mutex_|.
  static zx_status_t UnregisterVmosSync(
      const fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint>& client,
      std::span<const uint64_t> vmo_ids);

  // Registers vmo_count VMOs with size vmo_size. Maps these VMOs and inserts corresponding requests
  // into the free_reqs_ pool. Returns the number of VMOs successfully registered. Called by
  // AddRequests.
  size_t RegisterVmos(size_t vmo_count, size_t vmo_size) __TA_EXCLUDES(mutex_);

  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client_;

  std::mutex mutex_;

  // Removes the mapping of |buffer|'s VMO from |vmo_mapped_addrs_|. The VMO is unmapped once every
  // usb::MappedVmo previously returned for it by get_mapped() has also been released.
  zx_status_t Unmap(const fuchsia_hardware_usb_request::BufferRegion& buffer) __TA_REQUIRES(mutex_);

  // Gets the mapping of |vmo_id|. The returned usb::MappedVmo::owner keeps the VMO mapped while it
  // is held.
  zx::result<usb::MappedVmo> get_mapped(fuchsia_hardware_usb_request::VmoId vmo_id)
      __TA_REQUIRES(mutex_);

  const usb::EndpointType ep_type_;

  // free_reqs_: Free request pool with buffer field filled out for VMO and VMO_IDs. Other fields
  // should be taken as uninitialized and may contain remnants of its previous lifetime.
  usb::FidlRequestPool free_reqs_;

  // vmo_mapped_addrs_: maps vmo_id to the shared mapping of that VMO. Unmap() and destruction drop
  // the map's reference; the VMO is unmapped when the last reference, including any held by an
  // in-flight usb::MappedVmo, is released.
  std::map<uint64_t, std::shared_ptr<MappedVmoEntry>> vmo_mapped_addrs_ __TA_GUARDED(mutex_);

  // Ensures CloseBaseLocked() invokes client_.AsyncTeardown() at most once.
  bool teardown_initiated_ __TA_GUARDED(mutex_) = false;

  // Incremented under |mutex_| whenever |client_| is closed or rebound so in-flight
  // RegisterVmos() batches from a prior binding do not publish VMOs after Close() or Init().
  uint64_t binding_generation_ __TA_GUARDED(mutex_) = 0;

  // Internal buffer_id counter used to produce unique buffer_ids for `RegisterVmos`.
  std::atomic_uint32_t buffer_id_ = 0;
};

}  // namespace internal

// EndpointClient helps manage common functionality for the client side of
// `fuchsia_hardware_usb_endpoint::Endpoint`. Most notably, EndpointClient binds a client to make
// calls such as `QueueRequest` and `RegisterVmos` and manages an internal
// `fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint>` to handle `OnCompletion`
// events. EndpointClient is templated on `DeviceType` which should have a `void
// (std::vector<fuchsia_hardware_usb_endpoint::Completion>)` function, which will be called for
// each completion event received. All other common functionality implemented by EndpointClient is
// described in detail in the `EndpointClientBase` class, which EndpointClient inherits from.
//
// Thread safety and lifetime:
//   `~EndpointClient()` and `Close()` stop future callbacks and wait for any in-flight
//   `OnCompletion` or `on_unbind` callback on another thread to finish before unmapping VMOs.
//   A VMO mapping obtained through `GetMapped()` or `GetMappedRegion()` additionally stays mapped
//   until the returned `usb::MappedVmo` is released, even if `DeleteRequest()`, `Close()`,
//   `Init()` rebinding, or `~EndpointClient()` runs concurrently.
//   However, when `EndpointClient` is a member of `DeviceType`, `~DeviceType()` and any members
//   declared after `EndpointClient` are destroyed before `~EndpointClient()` runs. Callers that
//   bind `EndpointClient` to a separate dispatcher must therefore stop/drain that dispatcher (or
//   call `Close()`) before destroying `DeviceType` state accessed by callbacks.
//
// Example Usage:
//   class SampleDeviceType {
//    public:
//    private:
//     void RequestComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
//
//     usb::EndpointClient<SampleDeviceType> ep_{usb::EndpointType::BULK, this,
//                                               std::mem_fn(&SampleDeviceType::RequestComplete)};
//   };
template <class DeviceType>
class EndpointClient : public internal::EndpointClientBase {
 public:
  using OnCompletionFuncType =
      std::__mem_fn<void (DeviceType::*)(std::vector<fuchsia_hardware_usb_endpoint::Completion>)>;

  EndpointClient(usb::EndpointType ep_type, DeviceType* device, OnCompletionFuncType on_completion)
      : internal::EndpointClientBase(ep_type),
        device_(device),
        on_completion_(on_completion),
        event_handler_(std::make_shared<EventHandler>(device, on_completion)) {}

  ~EndpointClient() { DisableAllCallbacks(); }

  // Init is templated on `ProtocolType`, which declares `ConnectToEndpoint(uint8_t ep_addr,
  // fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>)`--either `fuchsia_hardware_usb::Usb`
  // or `fuchsia_hardware_usb_function::UsbFunction`. Init creates a connection between the server
  // side endpoint and binds the client side to a co-owned event handler.
  template <typename ProtocolType>
  zx_status_t Init(uint8_t ep_addr, fidl::ClientEnd<ProtocolType>& client,
                   async_dispatcher_t* dispatcher) __TA_EXCLUDES(mutex());

  zx_status_t Init(fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> client_end,
                   async_dispatcher_t* dispatcher) __TA_EXCLUDES(mutex()) {
    if (!client_end.is_valid() || dispatcher == nullptr) {
      FDF_LOG(ERROR, "Invalid endpoint client_end or dispatcher!");
      return ZX_ERR_INVALID_ARGS;
    }
    std::shared_ptr<EventHandler> new_handler;
    std::vector<std::shared_ptr<EventHandler>> handlers_to_drain;
    bool replaced_binding = false;
    {
      std::scoped_lock lock(state_mutex_);
      if (destroying_) {
        return ZX_ERR_BAD_STATE;
      }
      if (!event_handler_->TryMarkBound()) {
        draining_handlers_.push_back(std::move(event_handler_));
        event_handler_ = std::make_shared<EventHandler>(device_, on_completion_, /*bound=*/true);
        replaced_binding = true;
      }
      new_handler = event_handler_;
      handlers_to_drain = draining_handlers_;
    }
    if (!handlers_to_drain.empty()) {
      DrainHandlers(handlers_to_drain);
      PruneDrainingHandlers();
    }
    // Commit binding under mutex() -> state_mutex_ so concurrent Init() and Close() calls
    // linearize atomically and never bind |client_| to a superseded or deactivated handler.
    fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> old_client;
    {
      std::scoped_lock base_lock(mutex());
      std::scoped_lock state_lock(state_mutex_);
      if (destroying_) {
        return ZX_ERR_BAD_STATE;
      }
      if (event_handler_ != new_handler || !new_handler->IsActive()) {
        return ZX_ERR_CANCELED;
      }
      EventHandler* raw_handler = new_handler.get();
      old_client = BindClientLocked(std::move(client_end), dispatcher, raw_handler,
                                    fidl::ShareUntilTeardown(std::move(new_handler)),
                                    /*drain_existing=*/replaced_binding);
    }
    return ZX_OK;
  }

  // Stops future callbacks, waits for any in-flight callback on another thread to complete,
  // unmaps free requests, and initiates asynchronous teardown of the FIDL client.
  zx_status_t Close() __TA_EXCLUDES(mutex()) {
    while (true) {
      std::vector<std::shared_ptr<EventHandler>> handlers_to_drain;
      fit::callback<void(fidl::UnbindInfo)> cleared_unbind;
      {
        std::scoped_lock lock(state_mutex_);
        if (destroying_) {
          handlers_to_drain = draining_handlers_;
          handlers_to_drain.push_back(event_handler_);
        } else if (event_handler_->IsBound()) {
          draining_handlers_.push_back(std::move(event_handler_));
          event_handler_ = std::make_shared<EventHandler>(device_, on_completion_);
          handlers_to_drain = draining_handlers_;
        } else {
          cleared_unbind = event_handler_->TakeOnUnbind();
          handlers_to_drain = draining_handlers_;
        }
      }
      cleared_unbind = nullptr;
      if (!handlers_to_drain.empty()) {
        DrainHandlers(handlers_to_drain);
        PruneDrainingHandlers();
      }
      // Re-check under mutex() -> state_mutex_ that no new binding appeared and no draining
      // handler still has an in-flight callback on another thread before unmapping VMOs and
      // tearing down |client_|.
      zx_status_t status = ZX_OK;
      bool done = false;
      {
        std::scoped_lock base_lock(mutex());
        std::scoped_lock state_lock(state_mutex_);
        if (destroying_) {
          if (AllDrainedForCurrentThreadLocked(/*include_current=*/true)) {
            status = CloseBaseLocked();
            done = true;
          }
        } else if (!event_handler_->IsBound() &&
                   AllDrainedForCurrentThreadLocked(/*include_current=*/false)) {
          cleared_unbind = event_handler_->TakeOnUnbind();
          status = CloseBaseLocked();
          done = true;
        }
      }
      cleared_unbind = nullptr;
      if (done) {
        return status;
      }
    }
  }

  // Sets a callback to be executed once when the endpoint's FIDL channel unbinds
  // (e.g. peer closed, cancelled). The callback is one-shot.
  void SetOnUnbind(std::nullptr_t) { SetOnUnbind(fit::callback<void(fidl::UnbindInfo)>{}); }

  void SetOnUnbind(fit::callback<void(fidl::UnbindInfo)> callback) {
    std::shared_ptr<EventHandler> handler;
    {
      std::scoped_lock lock(state_mutex_);
      if (!destroying_) {
        handler = event_handler_;
      }
    }
    if (handler) {
      handler->SetOnUnbind(std::move(callback));
    }
  }

  void SetOnUnbind(fit::closure callback) {
    if (!callback) {
      SetOnUnbind(fit::callback<void(fidl::UnbindInfo)>{});
      return;
    }
    SetOnUnbind([cb = std::move(callback)](fidl::UnbindInfo) mutable { cb(); });
  }

 private:
  class EventHandler : public fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint> {
   public:
    EventHandler(DeviceType* dev, OnCompletionFuncType cb, bool bound = false)
        : bound_(bound), device_(dev), on_completion_(cb) {}

    // OnCompletion: handles completed requests by calling on_completion for each batch completed.
    void OnCompletion(
        fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) override {
      CallbackGuard guard = EnterCallback();
      if (!guard) {
        return;
      }
      on_completion_(device_, std::move(event.completion()));
    }

    void on_fidl_error(fidl::UnbindInfo error) override {
      fit::callback<void(fidl::UnbindInfo)> unbind_cb;
      CallbackGuard guard = EnterCallback(&unbind_cb);
      if (!guard) {
        return;
      }
      if (error.is_user_initiated() || error.is_peer_closed() ||
          error.status() == ZX_ERR_CANCELED) {
        FDF_LOG(DEBUG, "on_fidl_error: %s", error.FormatDescription().c_str());
      } else {
        FDF_LOG(ERROR, "on_fidl_error: %s", error.FormatDescription().c_str());
      }
      if (unbind_cb) {
        unbind_cb(error);
      }
    }

    void SetOnUnbind(fit::callback<void(fidl::UnbindInfo)> callback) {
      fit::callback<void(fidl::UnbindInfo)> old_callback;
      {
        std::scoped_lock lock(mutex_);
        old_callback = std::move(on_unbind_);
        if (active_) {
          on_unbind_ = std::move(callback);
        }
      }
    }

    bool TryMarkBound() {
      std::scoped_lock lock(mutex_);
      if (!active_ || bound_) {
        return false;
      }
      bound_ = true;
      return true;
    }

    bool IsActive() {
      std::scoped_lock lock(mutex_);
      return active_;
    }

    bool IsBound() {
      std::scoped_lock lock(mutex_);
      return bound_;
    }

    bool IsDrained() {
      std::scoped_lock lock(mutex_);
      return !active_ && in_flight_callbacks_ == 0;
    }

    bool IsDrainedForCurrentThread() {
      std::scoped_lock lock(mutex_);
      return !active_ &&
             (in_flight_callbacks_ == 0 || callback_thread_ == std::this_thread::get_id());
    }

    fit::callback<void(fidl::UnbindInfo)> TakeOnUnbind() {
      std::scoped_lock lock(mutex_);
      return std::move(on_unbind_);
    }

    void Deactivate() {
      fit::callback<void(fidl::UnbindInfo)> old_unbind;
      {
        std::scoped_lock lock(mutex_);
        active_ = false;
        old_unbind = std::move(on_unbind_);
      }
    }

    void WaitForInFlightCallbacks() {
      std::scoped_lock lock(mutex_);
      const std::thread::id self = std::this_thread::get_id();
      while (in_flight_callbacks_ > 0 && callback_thread_ != self) {
        cv_.wait(mutex_);
      }
    }

   private:
    class CallbackGuard {
     public:
      explicit CallbackGuard(EventHandler* handler) : handler_(handler) {}
      ~CallbackGuard() {
        if (handler_ != nullptr) {
          handler_->FinishCallback();
        }
      }
      explicit operator bool() const { return handler_ != nullptr; }

      CallbackGuard(const CallbackGuard&) = delete;
      CallbackGuard& operator=(const CallbackGuard&) = delete;

     private:
      EventHandler* handler_;
    };

    CallbackGuard EnterCallback(fit::callback<void(fidl::UnbindInfo)>* take_unbind = nullptr) {
      std::scoped_lock lock(mutex_);
      if (!active_) {
        return CallbackGuard(nullptr);
      }
      ZX_DEBUG_ASSERT(in_flight_callbacks_ == 0);
      in_flight_callbacks_++;
      callback_thread_ = std::this_thread::get_id();
      if (take_unbind != nullptr) {
        *take_unbind = std::move(on_unbind_);
      }
      return CallbackGuard(this);
    }

    void FinishCallback() {
      std::scoped_lock lock(mutex_);
      if (--in_flight_callbacks_ == 0) {
        callback_thread_.reset();
        if (!active_) {
          cv_.notify_all();
        }
      }
    }

    std::mutex mutex_;
    // condition_variable_any allows waiting while holding a plain scoped_lock on |mutex_|,
    // which Clang's thread-safety analysis understands.
    std::condition_variable_any cv_;
    bool active_ __TA_GUARDED(mutex_) = true;
    bool bound_ __TA_GUARDED(mutex_) = false;
    size_t in_flight_callbacks_ __TA_GUARDED(mutex_) = 0;
    std::optional<std::thread::id> callback_thread_ __TA_GUARDED(mutex_);
    DeviceType* const device_;
    const OnCompletionFuncType on_completion_;
    fit::callback<void(fidl::UnbindInfo)> on_unbind_ __TA_GUARDED(mutex_);
  };

  static void DrainHandlers(const std::vector<std::shared_ptr<EventHandler>>& handlers) {
    for (const auto& handler : handlers) {
      handler->Deactivate();
    }
    for (const auto& handler : handlers) {
      handler->WaitForInFlightCallbacks();
    }
  }

  void PruneDrainingHandlers() {
    std::vector<std::shared_ptr<EventHandler>> completed;
    {
      std::scoped_lock lock(state_mutex_);
      for (auto it = draining_handlers_.begin(); it != draining_handlers_.end();) {
        if ((*it)->IsDrained()) {
          completed.push_back(std::move(*it));
          it = draining_handlers_.erase(it);
        } else {
          ++it;
        }
      }
    }
  }

  bool AllDrainedForCurrentThreadLocked(bool include_current) __TA_REQUIRES(state_mutex_) {
    for (const auto& handler : draining_handlers_) {
      if (!handler->IsDrainedForCurrentThread()) {
        return false;
      }
    }
    return !include_current || event_handler_->IsDrainedForCurrentThread();
  }

  void DisableAllCallbacks() {
    std::vector<std::shared_ptr<EventHandler>> handlers;
    {
      std::scoped_lock lock(state_mutex_);
      destroying_ = true;
      handlers = draining_handlers_;
      handlers.push_back(event_handler_);
    }
    DrainHandlers(handlers);
  }

  DeviceType* const device_;
  const OnCompletionFuncType on_completion_;
  std::mutex state_mutex_;
  bool destroying_ __TA_GUARDED(state_mutex_) = false;
  std::shared_ptr<EventHandler> event_handler_ __TA_GUARDED(state_mutex_);
  std::vector<std::shared_ptr<EventHandler>> draining_handlers_ __TA_GUARDED(state_mutex_);
};

template <class DeviceType>
template <typename ProtocolType>
zx_status_t EndpointClient<DeviceType>::Init(uint8_t ep_addr, fidl::ClientEnd<ProtocolType>& client,
                                             async_dispatcher_t* dispatcher) {
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  if (endpoints.is_error()) {
    FDF_LOG(ERROR, "Creating endpoint error: %s", zx_status_get_string(endpoints.status_value()));
    return endpoints.status_value();
  }
  auto result = fidl::Call(client)->ConnectToEndpoint({ep_addr, std::move(endpoints->server)});
  if (result.is_error()) {
    FDF_LOG(ERROR, "ConnectToEndpoint failed =: %s",
            result.error_value().FormatDescription().c_str());
    return result.error_value().is_framework_error()
               ? result.error_value().framework_error().status()
               : ZX_ERR_INTERNAL;
  }
  return Init(std::move(endpoints->client), dispatcher);
}

}  // namespace usb

#endif  // SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_USB_ENDPOINT_CLIENT_H_
