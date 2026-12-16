// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_ADB_BIN_ADB_USB_SESSION_H_
#define SRC_DEVELOPER_ADB_BIN_ADB_USB_SESSION_H_

#include <fidl/fuchsia.hardware.adb/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>
#include <zircon/compiler.h>

#include <atomic>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <mutex>
#include <span>
#include <string_view>
#include <utility>
#include <vector>

#include <usb-endpoint/usb-endpoint-client.h>
#include <usb-inspect/usb-inspect.h>

#include "src/developer/adb/third_party/adb/adb-protocol.h"

namespace adb {

inline constexpr size_t kScatterGatherRxSlotSize = 65536;
inline constexpr size_t kScatterGatherTxSlotSize = 16384;
inline constexpr size_t kDefaultBulkSlotSize = 4096;
inline constexpr size_t kBulkMaxPacketSize = 512;
inline constexpr size_t kAdbHeaderSize = 24;
inline constexpr size_t kMaxConsecutiveRxErrors = 8;

// Queries |ep| for scatter-gather support and returns the per-request VMO slot size to allocate
// (64 KiB RX or 16 KiB TX when supported, 4 KiB otherwise).
size_t QueryBulkSlotSize(fidl::UnownedClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> ep,
                         bool writable);

// Returns true if |data| is a bulk OUT transfer ending with an ADB CNXN packet header sent as its
// own USB short packet, either alone or following full-sized packets of an interrupted transfer.
bool IsAdbConnectPacket(std::span<const uint8_t> data, size_t max_slot_size);

// Holds persistent Inspect state and USB endpoint telemetry across UsbSession reconnects.
class UsbSessionInspect {
 public:
  static constexpr size_t kEventCapacity = 64;

  explicit UsbSessionInspect(inspect::Node& parent, std::string_view name = "usb_session");

  uint64_t BeginSession();
  void EndSession(uint64_t session_id);
  void SetOnline(uint64_t session_id, bool online);
  void UpdateRxPool(uint64_t session_id, std::pair<size_t, size_t> counts);
  void UpdateTxPool(uint64_t session_id, std::pair<size_t, size_t> counts);

  usb_inspect::EndpointInspect& bulk_out() { return bulk_out_; }
  usb_inspect::EndpointInspect& bulk_in() { return bulk_in_; }

 private:
  inspect::Node node_;
  std::mutex state_mutex_;
  uint64_t next_session_id_ __TA_GUARDED(state_mutex_) = 0;
  uint64_t active_session_id_ __TA_GUARDED(state_mutex_) = 0;
  inspect::BoolProperty online_ __TA_GUARDED(state_mutex_);

  std::atomic<size_t> rx_in_flight_{0};
  std::atomic<size_t> rx_total_{0};
  std::atomic<size_t> tx_in_flight_{0};
  std::atomic<size_t> tx_total_{0};

  // Declared last so lazy inspect callbacks unregister before member destruction.
  usb_inspect::EndpointInspect bulk_out_;
  usb_inspect::EndpointInspect bulk_in_;
};

// Manages a single USB ADB transport session over a UsbAdbImpl control channel and pre-registered
// bulk OUT and bulk IN USB Endpoint VMO buffers.
//
// Ownership and lifetime:
// - Must be constructed inside a `std::shared_ptr` (uses `shared_from_this()` during `Init()` and
//   reconnect posting).
// - `Init()` binds `UsbAdbImpl` with a teardown observer that keeps a strong reference to this
//   `UsbSession` and initializes both `usb::EndpointClient`s. Callers must invoke
//   `BeginTeardown()` to stop callbacks, close the endpoint clients, and release the `UsbAdbImpl`
//   self-reference so the session can be destroyed.
// - `delegate` must outlive `teardown_complete`: dispatcher callbacks capture the raw delegate
//   pointer under `mutex_` and invoke it outside the lock, and `teardown_complete` is signaled in
//   `~UsbSession()` only after all callbacks, posted tasks, and endpoint bindings have completed.
class UsbSession : public fidl::WireAsyncEventHandler<fuchsia_hardware_adb::UsbAdbImpl>,
                   public std::enable_shared_from_this<UsbSession> {
 public:
  class Delegate {
   public:
    virtual ~Delegate() = default;

    // Invoked on |dispatcher| when the USB interface transitions offline or halts so active
    // transport sockets and queued writes can be reset.
    virtual void OnOfflineOnDispatcher() = 0;

    // Returns the maximum ADB packet payload size accepted for incoming headers.
    virtual size_t MaxPayload() const { return MAX_PAYLOAD; }

    // Invoked on |dispatcher| with each complete validated ADB packet received while online.
    virtual void HandleReceivedPacket(std::unique_ptr<apacket> packet) = 0;

    // Invoked on |dispatcher| when an ADB CNXN packet arrives while RX or TX data is in flight.
    virtual void RequestReconnect(const std::shared_ptr<UsbSession>& session) = 0;

    // Invoked on |dispatcher| when the UsbAdbImpl control channel closes unexpectedly.
    virtual void OnImplError(const std::shared_ptr<UsbSession>& session, fidl::UnbindInfo info) = 0;
  };

  // |delegate| must remain alive until |teardown_complete| is signaled upon destruction.
  UsbSession(Delegate* delegate, size_t rx_slot_size, size_t tx_slot_size,
             std::shared_ptr<libsync::Completion> teardown_complete,
             std::shared_ptr<UsbSessionInspect> inspect = nullptr);
  ~UsbSession() override;

  UsbSession(const UsbSession&) = delete;
  UsbSession& operator=(const UsbSession&) = delete;

  // Binds the control and bulk endpoint clients onto |dispatcher| (which must be a synchronized
  // dispatcher) and registers one pre-mapped VMO request per direction. Signals |impl_teardown|
  // once |impl_client| finishes tearing down, or before returning if initialization fails.
  [[nodiscard]] zx_status_t Init(
      fidl::ClientEnd<fuchsia_hardware_adb::UsbAdbImpl> impl_client,
      fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out_client,
      fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in_client,
      async_dispatcher_t* dispatcher, std::shared_ptr<libsync::Completion> impl_teardown);

  // Initiates asynchronous teardown of all FIDL bindings, unblocks any in-flight `SendPacket()`,
  // and releases internal self-references so `~UsbSession()` runs and signals `teardown_complete`.
  // Idempotent.
  void BeginTeardown();

  // Synchronously transmits |data| over the bulk IN endpoint, splitting across |tx_slot_size_|
  // chunks when needed. Safe to call from background transport writer threads.
  bool SendPacket(std::span<const uint8_t> data);

  void OnStatusChanged(
      fidl::WireEvent<fuchsia_hardware_adb::UsbAdbImpl::OnStatusChanged>* event) override;
  void on_fidl_error(fidl::UnbindInfo info) override;

 private:
  enum class Lifecycle : uint8_t {
    kUninitialized,
    kRunning,
    kReconnecting,
    kStopping,
  };

  enum class HostSessionState : uint8_t {
    kIdle,
    kHostDataReceived,
    kActive,
    kAwaitingNewSessionTx,
  };

  struct CompletionSignaler {
    std::shared_ptr<libsync::Completion> done;
    ~CompletionSignaler() {
      if (done) {
        done->Signal();
      }
    }
  };

  void AssertMutexHeld() __TA_ASSERT(mutex_) {}
  static size_t PayloadRemainingAfter(size_t remaining, std::span<const uint8_t> data);
  void ResetRxStateLocked() __TA_REQUIRES(mutex_);
  void ParseRxPayloadLocked(std::span<const uint8_t> data, size_t max_payload,
                            std::vector<std::unique_ptr<apacket>>* out_packets)
      __TA_REQUIRES(mutex_);
  bool ShouldDropStaleTxLocked(std::span<const uint8_t> data) const __TA_REQUIRES(mutex_);
  // Classifies and parses a non-empty bulk OUT payload under `mutex_`. Returns true if an
  // in-flight mid-session CNXN requires a USB reconnect.
  bool HandleRxPayloadLocked(std::span<const uint8_t> received, size_t max_payload,
                             std::vector<std::unique_ptr<apacket>>* out_packets)
      __TA_REQUIRES(mutex_);
  void OnBulkInUnbound();
  void QueueReadRequest();
  void RxComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void TxComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  // Declared first so |done| is signaled only after endpoint VMOs are unmapped by member
  // destructors.
  CompletionSignaler teardown_signaler_;

  const size_t rx_slot_size_;
  const size_t tx_slot_size_;
  const std::shared_ptr<UsbSessionInspect> inspect_;
  const uint64_t inspect_session_id_;

  std::mutex mutex_;
  std::condition_variable tx_cv_;
  Delegate* delegate_ __TA_GUARDED(mutex_) = nullptr;
  async_dispatcher_t* dispatcher_ __TA_GUARDED(mutex_) = nullptr;
  fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> impl_ __TA_GUARDED(mutex_);
  usb::EndpointClient<UsbSession> bulk_out_ep_{usb::EndpointType::BULK, this,
                                               std::mem_fn(&UsbSession::RxComplete)};
  usb::EndpointClient<UsbSession> bulk_in_ep_{usb::EndpointType::BULK, this,
                                              std::mem_fn(&UsbSession::TxComplete)};

  Lifecycle lifecycle_ __TA_GUARDED(mutex_) = Lifecycle::kUninitialized;
  bool online_ __TA_GUARDED(mutex_) = false;
  bool rx_halted_ __TA_GUARDED(mutex_) = false;
  HostSessionState host_session_state_ __TA_GUARDED(mutex_) = HostSessionState::kIdle;
  std::unique_ptr<apacket> rx_pending_packet_ __TA_GUARDED(mutex_);
  size_t rx_pending_copied_ __TA_GUARDED(mutex_) = 0;
  size_t consecutive_rx_errors_ __TA_GUARDED(mutex_) = 0;
  size_t tx_remaining_payload_bytes_ __TA_GUARDED(mutex_) = 0;
  uint64_t online_epoch_ __TA_GUARDED(mutex_) = 0;
  uint64_t tx_epoch_ __TA_GUARDED(mutex_) = 0;
  uint64_t rx_in_flight_epoch_ __TA_GUARDED(mutex_) = 0;

  bool tx_closed_ __TA_GUARDED(mutex_) = false;
  bool tx_offline_ __TA_GUARDED(mutex_) = false;
  bool tx_writer_active_ __TA_GUARDED(mutex_) = false;
  bool tx_chunk_in_flight_ __TA_GUARDED(mutex_) = false;
  bool tx_has_more_chunks_ __TA_GUARDED(mutex_) = false;
  size_t tx_pending_remaining_payload_bytes_ __TA_GUARDED(mutex_) = 0;
  bool tx_pending_clearing_awaiting_handshake_ __TA_GUARDED(mutex_) = false;
  uint64_t tx_pending_online_epoch_ __TA_GUARDED(mutex_) = 0;
  uint64_t tx_pending_tx_epoch_ __TA_GUARDED(mutex_) = 0;
  bool tx_done_ __TA_GUARDED(mutex_) = false;
  zx_status_t tx_status_ __TA_GUARDED(mutex_) = ZX_OK;
  uint32_t payload_cnt_ __TA_GUARDED(mutex_) = 0;
  size_t total_sent_ __TA_GUARDED(mutex_) = 0;
};

}  // namespace adb

#endif  // SRC_DEVELOPER_ADB_BIN_ADB_USB_SESSION_H_
