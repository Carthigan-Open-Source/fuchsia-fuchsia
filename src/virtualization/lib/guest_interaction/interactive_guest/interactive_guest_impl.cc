// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/virtualization/lib/guest_interaction/interactive_guest/interactive_guest_impl.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/fdio/fd.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/socket.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>

#include <fbl/unique_fd.h>

#include "src/virtualization/lib/guest_interaction/common.h"

using fuchsia_virtualization::GuestManager;

namespace interactive_guest {

zx::result<fbl::unique_fd> WaitForGuestVsock(
    const char* guest_name,
    fidl::ServerEnd<fuchsia_virtualization::HostVsockAcceptor> acceptor_server,
    zx::duration timeout) {
  async::Loop accept_loop(&kAsyncLoopConfigNeverAttachToThread);
  zx::result<zx::socket> client_socket = zx::error(ZX_ERR_TIMED_OUT);

  class Acceptor final : public fidl::Server<fuchsia_virtualization::HostVsockAcceptor> {
   public:
    Acceptor(async::Loop& loop, zx::result<zx::socket>& client_socket)
        : loop_(loop), client_socket_(client_socket) {}

    void Accept(AcceptRequest& request, AcceptCompleter::Sync& completer) override {
      zx::socket client, device;
      FX_CHECK(zx::socket::create(ZX_SOCKET_STREAM, &client, &device) == ZX_OK);
      completer.Reply(
          fit::ok(fuchsia_virtualization::HostVsockAcceptorAcceptResponse(std::move(device))));
      if (fidl::Status reply_status = completer.result_of_reply(); !reply_status.ok()) {
        client_socket_ = zx::error(reply_status.status());
      } else if (client.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite_past(), nullptr) ==
                 ZX_OK) {
        // Channel writes mask ZX_ERR_PEER_CLOSED as ZX_OK after dropping `device`, so check the
        // peer socket directly to avoid returning an already-disconnected endpoint.
        client_socket_ = zx::error(ZX_ERR_PEER_CLOSED);
      } else {
        client_socket_ = zx::ok(std::move(client));
      }
      loop_.Quit();
    }

   private:
    async::Loop& loop_;
    zx::result<zx::socket>& client_socket_;
  } acceptor(accept_loop, client_socket);

  fidl::ServerBinding binding(accept_loop.dispatcher(), std::move(acceptor_server), &acceptor,
                              [&](fidl::UnbindInfo info) {
                                client_socket = zx::error(info.status());
                                accept_loop.Quit();
                              });

  accept_loop.Run(zx::deadline_after(timeout));
  if (client_socket.is_error()) {
    FX_PLOGST(ERROR, guest_name, client_socket.status_value())
        << "Failed waiting for guest_interaction_daemon over vsock.";
    return client_socket.take_error();
  }

  fbl::unique_fd vsock_fd;
  if (zx_status_t status =
          fdio_fd_create(client_socket->release(), vsock_fd.reset_and_get_address());
      status != ZX_OK) {
    FX_PLOGST(ERROR, guest_name, status)
        << "Failed to create vsock file descriptor from Zircon socket.";
    return zx::error(status);
  }
  return zx::ok(std::move(vsock_fd));
}

InteractiveGuestImpl::~InteractiveGuestImpl() {
  if (running_guest_) {
    // This represents an unexpected teardown, but since it's still feasible to gracefully
    // recover, we'll only log an error and then initiate the expected shutdown.
    FX_LOGS(ERROR) << "Running guest is present, indicating an improper teardown!";
    DoShutdown();
  }
}

void InteractiveGuestImpl::Start(StartRequest& request, StartCompleter::Sync& completer) {
  auto request_name = request.name().c_str();
  FX_LOGST(INFO, request_name) << "Start requested for an interactive guest.";

  if (running_guest_) {
    FX_LOGST(ERROR, request_name) << "Start requested, but an owned guest is already running.";
    completer.Close(ZX_ERR_ALREADY_BOUND);
    return;
  }

  if (guest_manager_sync_.is_valid()) {
    FX_LOGST(ERROR, request_name) << "Guest manager connection already exists.";
    completer.Close(ZX_ERR_ALREADY_BOUND);
    return;
  }

  zx::result<fidl::ClientEnd<GuestManager>> client_end_result;

  switch (request.guest_type()) {
    case fuchsia_virtualization_guest_interaction::GuestType::kDebian: {
      auto result = component::Connect<fuchsia_virtualization::DebianGuestManager>();
      if (result.is_error()) {
        FX_LOGST(ERROR, request_name)
            << "Failed to connect to DebianGuestManager: " << result.status_string();
        completer.Close(result.status_value());
        return;
      }
      client_end_result = zx::ok(fidl::ClientEnd<GuestManager>(result.value().TakeChannel()));
      break;
    }
    default:
      FX_LOGST(ERROR, request_name)
          << "Unsupported guest type: " << static_cast<uint32_t>(request.guest_type());
      completer.Close(ZX_ERR_NOT_SUPPORTED);
      return;
  }

  guest_manager_sync_ = fidl::SyncClient<GuestManager>(std::move(client_end_result.value()));

  // Register a host vsock listener in GuestConfig before launching the VM so it is guaranteed to
  // be bound before guest_interaction_daemon starts and dials the host.
  auto [acceptor_client_end, acceptor_server_end] =
      fidl::Endpoints<fuchsia_virtualization::HostVsockAcceptor>::Create();

  auto& vsock_listeners = request.guest_config().vsock_listeners();
  if (!vsock_listeners.has_value()) {
    vsock_listeners.emplace();
  }
  vsock_listeners->emplace_back(GUEST_INTERACTION_PORT, std::move(acceptor_client_end));

  // Attempt to launch the Guest session.
  zx::result guest_endpoints = fidl::CreateEndpoints<fuchsia_virtualization::Guest>();
  FX_CHECK(!guest_endpoints.is_error()) << std::format(
      "[{}] Failed to create guest endpoints: {}", request_name, guest_endpoints.status_value());

  auto [guest_client_end, guest_server_end] = *std::move(guest_endpoints);
  fidl::Result<fuchsia_virtualization::GuestManager::Launch> launch_result =
      guest_manager_sync_->Launch({std::move(request.guest_config()), std::move(guest_server_end)});

  if (launch_result.is_error()) {
    FX_LOGST(ERROR, request_name) << "Failed to launch guest with error: "
                                  << launch_result.error_value().FormatDescription();
    DoShutdown();
    completer.Close(ZX_ERR_INTERNAL);
    return;
  }

  fidl::SyncClient<fuchsia_virtualization::Guest> guest =
      fidl::SyncClient<fuchsia_virtualization::Guest>({std::move(guest_client_end)});

  FX_LOGST(INFO, request_name)
      << "Guest launched; waiting for guest_interaction_daemon over vsock.";
  zx::result<fbl::unique_fd> vsock_fd =
      WaitForGuestVsock(request_name, std::move(acceptor_server_end));
  if (vsock_fd.is_error()) {
    DoShutdown();
    completer.Close(ZX_ERR_INTERNAL);
    return;
  }

  running_guest_.emplace(std::move(request.name()), std::move(*vsock_fd), std::move(guest));
  completer.Reply();
}

void InteractiveGuestImpl::Shutdown(ShutdownCompleter::Sync& completer) {
  FX_LOGS(INFO) << "Explicit shutdown via FIDL was requested.";
  DoShutdown();
  completer.Reply();
}

void InteractiveGuestImpl::PutFile(PutFileRequest& request, PutFileCompleter::Sync& completer) {
  FX_CHECK(running_guest_) << "PutFile requested without a running guest!";
  auto host_source = std::move(request.local_file());
  auto guest_dest = request.remote_path();
  running_guest_->PutFile(std::move(host_source), std::move(guest_dest),
                          [completer = completer.ToAsync()](zx_status_t put_result) mutable {
                            completer.Reply(put_result);
                          });
}

void InteractiveGuestImpl::GetFile(GetFileRequest& request, GetFileCompleter::Sync& completer) {
  FX_CHECK(running_guest_) << "GetFile requested without a running guest!";
  auto guest_source = request.remote_path();
  auto host_dest = std::move(request.local_file());
  running_guest_->GetFile(std::move(guest_source), std::move(host_dest),
                          [completer = completer.ToAsync()](zx_status_t put_result) mutable {
                            completer.Reply(put_result);
                          });
}

void InteractiveGuestImpl::ExecuteCommand(ExecuteCommandRequest& request,
                                          ExecuteCommandCompleter::Sync& completer) {
  FX_CHECK(running_guest_) << "ExecuteCommand requested without a running guest!";
  std::map<std::string, std::string> env_variables;
  for (const auto& var : request.env()) {
    env_variables.insert({var.key(), var.value()});
  }
  auto listener = std::move(request.command_listener());

  running_guest_->Execute(request.command(), env_variables, std::move(request.stdin_()),
                          std::move(request.stdout_()), std::move(request.stderr_()),
                          std::move(listener));
}

void InteractiveGuestImpl::DoShutdown() {
  if (running_guest_) {
    running_guest_->Shutdown();
    running_guest_.reset();
  }
  if (guest_manager_sync_.is_valid()) {
    fidl::Result<fuchsia_virtualization::GuestManager::ForceShutdown> shutdown_result =
        guest_manager_sync_->ForceShutdown();
    if (shutdown_result.is_error()) {
      FX_LOGS(WARNING) << "ForceShutdown failed: "
                       << shutdown_result.error_value().FormatDescription();
    }
    guest_manager_sync_ = {};
  }
}

}  // namespace interactive_guest
