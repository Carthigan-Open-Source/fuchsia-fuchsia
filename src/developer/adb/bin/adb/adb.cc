// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb.h"

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/async/cpp/task.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/syslog/cpp/macros.h>

#include <utility>

#include "src/developer/adb/third_party/adb/adb-protocol.h"
#include "src/developer/adb/third_party/adb/socket.h"

namespace adb {

Adb::Adb(async_dispatcher_t* dispatcher, inspect::Node* inspect_root)
    : dispatcher_(dispatcher),
      session_inspect_(inspect_root != nullptr ? std::make_shared<UsbSessionInspect>(*inspect_root)
                                               : nullptr) {}

void Adb::OnOfflineOnDispatcher() {
  if (active_session_.expired()) {
    return;
  }
  FX_LOGS(INFO) << "USB ADB interface offline";
  ResetTransportOnDispatcher();
}

size_t Adb::MaxPayload() const { return transport_.get_max_payload(); }

void Adb::HandleReceivedPacket(std::unique_ptr<apacket> packet) {
  if (active_session_.expired() || !packet) {
    return;
  }
  if (packet->msg.command == A_CNXN) {
    if (auto connection = transport_.connection()) {
      connection->ClearWriteQueue();
    }
  }
  transport_.HandleRead(std::move(packet));
}

bool Adb::SendUsbPacket(uint8_t* buf, size_t len) {
  std::shared_ptr<UsbSession> session;
  {
    std::lock_guard lock(session_mutex_);
    session = session_;
  }
  if (!session || (buf == nullptr && len > 0)) {
    return false;
  }
  return session->SendPacket(std::span<const uint8_t>(buf, len));
}

zx::result<zx::socket> Adb::GetServiceSocket(std::string_view service_name, std::string_view args) {
  auto client_end = service_manager_.CreateDynamicChild(service_name);
  if (client_end.is_error()) {
    FX_LOGS(ERROR) << "Couldn't create/open child for service " << service_name;
    return client_end.take_error();
  }
  ZX_ASSERT(client_end->is_valid());

  zx::socket server, client;
  auto status = zx::socket::create(ZX_SOCKET_STREAM, &server, &client);
  if (status != ZX_OK) {
    FX_LOGS(ERROR) << "Couldn't create sockets " << status;
    return zx::error(status);
  }
  auto result = fidl::WireCall(client_end.value())
                    ->ConnectToService(std::move(server), fidl::StringView::FromExternal(args));
  if (!result.ok() || result->is_error()) {
    status = result.ok() ? result->error_value() : result.status();
    FX_LOGS(ERROR) << "ConnectToService failed " << status;
    return zx::error(status);
  }
  return zx::ok(std::move(client));
}

bool Adb::RunOnDispatcherSync(fit::closure task) {
  libsync::Completion done;
  bool ran = false;
  if (async::PostTask(dispatcher_, [task = std::move(task), &ran,
                                    signal_done = fit::defer([&] { done.Signal(); })]() mutable {
        task();
        ran = true;
      }) != ZX_OK) {
    return false;
  }
  done.Wait();
  return ran;
}

zx_status_t Adb::Init(fidl::ClientEnd<fuchsia_hardware_adb::Device> device) {
  std::lock_guard reset_guard(reset_lock_);

  if (!device.is_valid()) {
    FX_PLOGS(ERROR, ZX_ERR_NOT_CONNECTED) << "Invalid adb device channel";
    return ZX_ERR_NOT_CONNECTED;
  }

  zx_status_t status = service_manager_.Init();
  if (status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Could not initialize service manager";
    return status;
  }

  zx_status_t start_status = ZX_ERR_BAD_STATE;
  RunOnDispatcherSync([this, dev = std::move(device), &start_status]() mutable {
    device_client_ = std::move(dev);
    start_status = StartUsbAdbImplOnDispatcher();
    if (start_status != ZX_OK) {
      device_client_.reset();
    }
  });
  if (start_status != ZX_OK) {
    FX_PLOGS(ERROR, start_status) << "Could not start UsbAdbImpl";
    return start_status;
  }

  FX_LOGS(DEBUG) << "Adb successfully created";
  return ZX_OK;
}

zx_status_t Adb::InitWatcher(fidl::ClientEnd<fuchsia_io::Directory> svc_dir) {
  std::lock_guard reset_guard(reset_lock_);

  zx_status_t status = service_manager_.Init();
  if (status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Could not initialize service manager";
    return status;
  }

  zx_status_t watch_status = ZX_ERR_BAD_STATE;
  RunOnDispatcherSync([this, svc_dir = std::move(svc_dir), &watch_status]() mutable {
    svc_dir_ = std::move(svc_dir);
    watch_status = StartServiceWatcherOnDispatcher();
    if (watch_status != ZX_OK) {
      svc_dir_.reset();
    }
  });
  return watch_status;
}

zx_status_t Adb::StartServiceWatcherOnDispatcher() {
  service_watcher_.reset();
  service_watcher_.emplace(svc_dir_.borrow());
  zx::result result = service_watcher_->Begin(
      dispatcher_, [this](fidl::ClientEnd<fuchsia_hardware_adb::Device> client) {
        OnDeviceFound(std::move(client));
      });
  if (result.is_error()) {
    service_watcher_.reset();
    return result.error_value();
  }
  FX_LOGS(INFO) << "Watching " << fuchsia_hardware_adb::Service::Name << " for USB ADB device";
  return ZX_OK;
}

void Adb::OnDeviceFound(fidl::ClientEnd<fuchsia_hardware_adb::Device> client) {
  if (device_client_.is_valid() || !client.is_valid()) {
    return;
  }
  device_client_ = std::move(client);
  if (StartUsbAdbImplOnDispatcher() == ZX_OK) {
    service_watcher_.reset();
    return;
  }
  device_client_.reset();
}

void Adb::ResetTransportOnDispatcher() {
  handle_offline(&transport_);
  close_all_sockets(&transport_);
  if (auto connection = transport_.connection()) {
    connection->ClearWriteQueue();
  }
}

void Adb::RetireSessionOnDispatcher() {
  std::shared_ptr<UsbSession> old_session;
  {
    std::lock_guard lock(session_mutex_);
    old_session = std::move(session_);
    impl_teardown_.reset();
    if (session_teardown_) {
      retired_teardowns_.push_back(std::move(session_teardown_));
    }
  }
  if (old_session) {
    old_session->BeginTeardown();
    old_session.reset();
  }
}

void Adb::RequestReconnect(const std::shared_ptr<UsbSession>& triggering_session) {
  if (active_session_.lock() != triggering_session) {
    return;
  }
  active_session_.reset();
  if (device_client_.is_valid()) {
    auto result = fidl::WireCall(device_client_)->StopAdb();
    if (!result.ok() || result->is_error()) {
      zx_status_t status = result.ok() ? result->error_value() : result.status();
      FX_PLOGS(WARNING, status) << "Failed to stop adb during mid-session reconnect";
    }
  }
  RetireSessionOnDispatcher();
  zx_status_t status = ReconnectOrWatchOnDispatcher();
  if (status != ZX_OK) {
    FX_PLOGS(WARNING, status) << "Failed to restart UsbAdbImpl after mid-session CNXN";
  }
}

void Adb::OnImplError(const std::shared_ptr<UsbSession>& session, fidl::UnbindInfo info) {
  if (info.reason() == fidl::Reason::kDispatcherError || active_session_.lock() != session) {
    return;
  }
  FX_LOGS(INFO) << "UsbAdbImpl disconnected (" << info.FormatDescription()
                << "); waiting for reconnect";
  active_session_.reset();
  RetireSessionOnDispatcher();
  (void)ReconnectOrWatchOnDispatcher();
}

zx_status_t Adb::ReconnectOrWatchOnDispatcher() {
  ResetTransportOnDispatcher();
  if (auto connection = transport_.connection()) {
    connection->Stop();
    transport_.SetConnection(nullptr);
  }

  // If the same Device instance is still alive (for example during Reset() or when
  // usb-adb-function bounces USB mid-session), re-bind UsbAdbImpl on it directly; otherwise watch
  // for a new service instance.
  zx_status_t status = StartUsbAdbImplOnDispatcher();
  if (status != ZX_OK) {
    device_client_.reset();
    if (svc_dir_.is_valid()) {
      if (zx_status_t watch_status = StartServiceWatcherOnDispatcher(); watch_status != ZX_OK) {
        FX_PLOGS(ERROR, watch_status) << "Failed to watch " << fuchsia_hardware_adb::Service::Name;
      }
    }
  }
  return status;
}

zx_status_t Adb::StartUsbAdbImplOnDispatcher() {
  if (!device_client_.is_valid()) {
    return ZX_ERR_NOT_CONNECTED;
  }
  ZX_ASSERT(!transport_.connection());
  auto ends = fidl::CreateEndpoints<fuchsia_hardware_adb::UsbAdbImpl>();
  if (!ends.is_ok()) {
    return ends.status_value();
  }
  auto bulk_out_ends = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  if (!bulk_out_ends.is_ok()) {
    return bulk_out_ends.status_value();
  }
  auto bulk_in_ends = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  if (!bulk_in_ends.is_ok()) {
    return bulk_in_ends.status_value();
  }

  auto result = fidl::WireCall(device_client_)
                    ->StartAdb(std::move(ends->server), std::move(bulk_out_ends->server),
                               std::move(bulk_in_ends->server));
  if (!result.ok() || result->is_error()) {
    zx_status_t status = result.ok() ? result->error_value() : result.status();
    // Log at INFO because OnImplError() and OnDeviceFound() probe instances that may be
    // unbinding or stale; Init() and Reset() log at higher severity on failure.
    FX_PLOGS(INFO, status) << "Could not call start for UsbAdbImpl";
    return status;
  }

  const size_t rx_slot_size = QueryBulkSlotSize(bulk_out_ends->client.borrow(), /*writable=*/false);
  const size_t tx_slot_size = QueryBulkSlotSize(bulk_in_ends->client.borrow(), /*writable=*/true);

  auto impl_teardown = std::make_shared<libsync::Completion>();
  auto session_teardown = std::make_shared<libsync::Completion>();
  auto session =
      std::make_shared<UsbSession>(static_cast<UsbSession::Delegate*>(this), rx_slot_size,
                                   tx_slot_size, session_teardown, session_inspect_);
  zx_status_t init_status =
      session->Init(std::move(ends->client), std::move(bulk_out_ends->client),
                    std::move(bulk_in_ends->client), dispatcher_, impl_teardown);
  if (init_status != ZX_OK) {
    return init_status;
  }
  {
    std::lock_guard lock(session_mutex_);
    std::erase_if(retired_teardowns_,
                  [](const std::shared_ptr<libsync::Completion>& c) { return c->signaled(); });
    session_ = session;
    session_teardown_ = std::move(session_teardown);
    impl_teardown_ = std::move(impl_teardown);
  }
  active_session_ = session;

  auto fd_connection =
      std::make_unique<BlockingConnectionAdapter>(std::make_unique<FdConnection>(this));
  transport_.SetConnection(std::move(fd_connection));
  transport_.connection()->Start();
  FX_LOGS(INFO) << "Bound UsbAdbImpl";
  return ZX_OK;
}

void Adb::TeardownSession() {
  std::shared_ptr<UsbSession> session;
  std::shared_ptr<libsync::Completion> teardown;
  std::vector<std::shared_ptr<libsync::Completion>> retired;
  {
    std::lock_guard lock(session_mutex_);
    session = std::move(session_);
    teardown = std::move(session_teardown_);
    retired = std::move(retired_teardowns_);
    impl_teardown_.reset();
  }
  if (session) {
    session->BeginTeardown();
    session.reset();
  }
  if (auto connection = transport_.connection()) {
    connection->Stop();
  }
  transport_.online = false;
  if (teardown) {
    teardown->Wait();
  }
  for (const auto& prev : retired) {
    if (prev) {
      prev->Wait();
    }
  }
}

zx::result<std::unique_ptr<Adb>> Adb::Create(async_dispatcher_t* dispatcher,
                                             inspect::Node* inspect_root) {
  auto adb = std::make_unique<Adb>(dispatcher, inspect_root);
  if (!adb) {
    return zx::error(ZX_ERR_NO_RESOURCES);
  }

  zx::result svc_dir = component::OpenServiceRoot();
  if (svc_dir.is_error()) {
    FX_PLOGS(ERROR, svc_dir.error_value()) << "Could not open /svc";
    return svc_dir.take_error();
  }

  if (zx_status_t status = adb->InitWatcher(std::move(svc_dir.value())); status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Could not start adb";
    return zx::error(status);
  }

  return zx::ok(std::move(adb));
}

Adb::~Adb() {
  bool dispatcher_running = RunOnDispatcherSync([this] {
    service_watcher_.reset();
    svc_dir_.reset();
    active_session_.reset();
    device_client_.reset();
  });

  TeardownSession();

  // Close transport sockets on |dispatcher_| because their async::WaitMethod objects and the
  // socket lists are single-threaded on |dispatcher_|, falling back to the caller thread only if
  // |dispatcher_| has already shut down.
  if (!dispatcher_running || !RunOnDispatcherSync([this] { ResetTransportOnDispatcher(); })) {
    service_watcher_.reset();
    svc_dir_.reset();
    active_session_.reset();
    device_client_.reset();
    ResetTransportOnDispatcher();
  }

  if (auto connection = transport_.connection()) {
    connection->Stop();
    transport_.SetConnection(nullptr);
  }
}

zx_status_t Adb::Reset() {
  std::lock_guard reset_guard(reset_lock_);

  fidl::UnownedClientEnd<fuchsia_hardware_adb::Device> device(ZX_HANDLE_INVALID);
  if (!RunOnDispatcherSync([this, &device] {
        active_session_.reset();
        device = device_client_.borrow();
      })) {
    return ZX_ERR_BAD_STATE;
  }

  if (!device.is_valid()) {
    return ZX_OK;
  }

  auto result = fidl::WireCall(device)->StopAdb();
  if (!result.ok() || result->is_error()) {
    zx_status_t status = result.ok() ? result->error_value() : result.status();
    FX_PLOGS(WARNING, status) << "Failed to stop adb";
  }

  TeardownSession();

  zx_status_t start_status = ZX_ERR_BAD_STATE;
  RunOnDispatcherSync([this, &start_status] { start_status = ReconnectOrWatchOnDispatcher(); });
  if (start_status != ZX_OK) {
    FX_PLOGS(WARNING, start_status) << "Could not restart UsbAdbImpl";
  }
  return start_status;
}

}  // namespace adb
