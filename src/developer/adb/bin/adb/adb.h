// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_ADB_BIN_ADB_ADB_H_
#define SRC_DEVELOPER_ADB_BIN_ADB_ADB_H_

#include <fidl/fuchsia.hardware.adb/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <lib/fit/function.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>
#include <zircon/compiler.h>

#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <vector>

#include "service-manager.h"
#include "src/developer/adb/third_party/adb/adb-base.h"
#include "src/developer/adb/third_party/adb/transport.h"
#include "usb-session.h"

namespace adb {

// Adb connects to devices implementing fuchsia_hardware_adb::Device and calls StartAdb to bind
// the fuchsia_hardware_adb::UsbAdbImpl control channel and bulk OUT/IN USB endpoints for packet
// transfer over USB. Adb also interacts with different ADB services such as shell, ffx, and
// file-sync to connect to it and interact with USB transport.
class Adb : public AdbBase, private UsbSession::Delegate {
 public:
  // |dispatcher| must run on a dedicated background thread; Create(), Reset(), and ~Adb() wait
  // synchronously for client teardown on |dispatcher| and must not be called from it.
  explicit Adb(async_dispatcher_t* dispatcher, inspect::Node* inspect_root = nullptr);
  ~Adb() override;

  static zx::result<std::unique_ptr<Adb>> Create(async_dispatcher_t* dispatcher,
                                                 inspect::Node* inspect_root = nullptr);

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

  // Starts this implementation using |device| (for tests) or by watching |svc_dir| for
  // fuchsia.hardware.adb.Service instances across USB peripheral rebinds.
  zx_status_t Init(fidl::ClientEnd<fuchsia_hardware_adb::Device> device);
  zx_status_t InitWatcher(fidl::ClientEnd<fuchsia_io::Directory> svc_dir);

  // Posts |task| to |dispatcher_| and blocks until it finishes. Returns false if |dispatcher_|
  // is shutting down and the task did not run. Must not be called on |dispatcher_|.
  bool RunOnDispatcherSync(fit::closure task);

  // Must only be called on |dispatcher_| (or after |dispatcher_| has shut down).
  zx_status_t StartServiceWatcherOnDispatcher();
  void OnDeviceFound(fidl::ClientEnd<fuchsia_hardware_adb::Device> client);
  zx_status_t StartUsbAdbImplOnDispatcher();
  zx_status_t ReconnectOrWatchOnDispatcher();
  void ResetTransportOnDispatcher();
  void RetireSessionOnDispatcher();

  // Tears down |session_| and waits for all active and retired UsbSession teardowns to finish.
  // Must not be called on |dispatcher_|.
  void TeardownSession();

  // UsbSession::Delegate implementation (invoked on |dispatcher_|).
  void OnOfflineOnDispatcher() override;
  size_t MaxPayload() const override;
  void HandleReceivedPacket(std::unique_ptr<apacket> packet) override;
  void RequestReconnect(const std::shared_ptr<UsbSession>& session) override;
  void OnImplError(const std::shared_ptr<UsbSession>& session, fidl::UnbindInfo info) override;

  async_dispatcher_t* dispatcher_;
  std::shared_ptr<UsbSessionInspect> session_inspect_;
  // Serializes external calls (Init, InitWatcher, and Reset); callers must not invoke methods
  // concurrently with ~Adb(). Never acquired on |dispatcher_| or the transport write thread.
  std::mutex reset_lock_;
  // Guards the active UsbSession and teardown completions across Reset(), ~Adb(),
  // dispatcher-driven reconnects, and background SendUsbPacket() calls.
  std::mutex session_mutex_;
  std::shared_ptr<UsbSession> session_ __TA_GUARDED(session_mutex_);
  std::shared_ptr<libsync::Completion> session_teardown_ __TA_GUARDED(session_mutex_);
  // For testing.
  std::shared_ptr<libsync::Completion> impl_teardown_ __TA_GUARDED(session_mutex_);
  std::vector<std::shared_ptr<libsync::Completion>> retired_teardowns_ __TA_GUARDED(session_mutex_);

  // Handle to the third party library implementation of ADB protocol (internally synchronizes
  // |connection_| with a mutex and |online| with an atomic).
  atransport transport_;
  ServiceManager service_manager_;

  // All connection members below are accessed only on |dispatcher_| (or during ~Adb() fallback if
  // |dispatcher_| has already shut down).
  fidl::ClientEnd<fuchsia_io::Directory> svc_dir_;
  std::optional<component::ServiceMemberWatcher<fuchsia_hardware_adb::Service::Adb>>
      service_watcher_;
  fidl::ClientEnd<fuchsia_hardware_adb::Device> device_client_;
  std::weak_ptr<UsbSession> active_session_;
};

}  // namespace adb

#endif  // SRC_DEVELOPER_ADB_BIN_ADB_ADB_H_
