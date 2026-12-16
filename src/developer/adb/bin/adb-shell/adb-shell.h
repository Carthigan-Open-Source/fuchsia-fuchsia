// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_ADB_BIN_ADB_SHELL_ADB_SHELL_H_
#define SRC_DEVELOPER_ADB_BIN_ADB_SHELL_ADB_SHELL_H_

#include <fidl/fuchsia.developer.console/cpp/fidl.h>
#include <fidl/fuchsia.hardware.adb/cpp/wire.h>
#include <lib/async/cpp/wait.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/socket.h>

#include <optional>
#include <string>

#include <fbl/auto_lock.h>

namespace adb_shell {

class AdbShellImpl;

// Provides shell service to adb daemon.
class AdbShell : public fidl::WireServer<fuchsia_hardware_adb::Provider> {
 public:
  explicit AdbShell(fidl::ClientEnd<fuchsia_io::Directory> svc, async_dispatcher_t* dispatcher);

  // fuchsia_hardware_adb::Provider methods.
  void ConnectToService(ConnectToServiceRequestView request,
                        ConnectToServiceCompleter::Sync& completer) override;

  // For testing, return the current shell instance count.
  size_t ActiveShellInstances() {
    fbl::AutoLock _(&shell_lock_);
    return shells_.size();
  }

  // Create a new shell instance to service an incoming connect request.
  zx_status_t AddShell(std::optional<std::string> args, zx::socket client);

 private:
  // Destroy shell instance.
  void RemoveShell(AdbShellImpl* shell);

  fbl::Mutex shell_lock_;
  std::vector<std::unique_ptr<AdbShellImpl>> shells_ __TA_GUARDED(shell_lock_);

  fidl::ClientEnd<fuchsia_io::Directory> svc_;
  async_dispatcher_t* dispatcher_;
};

// Class containing context of each shell instance.
class AdbShellImpl {
 public:
  explicit AdbShellImpl(fidl::UnownedClientEnd<fuchsia_io::Directory> svc,
                        async_dispatcher_t* dispatcher)
      : svc_(svc), dispatcher_(dispatcher) {}

  // Starts a shell via fuchsia.developer.console.Launcher. Drops |local_stopper_| if the client
  // closes |shell_server|, and invokes |on_dead| once Launch returns.
  zx_status_t Start(zx::socket shell_server, std::optional<std::string> args,
                    fit::callback<void(AdbShellImpl*)> on_dead);

 private:
  void OnSocketPeerClosed(async_dispatcher_t* dispatcher, async::WaitBase* wait, zx_status_t status,
                          const zx_packet_signal_t* signal);

  fit::callback<void(AdbShellImpl*)> on_dead_ = [](auto adb_shell) {};

  fidl::UnownedClientEnd<fuchsia_io::Directory> svc_;
  async_dispatcher_t* dispatcher_;
  fidl::Client<fuchsia_developer_console::Launcher> launcher_client_;
  zx::eventpair local_stopper_;
  zx::socket socket_wait_handle_;
  // Declared after socket_wait_handle_ so the wait is canceled before the handle is closed.
  async::WaitMethod<AdbShellImpl, &AdbShellImpl::OnSocketPeerClosed> socket_wait_{this};
};

inline AdbShell::AdbShell(fidl::ClientEnd<fuchsia_io::Directory> svc,
                          async_dispatcher_t* dispatcher)
    : svc_(std::move(svc)), dispatcher_(dispatcher) {}

}  // namespace adb_shell

#endif  // SRC_DEVELOPER_ADB_BIN_ADB_SHELL_ADB_SHELL_H_
