// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_USB_ENDPOINT_SERVER_H_
#define SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_USB_ENDPOINT_SERVER_H_

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/io-buffer/phys-iter.h>
#include <lib/zx/eventpair.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <utility>
#include <vector>

#include <usb/request-cpp.h>
#include <usb/request-fidl.h>

namespace usb {

using RequestVariant = std::variant<usb::BorrowedRequest<void>, usb::FidlRequest>;

enum class ScatterGatherSupport {
  kSupported,
  kUnsupported,
};

// EndpointServer is a wrapper around fidl::Server<fuchsia_hardware_usb_endpoint::Endpoint> that
// implements common functionality surrounding registering and unregistering VMOs, completing
// requests, etc.
class EndpointServer : public fidl::Server<fuchsia_hardware_usb_endpoint::Endpoint> {
 public:
  // Per-endpoint VMO registration quotas. These cap BTI-pinned physical memory against unbounded
  // client allocations while leaving headroom above high-throughput bulk endpoint rings (for
  // example, 16 x 64 KiB = 1 MiB) up to the 64-VMO registration limit.
  static constexpr size_t kMaxRegisteredVmos = 64;
  static constexpr uint64_t kMaxRegisteredVmoSize = 4ULL * 1024 * 1024;
  static constexpr uint64_t kMaxTotalPinnedBytes = 4ULL * 1024 * 1024;

  EndpointServer(const zx::bti& bti, uint8_t ep_addr, ScatterGatherSupport sg_support)
      : bti_(bti), ep_addr_(ep_addr), sg_support_(sg_support) {}
  // Must run on the synchronized dispatcher (or after dispatcher shutdown) so destruction does not
  // race with in-flight FIDL handlers or OnUnbound() callbacks; once destroyed there,
  // ~EndpointServer() invalidates any remaining active proxy and unbinds binding_ref_, so pending
  // async teardown tasks return without dereferencing |this|.
  virtual ~EndpointServer();

  // Connects to the EndpointServer. Asserts that |server_end| is valid and no active binding
  // exists. Prefer TryConnect() in production drivers to handle errors cleanly.
  void Connect(async_dispatcher_t* dispatcher,
               fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end);

  // Binds |server_end| on |dispatcher|. Returns ZX_ERR_INVALID_ARGS if |server_end| is invalid, or
  // ZX_ERR_ALREADY_BOUND if an active binding already exists. Controller implementations
  // supporting endpoint handoff must call Disconnect() and cancel/drain in-flight hardware
  // transfers before reconnecting, and call UnpinDeferredVmos() once hardware DMA is idle (either
  // before reconnecting or afterward once any remaining quarantine clears). Must be serialized on
  // the same synchronized dispatcher as Endpoint FIDL handlers and OnUnbound().
  [[nodiscard]] zx_status_t TryConnect(
      async_dispatcher_t* dispatcher,
      fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end);

  // Closes any active client connection with |close_epitaph|, suppresses its asynchronous
  // OnUnbound callback, and moves registered VMOs to the deferred-unpin list. The caller is
  // responsible for canceling active hardware transfers, waiting for hardware DMA to drain, and
  // calling UnpinDeferredVmos() once idle. Must be serialized on the same synchronized dispatcher
  // as Endpoint FIDL handlers and OnUnbound().
  void Disconnect(zx_status_t close_epitaph = ZX_ERR_CANCELED);

  // Unpins only VMOs that were retired by a previous session or deferred during UnregisterVmos()
  // until hardware DMA is idle. Synchronized internally by |lock_| and safe to call from any
  // thread while this EndpointServer remains alive, provided hardware DMA for all
  // retired/unregistered VMOs has drained.
  void UnpinDeferredVmos();

  // Retires any active binding (suppressing asynchronous OnUnbound(), matching
  // ~EndpointServer()), discards queued completions, resets
  // total_pinned_bytes_ to zero, and transfers ownership of all registered,
  // deferred-unpin, and live unregistered-in-flight VMO pins and mappings
  // without unpinning or unmapping them, so teardown can quarantine client DMA
  // buffers until hardware halts. Dropping the returned tokens destroys each
  // RegisteredVmo and calls zx_pmt_unpin(), so callers must retain them until
  // hardware DMA has halted, and must not reuse this endpoint via Connect() or
  // TryConnect() while quarantined tokens remain pinned.
  //
  // Must be serialized on the synchronized FIDL dispatcher (immediately before
  // destruction or after Disconnect()) or called after dispatcher shutdown,
  // with no concurrent UnpinDeferredVmos(). Calling after dispatcher shutdown
  // only preserves registered/deferred VMOs if any active binding was already
  // retired via Disconnect() or deferred by HasPendingRequests() (otherwise
  // dispatcher shutdown synchronously runs OnUnbound(), which unmaps and unpins
  // both containers).
  [[nodiscard]] std::vector<std::shared_ptr<const void>> TakePinnedVmosForQuarantine();

  bool IsBound() const {
    std::scoped_lock lock(lock_);
    return binding_ref_.has_value();
  }

  bool HasDeferredUnpinVmos() const {
    std::scoped_lock lock(lock_);
    return !deferred_unpin_vmos_.empty();
  }

  uint64_t GetTotalPinnedBytes() const;

  // fuchsia_hardware_usb_new.Endpoint protocol implementation.
  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) final;
  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) final;

  // Completes a request.
  void RequestComplete(zx_status_t status, size_t actual, RequestVariant request,
                       std::optional<zx::eventpair> wake_lease = std::nullopt);

  // Gets all the iterators for a request.
  zx::result<std::vector<io_buffer::PhysIter>> get_iter(RequestVariant& req,
                                                        size_t max_length) const;

  zx::result<usb::MappedVmo> GetMapped(fuchsia_hardware_usb_request::VmoId vmo_id) const;

  const zx::bti& bti() { return bti_; }
  uint8_t ep_addr() const { return ep_addr_; }
  ScatterGatherSupport scatter_gather_support() const { return sg_support_; }

  struct VmoInfo {
    uint64_t id;
    uint64_t size;
  };

  // Gets information about all registered VMOs (ID and size in bytes).
  std::vector<VmoInfo> GetRegisteredVmosInfo() const {
    std::lock_guard<std::mutex> lock(lock_);
    std::vector<VmoInfo> info;
    for (const auto& [id, vmo] : registered_vmos_) {
      info.push_back({id, vmo->size});
    }
    return info;
  }

 protected:
  // OnUnbound: May be overwritten. If not overwritten, unregisters VMOs.
  virtual void OnUnbound(fidl::UnbindInfo info,
                         fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end);

  // Returns true if the controller still has in-flight hardware transfers that may access
  // registered VMOs. Invoked without |lock_| held on the synchronized dispatcher during
  // UnregisterVmos() and OnUnbound().
  virtual bool HasPendingRequests() const { return false; }

 private:
  class BindingProxy;
  class ScopedUnbinding;
  struct RegisteredVmo;
  void BindServerLocked(async_dispatcher_t* dispatcher,
                        fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end)
      __TA_REQUIRES(lock_);
  void RetireActiveBindingLocked() __TA_REQUIRES(lock_);
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>>
  TakeActiveBindingLocked(zx_status_t close_epitaph) __TA_REQUIRES(lock_);
  bool IsOriginActiveLocked(uint64_t origin_generation) const __TA_REQUIRES(lock_);
  void PruneExpiredInFlightVmosLocked() const __TA_REQUIRES(lock_);
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding_ref_
      __TA_GUARDED(lock_);
  std::shared_ptr<BindingProxy> active_proxy_ __TA_GUARDED(lock_);
  uint64_t binding_generation_ __TA_GUARDED(lock_) = 0;
  uint64_t initial_generation_ __TA_GUARDED(lock_) = 0;
  const zx::bti& bti_;
  uint8_t ep_addr_;
  ScatterGatherSupport sg_support_;

  // completions_: Holds on to request completions that are completed, but have not been replied to
  // due to  defer_completion == true.
  std::vector<fuchsia_hardware_usb_endpoint::Completion> completions_ __TA_GUARDED(lock_);

  struct RegisteredVmo {
    RegisteredVmo(zx_handle_t pmt, uint64_t* phys_list, size_t phys_count, uint64_t size,
                  zx_vaddr_t virt_addr, size_t mapped_size, uint64_t pinned_size)
        : pmt(pmt),
          phys_list(phys_list),
          phys_count(phys_count),
          size(size),
          virt_addr(virt_addr),
          mapped_size(mapped_size),
          pinned_size(pinned_size) {}
    ~RegisteredVmo();
    RegisteredVmo(const RegisteredVmo&) = delete;
    RegisteredVmo& operator=(const RegisteredVmo&) = delete;

    zx_handle_t pmt = ZX_HANDLE_INVALID;
    uint64_t* phys_list = nullptr;
    size_t phys_count = 0;
    uint64_t size = 0;
    zx_vaddr_t virt_addr = 0;
    size_t mapped_size = 0;
    uint64_t pinned_size = 0;
  };
  // registered_vmos_: All pre-registered VMOs registered through RegisterVmos(). Mapping from
  // vmo_id to RegisteredVmo.
  std::map<fuchsia_hardware_usb_request::VmoId, std::shared_ptr<RegisteredVmo>> registered_vmos_
      __TA_GUARDED(lock_);
  std::vector<std::pair<fuchsia_hardware_usb_request::VmoId, std::shared_ptr<RegisteredVmo>>>
      deferred_unpin_vmos_ __TA_GUARDED(lock_);
  mutable std::vector<std::pair<fuchsia_hardware_usb_request::VmoId, std::weak_ptr<RegisteredVmo>>>
      unregistered_in_flight_vmos_ __TA_GUARDED(lock_);
  uint64_t total_pinned_bytes_ __TA_GUARDED(lock_) = 0;

  uint64_t GetTotalPinnedBytesLocked() const __TA_REQUIRES(lock_);

  void RecordInFlightVmosLocked() __TA_REQUIRES(lock_);
  void QuarantineRegisteredVmosLocked() __TA_REQUIRES(lock_);

  mutable std::mutex lock_;
};

}  // namespace usb

#endif  // SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_USB_ENDPOINT_SERVER_H_
