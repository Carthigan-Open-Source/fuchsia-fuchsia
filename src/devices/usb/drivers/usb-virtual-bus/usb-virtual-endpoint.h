// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_VIRTUAL_BUS_USB_VIRTUAL_ENDPOINT_H_
#define SRC_DEVICES_USB_DRIVERS_USB_VIRTUAL_BUS_USB_VIRTUAL_ENDPOINT_H_

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/async/cpp/task.h>

#include <map>
#include <memory>
#include <optional>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <usb/request-cpp.h>
#include <usb/request-fidl.h>

namespace usb_virtual_bus {

static constexpr uint8_t IN_EP_START = 17;
// For mapping b_endpoint_address value to/from index in range 0 - 31.
// OUT endpoints are in range 1 - 15, IN endpoints are in range 17 - 31.
static inline uint8_t EpAddressToIndex(uint8_t addr) {
  return static_cast<uint8_t>(((addr) & 0xF) | (((addr) & 0x80) >> 3));
}

using Request = usb::BorrowedRequest<void>;
using RequestVariant = std::variant<Request, usb::FidlRequest>;

class UsbVirtualEp;
class UsbEpServer : public fidl::Server<fuchsia_hardware_usb_endpoint::Endpoint> {
 public:
  UsbEpServer(UsbVirtualEp* ep, bool is_host) : ep_(ep), is_host_(is_host) {}
  ~UsbEpServer() { ZX_ASSERT(pending_reqs_.empty() && halted_reqs_.empty()); }

  fbl::Mutex& lock() __TA_RETURN_CAPABILITY(lock_) { return lock_; }

  zx_status_t Connect(fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end);
  void Disconnect();

  uint64_t connection_generation() {
    fbl::AutoLock lock(&lock_);
    return connection_generation_;
  }

  void QueueRequest(RequestVariant req);
  void CommonCancelAll(zx_status_t status);
  void HoldPreHaltRequests();
  void AbortPreHaltRequests(zx_status_t status);

  void RequestComplete(zx_status_t status, size_t actual, RequestVariant& request);
  zx::result<void*> GetBuffer(RequestVariant& req, size_t min_size = 0) __TA_REQUIRES(lock_);

  struct RegisteredVmo {
    RegisteredVmo(zx_vaddr_t addr, size_t size) : addr(addr), size(size) {}
    ~RegisteredVmo() {
      if (addr != 0 && size != 0) {
        zx_status_t status = zx::vmar::root_self()->unmap(addr, size);
        ZX_DEBUG_ASSERT(status == ZX_OK);
      }
    }
    RegisteredVmo(const RegisteredVmo&) = delete;
    RegisteredVmo& operator=(const RegisteredVmo&) = delete;

    zx_vaddr_t addr = 0;
    size_t size = 0;
  };

  struct CurrentRequest {
    RequestVariant req;
    uint8_t* buffer;  // So that it doesn't have to be recalculated every time
    size_t offset = 0;
    const size_t length;  // So that it doesn't have to be recalculated every time

    uint8_t* ptr() { return buffer + offset; }
    size_t todo() const { return length - offset; }
  };
  std::optional<CurrentRequest> current_req_ __TA_GUARDED(lock_);

  // pending_reqs_: Requests not processed yet.
  std::queue<RequestVariant> pending_reqs_ __TA_GUARDED(lock_);

 private:
  // fuchsia_hardware_usb_new.Endpoint protocol implementation.
  void GetInfo(GetInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override;
  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override;
  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override;
  void CancelAll(CancelAllCompleter::Sync& completer) override;

  std::vector<RequestVariant> DrainRequestsLocked() __TA_REQUIRES(lock_);
  std::shared_ptr<fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>> RetireConnection(
      std::optional<uint64_t> expected_generation);

  UsbVirtualEp* ep_;
  const bool is_host_;
  std::shared_ptr<fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>> binding_
      __TA_GUARDED(lock_);

  // halted_reqs_: Pre-halt device requests held while the endpoint is stalled and aborted with
  // ZX_ERR_IO_REFUSED when the stall is cleared.
  std::vector<RequestVariant> halted_reqs_ __TA_GUARDED(lock_);

  // completions_: Holds on to request completions that are completed, but have not been replied
  // to due to  defer_completion == true.
  std::vector<fuchsia_hardware_usb_endpoint::Completion> completions_ __TA_GUARDED(lock_);

  // registered_vmos_: All pre-registered VMOs registered through RegisterVmos(). Mapping from
  // vmo_id to RegisteredVmo.
  std::map<uint64_t, std::shared_ptr<RegisteredVmo>> registered_vmos_ __TA_GUARDED(lock_);
  uint64_t connection_generation_ __TA_GUARDED(lock_) = 0;

  fbl::Mutex lock_;
};

class UsbVirtualBus;
// This class represents an endpoint on the virtual device.
class UsbVirtualEp {
 public:
  void Init(UsbVirtualBus* bus, uint8_t index) {
    bus_ = bus;
    index_ = index;
  }

  void ProcessRequests();
  void HandleControl(RequestVariant req);
  void SetStall(bool stall);
  void Disable(zx_status_t status);
  void Disconnect(zx_status_t status);
  void PostProcessRequests();

  bool is_control() const { return index_ == 0; }
  bool is_out() const { return index_ > 0 && index_ < IN_EP_START; }
  bool is_in() const { return !is_control() && !is_out(); }
  bool is_stalled() const { return stalled_; }

  UsbVirtualBus* bus() const { return bus_; }
  uint8_t index() const { return index_; }
  uint16_t max_packet_size() const { return max_packet_size_; }
  void set_max_packet_size(uint16_t max_packet_size) { max_packet_size_ = max_packet_size; }
  UsbEpServer& host() { return host_; }
  UsbEpServer& device() { return device_; }

 private:
  UsbVirtualBus* bus_ = nullptr;
  uint8_t index_ = 0;

  uint16_t max_packet_size_ = 0;
  bool stalled_ = false;

  UsbEpServer host_{this, /*is_host=*/true};
  UsbEpServer device_{this, /*is_host=*/false};

  async::TaskClosureMethod<UsbVirtualEp, &UsbVirtualEp::ProcessRequests> process_requests_{this};
};

}  // namespace usb_virtual_bus

#endif  // SRC_DEVICES_USB_DRIVERS_USB_VIRTUAL_BUS_USB_VIRTUAL_ENDPOINT_H_
