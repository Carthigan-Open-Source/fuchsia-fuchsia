// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb.h"

#include <lib/async/cpp/task.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/syslog/cpp/macros.h>

#include <atomic>

#include "src/developer/adb/third_party/adb/adb-protocol.h"
#include "src/developer/adb/third_party/adb/socket.h"

namespace adb {

void Adb::ReceiveCallback(
    uint64_t generation,
    fidl::WireUnownedResult<fuchsia_hardware_adb::UsbAdbImpl::Receive>& result) {
  if (generation != impl_generation_) {
    return;
  }
  receive_pending_ = false;
  if (!result.ok()) {
    // Peer-close and transport errors are handled by OnImplError().
    if (result.is_peer_closed() || result.is_canceled()) {
      FX_PLOGS(INFO, result.status()) << "Connection to underlying UsbAdbImpl closed.";
      return;
    }
    FX_PLOGS(ERROR, result.status()) << "Connection to underlying UsbAdbImpl failed.";
    return;
  }
  fit::result response = result.value();
  if (response.is_error() && response.error_value() == ZX_ERR_BAD_STATE) {
    FX_PLOGS(INFO, response.error_value()) << "USB ADB interface offline; waiting for online event";
    ResetTransportOnDispatcher();
    return;
  }

  QueueReceive();
  if (response.is_error()) {
    FX_PLOGS(ERROR, response.error_value()) << "Failed result";
    return;
  }

  size_t data_left = response.value()->data.size();
  size_t offset = 0;
  size_t copy_len = 0;
  bool complete = false;
  size_t write_len = 0;
  std::unique_ptr<apacket> packet;

  FX_LOGS(DEBUG) << "Start: data left " << data_left << " offset " << offset << " copy_len "
                 << copy_len << " write len " << write_len << " complete " << complete;
  while (data_left) {
    if (packet) {
      FX_LOGS(DEBUG) << "loop running again";
    } else if (pending_packet_) {
      packet = std::move(pending_packet_);
      write_len = copied_len_;
      copied_len_ = 0;
      FX_LOGS(DEBUG) << "Reusing last times packet";
    } else {
      packet = std::make_unique<apacket>();
      write_len = 0;
      FX_LOGS(DEBUG) << "New packet";
    }

    // Header copying
    if (write_len < sizeof(packet->msg)) {
      // header not complete. Let's write header
      size_t header_need = sizeof(packet->msg) - write_len;
      if (data_left >= header_need) {
        complete = true;
        copy_len = header_need;
      } else {
        complete = false;
        copy_len = data_left;
        FX_LOGS(DEBUG) << "Short header";
      }

      memcpy(reinterpret_cast<uint8_t*>(&packet->msg) + write_len, response->data.data() + offset,
             copy_len);
      data_left -= copy_len;
      offset += copy_len;
      write_len += copy_len;

      FX_LOGS(DEBUG) << "Loop Hdr: data left " << data_left << " offset " << offset << " copy_len "
                     << copy_len << " write len " << write_len << " complete " << complete;
      if (!complete) {
        continue;
      }

      if (!check_header(packet.get(), &transport_)) {
        FX_LOGS(ERROR) << "Invalid header received";
        return;
      }
      packet->payload.resize(packet->msg.data_length);
    }

    if (packet->msg.data_length) {
      if (packet->msg.data_length - (write_len - sizeof(packet->msg)) <= data_left) {
        copy_len = packet->msg.data_length - (write_len - sizeof(packet->msg));
        complete = true;
      } else {
        FX_LOGS(DEBUG) << "Short payload";
        complete = false;
        copy_len = data_left;
      }
      memcpy(packet->payload.data() + write_len - sizeof(packet->msg),
             response->data.data() + offset, copy_len);
      data_left -= copy_len;
      offset += copy_len;
      write_len += copy_len;
      FX_LOGS(DEBUG) << "Loop pyld: data left " << data_left << " offset " << offset << " copy_len "
                     << copy_len << " write len " << write_len << " complete " << complete;
    }
    if (complete) {
      if (packet->msg.command == A_CNXN) {
        if (auto connection = transport_.connection()) {
          connection->ClearWriteQueue();
        }
        AdvanceTxEpochOnline();
      }
      transport_.HandleRead(std::move(packet));
      write_len = 0;
    } else {
      continue;
    }
  }

  if (!complete && packet) {
    pending_packet_ = std::move(packet);
    copied_len_ = write_len;
    FX_LOGS(DEBUG) << "Storing incomplete packet " << write_len;
  }

  FX_LOGS(DEBUG) << "End: data left " << data_left << " offset " << offset << " copy_len "
                 << copy_len << " write len " << write_len << " complete " << complete;
}

void Adb::AdvanceTxEpochOnline() {
  uint64_t cur = tx_state_.load(std::memory_order_relaxed);
  uint64_t next;
  do {
    next = (cur & ~kTxOfflineBit) + kTxEpochStep;
  } while (!tx_state_.compare_exchange_weak(cur, next, std::memory_order_release,
                                            std::memory_order_relaxed));
}

bool Adb::SendUsbPacket(uint8_t* buf, size_t len) {
  static std::atomic<uint32_t> payload_cnt = 0;
  static std::atomic<size_t> total_sent = 0;

  uint32_t count = payload_cnt.fetch_add(1, std::memory_order_relaxed) + 1;

  const uint64_t tx_state = tx_state_.load(std::memory_order_acquire);
  if (tx_state & kTxOfflineBit) {
    FX_LOGS(DEBUG) << "Packet " << count << " dropped, USB ADB offline";
    return false;
  }

  auto impl = GetImpl();
  if (!impl.is_valid()) {
    FX_LOGS(WARNING) << "Packet " << count << " dropped, UsbAdbImpl not connected";
    return false;
  }

  bool success = false;
  // TODO(https://fxbug.dev/584844411): Pipeline async QueueTx calls for bulk TX throughput.
  auto result = impl.sync()->QueueTx(fidl::VectorView<uint8_t>::FromExternal(buf, len));
  if (!result.ok() || result->is_error()) {
    zx_status_t status = result.ok() ? result->error_value() : result.status();
    if (!result.ok() || status == ZX_ERR_BAD_STATE || status == ZX_ERR_CANCELED) {
      uint64_t expected = tx_state;
      tx_state_.compare_exchange_strong(expected, tx_state | kTxOfflineBit,
                                        std::memory_order_release, std::memory_order_relaxed);
    }
    FX_PLOGS(WARNING, status) << "Packet " << count << " send failed";
  } else {
    size_t sent = total_sent.fetch_add(len, std::memory_order_relaxed) + len;
    FX_LOGS(DEBUG) << "sent packet " << count << " of len " << len << " total " << sent;
    success = true;
  }
  FX_LOGS(DEBUG) << "queued packet " << count << " " << success;
  return success;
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

fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> Adb::GetImpl() {
  std::lock_guard lock(impl_lock_);
  if (!impl_.is_valid()) {
    return {};
  }
  return impl_.Clone();
}

void Adb::QueueReceive() {
  if (receive_pending_) {
    return;
  }
  auto impl = GetImpl();
  if (!impl.is_valid()) {
    return;
  }
  receive_pending_ = true;
  const uint64_t generation = impl_generation_;
  impl->Receive().Then(
      [this,
       generation](fidl::WireUnownedResult<fuchsia_hardware_adb::UsbAdbImpl::Receive>& result) {
        ReceiveCallback(generation, result);
      });
}

void Adb::ResetTransportOnDispatcher() {
  tx_state_.fetch_or(kTxOfflineBit, std::memory_order_release);
  pending_packet_.reset();
  copied_len_ = 0;
  handle_offline(&transport_);
  close_all_sockets(&transport_);
  if (auto connection = transport_.connection()) {
    connection->ClearWriteQueue();
  }
}

void Adb::OnStatusChanged(uint64_t generation, fuchsia_hardware_adb::wire::StatusFlags status) {
  if (generation != impl_generation_) {
    return;
  }
  if (status & fuchsia_hardware_adb::wire::StatusFlags::kOnline) {
    FX_LOGS(INFO) << "USB ADB interface online";
    QueueReceive();
  } else {
    FX_LOGS(INFO) << "USB ADB interface offline";
    ResetTransportOnDispatcher();
  }
}

void Adb::OnImplError(uint64_t generation, fidl::UnbindInfo info) {
  if (info.reason() == fidl::Reason::kDispatcherError || generation != impl_generation_) {
    return;
  }
  FX_LOGS(INFO) << "UsbAdbImpl disconnected (" << info.FormatDescription()
                << "); waiting for reconnect";

  ++impl_generation_;
  receive_pending_ = false;
  {
    fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> old_impl;
    {
      std::lock_guard lock(impl_lock_);
      old_impl = std::move(impl_);
      impl_teardown_.reset();
    }
    if (old_impl.is_valid()) {
      old_impl.AsyncTeardown();
    }
  }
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
  auto ends = fidl::CreateEndpoints<fuchsia_hardware_adb::UsbAdbImpl>();
  if (!ends.is_ok()) {
    return ends.status_value();
  }

  auto result = fidl::WireCall(device_client_)->StartAdb(std::move(ends->server), {}, {});
  if (!result.ok() || result->is_error()) {
    zx_status_t status = result.ok() ? result->error_value() : result.status();
    // Log at INFO because OnImplError() and OnDeviceFound() probe instances that may be
    // unbinding or stale; Init() and Reset() log at higher severity on failure.
    FX_PLOGS(INFO, status) << "Could not call start for UsbAdbImpl";
    return status;
  }

  AdvanceTxEpochOnline();
  pending_packet_.reset();
  copied_len_ = 0;
  receive_pending_ = false;

  auto fd_connection =
      std::make_unique<BlockingConnectionAdapter>(std::make_unique<FdConnection>(this));
  transport_.SetConnection(std::move(fd_connection));
  transport_.connection()->Start();

  const uint64_t generation = ++impl_generation_;
  auto teardown = std::make_shared<libsync::Completion>();
  fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> impl(
      std::move(ends->client), dispatcher_,
      std::make_unique<ImplEventHandler>(this, generation, teardown));
  {
    std::lock_guard lock(impl_lock_);
    impl_ = std::move(impl);
    impl_teardown_ = std::move(teardown);
  }
  FX_LOGS(INFO) << "Bound UsbAdbImpl (generation=" << generation << ")";
  QueueReceive();
  return ZX_OK;
}

void Adb::TeardownImplClient() {
  std::shared_ptr<libsync::Completion> teardown;
  {
    fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> old_impl;
    {
      std::lock_guard lock(impl_lock_);
      old_impl = std::move(impl_);
      teardown = std::move(impl_teardown_);
    }
    if (old_impl.is_valid()) {
      old_impl.AsyncTeardown();
    }
  }
  tx_state_.fetch_or(kTxOfflineBit, std::memory_order_release);
  transport_.online = false;
  if (teardown) {
    teardown->Wait();
  }
}

zx::result<std::unique_ptr<Adb>> Adb::Create(async_dispatcher_t* dispatcher) {
  auto adb = std::make_unique<Adb>(dispatcher);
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
    ++impl_generation_;
    receive_pending_ = false;
    device_client_.reset();
  });

  TeardownImplClient();

  // Close transport sockets on |dispatcher_| because their async::WaitMethod objects and the
  // socket lists are single-threaded on |dispatcher_|, falling back to the caller thread only if
  // |dispatcher_| has already shut down.
  if (!dispatcher_running || !RunOnDispatcherSync([this] { ResetTransportOnDispatcher(); })) {
    service_watcher_.reset();
    svc_dir_.reset();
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
        ++impl_generation_;
        receive_pending_ = false;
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

  TeardownImplClient();

  zx_status_t start_status = ZX_ERR_BAD_STATE;
  RunOnDispatcherSync([this, &start_status] { start_status = ReconnectOrWatchOnDispatcher(); });
  if (start_status != ZX_OK) {
    FX_PLOGS(WARNING, start_status) << "Could not restart UsbAdbImpl";
  }
  return start_status;
}

}  // namespace adb
