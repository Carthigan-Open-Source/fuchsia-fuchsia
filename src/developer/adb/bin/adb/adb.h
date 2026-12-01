// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_ADB_BIN_ADB_ADB_H_
#define SRC_DEVELOPER_ADB_BIN_ADB_ADB_H_

#include <fidl/fuchsia.hardware.adb/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <zircon/compiler.h>

#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>

#include "service-manager.h"
#include "src/developer/adb/third_party/adb/adb-base.h"
#include "src/developer/adb/third_party/adb/transport.h"

namespace adb {

// Adb connects to devices implementing fuchsia_hardware_adb::Device and calls the Start function to
// get a handle to the fuchsia_hardware_adb::UsbAdbImpl implementation, which allows it to interact
// and transfer packets over USB. Adb also interacts with different ADB services such as shell, ffx,
// and file-sync to connect to it and interact with USB transport.
class Adb : public AdbBase {
 public:
  // |dispatcher| must run on a dedicated background thread; Create(), Reset(), and ~Adb() wait
  // synchronously for UsbAdbImpl client teardown on |dispatcher| and must not be called from it.
  explicit Adb(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}
  ~Adb() override;

  static zx::result<std::unique_ptr<Adb>> Create(async_dispatcher_t* dispatcher);

  // Stops the current UsbAdbImpl connection and starts a new one, so that the host reconnects and
  // picks up the current system type. Returns ZX_OK if no device is currently bound, or an error if
  // restarting on a bound device fails.
  zx_status_t Reset();

  // AdbDaemonBase functions
  async_dispatcher_t* dispatcher() const override { return dispatcher_; }
  bool SendUsbPacket(uint8_t* buf, size_t len) override;
  zx::result<zx::socket> GetServiceSocket(std::string_view service_name,
                                          std::string_view args) override;

 private:
  friend class AdbTest;

  class ImplEventHandler final
      : public fidl::WireAsyncEventHandler<fuchsia_hardware_adb::UsbAdbImpl> {
   public:
    ImplEventHandler(Adb* adb, uint64_t generation, std::shared_ptr<libsync::Completion> teardown)
        : adb_(adb), generation_(generation), teardown_(std::move(teardown)) {}
    ~ImplEventHandler() override { teardown_->Signal(); }

    void OnStatusChanged(
        fidl::WireEvent<fuchsia_hardware_adb::UsbAdbImpl::OnStatusChanged>* event) override {
      adb_->OnStatusChanged(generation_, event->status);
    }
    void on_fidl_error(fidl::UnbindInfo info) override { adb_->OnImplError(generation_, info); }

   private:
    Adb* adb_;
    uint64_t generation_;
    std::shared_ptr<libsync::Completion> teardown_;
  };

  // Starts this implementation using |device| (for tests) or by watching |svc_dir| for
  // fuchsia.hardware.adb.Service instances across USB peripheral rebinds.
  zx_status_t Init(fidl::ClientEnd<fuchsia_hardware_adb::Device> device);
  zx_status_t InitWatcher(fidl::ClientEnd<fuchsia_io::Directory> svc_dir);

  // Posts |task| to |dispatcher_| and blocks until it finishes. Returns false if |dispatcher_|
  // is shutting down and the task did not run. Must not be called on |dispatcher_|.
  bool RunOnDispatcherSync(fit::closure task);

  // Advances the TX epoch and clears the offline bit when a new session starts.
  void AdvanceTxEpochOnline();

  // Must only be called on |dispatcher_| (or after |dispatcher_| has shut down).
  zx_status_t StartServiceWatcherOnDispatcher();
  void OnDeviceFound(fidl::ClientEnd<fuchsia_hardware_adb::Device> client);
  zx_status_t StartUsbAdbImplOnDispatcher();
  zx_status_t ReconnectOrWatchOnDispatcher();
  void ResetTransportOnDispatcher();
  void QueueReceive();
  void OnStatusChanged(uint64_t generation, fuchsia_hardware_adb::wire::StatusFlags status);
  void OnImplError(uint64_t generation, fidl::UnbindInfo info);

  // Tears down |impl_| and waits for its FIDL binding teardown to finish. Must not be called on
  // |dispatcher_|.
  void TeardownImplClient();

  // Parses packet received at the end of fuchsia_hardware_adb::UsbAdbImpl::Receive, forwards
  // it to adb-protocol, and sends another fuchsia_hardware_adb::UsbAdbImpl::Receive request
  // for the next packet.
  void ReceiveCallback(uint64_t generation,
                       fidl::WireUnownedResult<fuchsia_hardware_adb::UsbAdbImpl::Receive>& result);

  // Returns a clone of |impl_| that callers can make FIDL calls on without holding |impl_lock_|.
  fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> GetImpl();

  async_dispatcher_t* dispatcher_;
  // Serializes external calls (Init, InitWatcher, and Reset); callers must not invoke methods
  // concurrently with ~Adb(). Never acquired on |dispatcher_| or the transport write thread.
  std::mutex reset_lock_;
  // |impl_| is reassigned and torn down across Reset(), OnImplError(), and ~Adb(), while the
  // transport write thread sends packets and |dispatcher_| issues Receive() calls on it, so access
  // to the variable itself is guarded by |impl_lock_|.
  std::mutex impl_lock_;
  fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> impl_ __TA_GUARDED(impl_lock_);
  std::shared_ptr<libsync::Completion> impl_teardown_ __TA_GUARDED(impl_lock_);
  // Epoch-tagged TX offline state: bit 0 is set when USB goes offline or QueueTx fails during
  // disconnect so the background write thread drops stale session packets instead of buffering
  // them in usb-adb-function's offline queue; bits [63:1] hold a monotonic session epoch bumped
  // when StartUsbAdbImplOnDispatcher() binds a fresh UsbAdbImpl or a new A_CNXN arrives so a
  // delayed QueueTx failure from a previous epoch cannot mark a reconnected session offline.
  static constexpr uint64_t kTxOfflineBit = 1;
  static constexpr uint64_t kTxEpochStep = 2;
  std::atomic<uint64_t> tx_state_ = 0;
  // Handle to the third party library implementation of ADB protocol (internally synchronizes
  // |connection_| with a mutex and |online| with an atomic).
  atransport transport_;
  ServiceManager service_manager_;

  // All connection and packet-assembly members below are accessed only on |dispatcher_| (or during
  // ~Adb() fallback if |dispatcher_| has already shut down).
  fidl::ClientEnd<fuchsia_io::Directory> svc_dir_;
  std::optional<component::ServiceMemberWatcher<fuchsia_hardware_adb::Service::Adb>>
      service_watcher_;
  fidl::ClientEnd<fuchsia_hardware_adb::Device> device_client_;
  uint64_t impl_generation_ = 0;
  bool receive_pending_ = false;
  // Sometimes a packet is split up over multiple USB transfers (due to sizing). The next two
  // members, pending_packet_ and copied_len_ keep track of state for packets that require multiple
  // transfers.
  // pending_packet_ keeps track of packets that were not completely received and will be finished
  // on following transfers. If the packet is already complete, pending_packet_ should not hold
  // anything.
  std::unique_ptr<apacket> pending_packet_;
  // copied_len_ keeps track of the current size received of pending_packet_. If packet was
  // completely received, copied_len_ should be 0.
  size_t copied_len_ = 0;
};

}  // namespace adb

#endif  // SRC_DEVELOPER_ADB_BIN_ADB_ADB_H_
