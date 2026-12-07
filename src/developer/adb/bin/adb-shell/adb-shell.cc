// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb-shell.h"

#include <fidl/fuchsia.developer.console/cpp/fidl.h>
#include <fidl/fuchsia.hardware.adb/cpp/wire.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/types.h>

#include <vector>

namespace adb_shell {

void AdbShell::ConnectToService(ConnectToServiceRequestView request,
                                ConnectToServiceCompleter::Sync& completer) {
  auto status = AddShell({std::string(request->args.get())}, std::move(request->socket));
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess();
}

zx_status_t AdbShell::AddShell(std::optional<std::string> args, zx::socket server) {
  auto impl = std::make_unique<AdbShellImpl>(svc_.borrow(), dispatcher_);
  auto impl_ptr = impl.get();
  {
    fbl::AutoLock lock(&shell_lock_);
    shells_.emplace_back(std::move(impl));
  }

  auto status = impl_ptr->Start(std::move(server), std::move(args),
                                [this](AdbShellImpl* adb) { RemoveShell(adb); });
  if (status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to start adb shell instance -  " << status;
    RemoveShell(impl_ptr);
    return status;
  }
  return ZX_OK;
}

void AdbShell::RemoveShell(AdbShellImpl* impl) {
  fbl::AutoLock lock(&shell_lock_);
  auto itr = shells_.begin();
  for (; itr != shells_.end(); itr++) {
    if (itr->get() == impl) {
      break;
    }
  }

  if (itr != shells_.end()) {
    shells_.erase(itr);
  } else {
    FX_LOGS(ERROR) << "Trying to erase a non existing shell instance " << impl;
  }
}

zx_status_t AdbShellImpl::Start(zx::socket shell_server, std::optional<std::string> args,
                                fit::callback<void(AdbShellImpl*)> on_dead) {
  auto client_end = component::ConnectAt<fuchsia_developer_console::Launcher>(svc_);
  if (client_end.is_error()) {
    FX_PLOGS(ERROR, client_end.status_value()) << "Could not connect to developer console launcher";
    return client_end.status_value();
  }

  zx::eventpair remote_stopper;
  if (zx_status_t status = zx::eventpair::create(0, &local_stopper_, &remote_stopper);
      status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Could not create stopper eventpair";
    return status;
  }

  if (zx_status_t status = shell_server.duplicate(ZX_RIGHT_WAIT, &socket_wait_handle_);
      status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Could not duplicate shell socket";
    return status;
  }

  socket_wait_.set_object(socket_wait_handle_.get());
  socket_wait_.set_trigger(ZX_SOCKET_PEER_CLOSED);
  if (zx_status_t status = socket_wait_.Begin(dispatcher_); status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Could not wait on shell socket";
    return status;
  }

  on_dead_ = std::move(on_dead);
  launcher_client_.Bind(std::move(*client_end), dispatcher_);

  fuchsia_developer_console::LaunchOptions options{{
      .name = "adb-shell",
      .program = fuchsia_developer_console::Program::WithDefaultShell({}),
      .io_handles = fuchsia_developer_console::IoHandles::WithPtySocket(std::move(shell_server)),
      .stopper = std::move(remote_stopper),
      .directories_fixup = true,
  }};
  if (args.has_value() && !args->empty()) {
    options.args() = std::vector<std::string>{std::move(*args)};
  }

  FX_LOGS(DEBUG) << "Calling developer console Launch";
  launcher_client_->Launch(std::move(options))
      .Then([this](fidl::Result<fuchsia_developer_console::Launcher::Launch>& result) {
        if (result.is_error()) {
          FX_LOGS(ERROR) << "developer console Launch failed: "
                         << result.error_value().FormatDescription();
        } else {
          FX_LOGS(DEBUG) << "Shell exited with code " << result.value().return_code();
        }
        if (auto on_dead = std::move(on_dead_)) {
          on_dead(this);
        }
      });

  return ZX_OK;
}

void AdbShellImpl::OnSocketPeerClosed(async_dispatcher_t* dispatcher, async::WaitBase* wait,
                                      zx_status_t status, const zx_packet_signal_t* signal) {
  if (status == ZX_OK) {
    local_stopper_.reset();
  }
}

}  // namespace adb_shell
