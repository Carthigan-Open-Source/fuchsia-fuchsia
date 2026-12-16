// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb.h"

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fit/defer.h>
#include <lib/sync/cpp/completion.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/clock.h>

#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <cstring>
#include <memory>
#include <mutex>
#include <optional>
#include <queue>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <gtest/gtest.h>

#include "fake-endpoint-server.h"
#include "src/developer/adb/bin/adb/state-controller.h"
#include "src/developer/adb/third_party/adb/socket.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace adb {

using namespace component_testing;

class FakeAdbDriver {
 public:
  explicit FakeAdbDriver() : impl_(this), device_(this) {}

  bool expectations_empty() const {
    return device_.expect_start_.load() == 0 && impl_.bulk_in_.expectations_empty() &&
           impl_.bulk_out_.expectations_empty();
  }

  template <typename Pred>
  void WaitUntil(Pred pred) {
    std::unique_lock<std::mutex> lock(state_mutex_);
    state_cv_.wait(lock, pred);
  }

  void WaitForExpectations() {
    WaitUntil([this]() { return expectations_empty(); });
  }

  void NotifyStateChanged() {
    {
      std::lock_guard<std::mutex> lock(state_mutex_);
    }
    state_cv_.notify_all();
  }

  // Helper functions to test ADB Protocol
  void ExpectStart() {
    device_.expect_start_++;
    NotifyStateChanged();
  }

  void ExpectQueueTx(uint32_t options, std::vector<uint8_t> buffer) {
    impl_.bulk_in_.ExpectTx(std::move(buffer));
  }
  void ExpectQueueTx(uint32_t options, apacket packet) {
    ExpectQueueTx(options, std::vector<uint8_t>(reinterpret_cast<uint8_t*>(&packet),
                                                reinterpret_cast<uint8_t*>(&packet) +
                                                    sizeof(packet.msg) + packet.payload.size()));
  }
  void SendConnect(bool delayed_ack = false) {
    apacket packet{
        .msg = {
            .command = A_CNXN,
            .arg0 = A_VERSION,
            .arg1 = MAX_PAYLOAD,
            .data_length = 234,
            .data_check = 0x5b44,
            .magic = A_CNXN ^ 0xffffffff,
        },
        .payload = {},
    };
    impl_.ExpectReceive(std::move(packet));
    std::string connection_string =
        delayed_ack ? "host::features=shell_v2,cmd,stat_v2,ls_v2,fixed_pu,delayed_ack;"
                    : "host::features=shell_v2,cmd,stat_v2,ls_v2,fixed_pu";
    std::vector<uint8_t> data = {connection_string.begin(), connection_string.end()};
    data.resize(234);
    impl_.ExpectReceive(std::move(data));
  }

  void SendOpen(std::vector<uint8_t> data, uint32_t arg1 = 0) {
    impl_.ExpectReceive({.msg = {
                             .command = A_OPEN,
                             .arg0 = 1,  // local-id:1
                             .arg1 = arg1,
                             .data_length = static_cast<uint32_t>(data.size()),
                             .data_check = 0,
                             .magic = A_OPEN ^ 0xffffffff,
                         },
                         .payload = {data.begin(), data.end()}});
  }

  void SendWrite(std::vector<uint8_t> data) {
    impl_.ExpectReceive({.msg = {
                             .command = A_WRTE,
                             .arg0 = 1,  // local-id:1
                             .arg1 = 1,  // remote-id: 1
                             .data_length = static_cast<uint32_t>(data.size()),
                             .data_check = 0,
                             .magic = A_WRTE ^ 0xffffffff,
                         },
                         .payload = {data.begin(), data.end()}});
  }

  void SendClose() {
    impl_.ExpectReceive({.msg = {
                             .command = A_CLSE,
                             .arg0 = 1,  // local-id:1
                             .arg1 = 1,  // remote-id: 1
                             .data_length = 0,
                             .data_check = 0,
                             .magic = A_CLSE ^ 0xffffffff,
                         },
                         .payload = {}});
  }

  void TearDown() {
    impl_.Close();
    impl_.loop_.Shutdown();

    EXPECT_EQ(device_.expect_start_.load(), 0UL);
    EXPECT_TRUE(impl_.bulk_in_.expectations_empty());
    EXPECT_TRUE(impl_.bulk_out_.expectations_empty());
  }

  friend class DeviceServer;
  friend class UsbAdbImplServer;

  class UsbAdbImplServer : public fidl::Server<fuchsia_hardware_adb::UsbAdbImpl> {
   public:
    explicit UsbAdbImplServer(FakeAdbDriver* driver)
        : bulk_out_([driver]() { driver->NotifyStateChanged(); }),
          bulk_in_([driver]() { driver->NotifyStateChanged(); }),
          loop_(&kAsyncLoopConfigNeverAttachToThread) {
      EXPECT_EQ(loop_.StartThread("adb-test-impl-thread"), ZX_OK);
    }

    ~UsbAdbImplServer() override {
      Close();
      // Shut down before member destructors run so safety does not depend on |loop_| being last.
      loop_.Shutdown();
    }

    void Bind(fidl::ServerEnd<fuchsia_hardware_adb::UsbAdbImpl> server,
              fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out,
              fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in) {
      Close();
      bulk_out_.Bind(loop_.dispatcher(), std::move(bulk_out));
      bulk_in_.Bind(loop_.dispatcher(), std::move(bulk_in));
      auto unbound = std::make_shared<libsync::Completion>();
      fbl::AutoLock _(&lock_);
      unbound_ = unbound;
      binding_.emplace(fidl::BindServer(
          loop_.dispatcher(), std::move(server), this,
          [unbound](UsbAdbImplServer*, fidl::UnbindInfo,
                    fidl::ServerEnd<fuchsia_hardware_adb::UsbAdbImpl>) { unbound->Signal(); }));
      fidl::Status status = fidl::WireSendEvent(*binding_)->OnStatusChanged(
          fuchsia_hardware_adb::wire::StatusFlags::kOnline);
      EXPECT_TRUE(status.ok());
    }

    void Close() {
      bulk_out_.Close();
      bulk_in_.Close();
      std::shared_ptr<libsync::Completion> unbound;
      {
        fbl::AutoLock _(&lock_);
        if (binding_.has_value()) {
          binding_->Unbind();
          binding_.reset();
        }
        unbound = std::move(unbound_);
      }
      if (unbound) {
        unbound->Wait();
      }
    }

    void SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags flags) {
      fbl::AutoLock _(&lock_);
      ASSERT_TRUE(binding_.has_value());
      EXPECT_TRUE(fidl::WireSendEvent(*binding_)->OnStatusChanged(flags).ok());
    }

    void QueueTx(QueueTxRequest&, QueueTxCompleter::Sync& completer) override {
      completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
    }

    void Receive(ReceiveCompleter::Sync& completer) override {
      completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
    }

    void ExpectReceive(std::vector<uint8_t> vec) { bulk_out_.ExpectReceive(std::move(vec)); }

    void ExpectReceive(apacket packet) {
      std::vector<uint8_t> vec;
      std::copy(reinterpret_cast<uint8_t*>(&packet.msg),
                reinterpret_cast<uint8_t*>(&packet.msg) + sizeof(amessage),
                std::back_inserter(vec));
      std::copy(packet.payload.data(), packet.payload.data() + packet.payload.size(),
                std::back_inserter(vec));
      ExpectReceive(std::move(vec));
    }

    void ExpectReceiveError(zx_status_t status) { bulk_out_.ExpectReceiveError(status); }

    void WaitForRxArmed() { bulk_out_.WaitForArmed(); }

    FakeRxEndpointServer bulk_out_;
    FakeTxEndpointServer bulk_in_;
    async::Loop loop_;

   private:
    friend class FakeAdbDriver;
    friend class AdbTest;

    fbl::Mutex lock_;
    std::shared_ptr<libsync::Completion> unbound_ __TA_GUARDED(lock_);
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_adb::UsbAdbImpl>> binding_
        __TA_GUARDED(lock_);
  } impl_;

  class DeviceServer : public fidl::Server<fuchsia_hardware_adb::Device> {
   public:
    explicit DeviceServer(FakeAdbDriver* adb)
        : driver_(adb), impl_(&adb->impl_), loop_(&kAsyncLoopConfigNeverAttachToThread) {
      EXPECT_EQ(loop_.StartThread("adb-test-device-thread"), ZX_OK);
    }

    ~DeviceServer() override {
      Close();
      // Shut down before member destructors run so safety does not depend on |loop_| being last.
      loop_.Shutdown();
    }

    void Bind(fidl::ServerEnd<fuchsia_hardware_adb::Device> server) {
      Close();
      auto unbound = std::make_shared<libsync::Completion>();
      fbl::AutoLock _(&lock_);
      unbound_ = unbound;
      binding_.emplace(fidl::BindServer(
          loop_.dispatcher(), std::move(server), this,
          [unbound](DeviceServer*, fidl::UnbindInfo,
                    fidl::ServerEnd<fuchsia_hardware_adb::Device>) { unbound->Signal(); }));
    }

    void Close() {
      std::shared_ptr<libsync::Completion> unbound;
      {
        fbl::AutoLock _(&lock_);
        if (binding_.has_value()) {
          binding_->Unbind();
          binding_.reset();
        }
        unbound = std::move(unbound_);
      }
      if (unbound) {
        unbound->Wait();
      }
    }

    void StartAdb(StartAdbRequest& request, StartAdbCompleter::Sync& completer) override {
      if (expect_start_.load() == 0) {
        ADD_FAILURE() << "Unexpected StartAdb call";
        completer.Reply(fit::error(ZX_ERR_BAD_STATE));
        driver_->NotifyStateChanged();
        return;
      }
      ASSERT_TRUE(request.bulk_out().is_valid());
      ASSERT_TRUE(request.bulk_in().is_valid());
      impl_->Bind(std::move(request.interface()), std::move(request.bulk_out()),
                  std::move(request.bulk_in()));
      expect_start_--;
      driver_->NotifyStateChanged();

      completer.Reply(fit::success());
    }

    void StopAdb(StopAdbCompleter::Sync& completer) override {
      stop_called_++;
      if (on_stop_) {
        on_stop_();
      }
      driver_->NotifyStateChanged();
      completer.Reply(fit::success());
    }

    std::atomic_uint32_t stop_called_ = 0;
    fit::closure on_stop_;

   private:
    friend class FakeAdbDriver;
    FakeAdbDriver* driver_;
    UsbAdbImplServer* impl_;

    std::atomic_uint32_t expect_start_ = 0;
    fbl::Mutex lock_;
    std::shared_ptr<libsync::Completion> unbound_ __TA_GUARDED(lock_);
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_adb::Device>> binding_
        __TA_GUARDED(lock_);
    async::Loop loop_;
  } device_;

 private:
  std::mutex state_mutex_;
  std::condition_variable state_cv_;
};

class FakeAdb : public Adb, public component_testing::LocalComponentImpl {
 public:
  explicit FakeAdb(async_dispatcher_t* dispatcher) : Adb(dispatcher) {}

  // component_testing::LocalComponentImpl methods
  void OnStart() override { started_ = true; }

  bool IsStarted() const { return started_; }

  void OnStop() override { started_ = false; }

  zx::result<zx::socket> GetServiceSocket(std::string_view service_name,
                                          std::string_view args) override {
    if (!client_.is_valid()) {
      return zx::error(ZX_ERR_INTERNAL);
    }
    return zx::ok(std::move(client_));
  }

  bool SendUsbPacket(uint8_t* buf, size_t len) override {
    bool ok = Adb::SendUsbPacket(buf, len);
    if (!ok) {
      uint32_t count = failed_sends_.fetch_add(1, std::memory_order_acq_rel) + 1;
      uint32_t target = target_failed_sends_.load(std::memory_order_acquire);
      if (target > 0 && count >= target) {
        failed_sends_reached_.Signal();
      }
    }
    return ok;
  }

  void ExpectFailedSends(uint32_t count) {
    failed_sends_.store(0, std::memory_order_release);
    failed_sends_reached_.Reset();
    target_failed_sends_.store(count, std::memory_order_release);
  }

  void WaitForFailedSends() { failed_sends_reached_.Wait(); }

  void SetServiceSocket(zx::socket client) { client_ = std::move(client); }

 private:
  friend class AdbTest;

  bool started_ = false;
  zx::socket client_;
  std::atomic<uint32_t> failed_sends_ = 0;
  std::atomic<uint32_t> target_failed_sends_ = 0;
  libsync::Completion failed_sends_reached_;
};

class AdbTest : public testing::Test {
 public:
  AdbTest()
      : fidl_loop_(&kAsyncLoopConfigNeverAttachToThread),
        dev_(std::make_unique<FakeAdb>(fidl_loop_.dispatcher())) {
    EXPECT_EQ(fidl_loop_.StartThread("adb-test-fidl-thread"), ZX_OK);
  }

  void SetUp() override {
    auto [client, server] = fidl::Endpoints<fuchsia_hardware_adb::Device>::Create();
    fake_driver_.device_.Bind(std::move(server));
    fake_driver_.ExpectStart();
    EXPECT_EQ(dev_->Init(std::move(client)), ZX_OK);
  }

  void TearDown() override {
    fake_driver_.WaitForExpectations();
    dev_.reset();
    fake_driver_.TearDown();
    fidl_loop_.Shutdown();
    set_system_type(kCsDevice);
  }

 protected:
  void WaitForImplTeardown() {
    std::shared_ptr<libsync::Completion> teardown;
    {
      std::lock_guard lock(dev_->session_mutex_);
      teardown = dev_->impl_teardown_;
    }
    if (teardown) {
      teardown->Wait();
    }
  }

  void SyncFidlLoop() {
    libsync::Completion done;
    ASSERT_EQ(async::PostTask(fidl_loop_.dispatcher(), [&]() { done.Signal(); }), ZX_OK);
    done.Wait();
  }

  void QueueTransportPacket(apacket* packet) { send_packet(packet, &dev_->transport_); }
  bool is_transport_online() const { return dev_->transport_.online.load(); }
  static zx_status_t InitWatcher(Adb* adb, fidl::ClientEnd<fuchsia_io::Directory> svc_dir) {
    return adb->InitWatcher(std::move(svc_dir));
  }

  void SendConnect(FakeAdbDriver* driver, std::string_view system_type = "device",
                   bool delayed_ack = false) {
    std::string connection_string = std::string(system_type) +
                                    "::ro.product.name=zircon;ro.product.model=zircon;"
                                    "ro.product.device=zircon;";
    driver->ExpectQueueTx(0, {
                                 .msg = {
                                     .command = A_CNXN,
                                     .arg0 = A_VERSION,
                                     .arg1 = MAX_PAYLOAD,
                                     .data_length = static_cast<uint32_t>(connection_string.size()),
                                     .data_check = 0,
                                     .magic = A_CNXN ^ 0xffffffff,
                                 },
                                 .payload = {},
                             });
    driver->ExpectQueueTx(0,
                          std::vector<uint8_t>(connection_string.begin(), connection_string.end()));
    driver->SendConnect(delayed_ack);
    driver->WaitForExpectations();
    SyncFidlLoop();
  }

  void SendConnect(std::string_view system_type = "device", bool delayed_ack = false) {
    SendConnect(&fake_driver_, system_type, delayed_ack);
  }

  async::Loop fidl_loop_;
  FakeAdbDriver fake_driver_;
  std::unique_ptr<FakeAdb> dev_;
};

TEST_F(AdbTest, SendUsbPacketTest) {
  uint8_t test[] = {0x00, 0x01, 0x02, 0x03, 0x04, 0x05};
  fake_driver_.ExpectQueueTx(0, std::vector(test, test + sizeof(test)));
  EXPECT_TRUE(dev_->SendUsbPacket(test, sizeof(test)));
  fake_driver_.WaitForExpectations();
}

TEST_F(AdbTest, ConnectTest) { SendConnect(); }

TEST_F(AdbTest, SplitHeaderConnectTest) {
  std::string connection_string =
      "device::ro.product.name=zircon;ro.product.model=zircon;ro.product.device=zircon;";
  fake_driver_.ExpectQueueTx(0,
                             {
                                 .msg = {
                                     .command = A_CNXN,
                                     .arg0 = A_VERSION,
                                     .arg1 = MAX_PAYLOAD,
                                     .data_length = static_cast<uint32_t>(connection_string.size()),
                                     .data_check = 0,
                                     .magic = A_CNXN ^ 0xffffffff,
                                 },
                                 .payload = {},
                             });
  fake_driver_.ExpectQueueTx(
      0, std::vector<uint8_t>(connection_string.begin(), connection_string.end()));

  amessage msg{
      .command = A_CNXN,
      .arg0 = A_VERSION,
      .arg1 = MAX_PAYLOAD,
      .data_length = 234,
      .data_check = 0x5b44,
      .magic = A_CNXN ^ 0xffffffff,
  };
  const auto* msg_bytes = reinterpret_cast<const uint8_t*>(&msg);
  constexpr size_t kFirstFragmentSize = 10;
  fake_driver_.impl_.ExpectReceive(std::vector<uint8_t>(msg_bytes, msg_bytes + kFirstFragmentSize));
  fake_driver_.impl_.ExpectReceive(
      std::vector<uint8_t>(msg_bytes + kFirstFragmentSize, msg_bytes + sizeof(amessage)));

  std::string host_banner = "host::features=shell_v2,cmd,stat_v2,ls_v2,fixed_pu";
  std::vector<uint8_t> payload(host_banner.begin(), host_banner.end());
  payload.resize(234);
  fake_driver_.impl_.ExpectReceive(std::move(payload));
}

TEST_F(AdbTest, OversizedPayloadHeaderRejectedTest) {
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Fatal)
      .BuildAndInitialize();
  auto restore_logs = fit::defer([this] {
    fake_driver_.WaitForExpectations();
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(fuchsia_logging::kDefaultLogLevel)
        .BuildAndInitialize();
  });

  // Header with untrusted data_length > MAX_PAYLOAD (0xffffffff).
  fake_driver_.impl_.ExpectReceive({
      .msg = {
          .command = A_CNXN,
          .arg0 = A_VERSION,
          .arg1 = MAX_PAYLOAD,
          .data_length = 0xffffffff,
          .data_check = 0,
          .magic = A_CNXN ^ 0xffffffff,
      },
      .payload = {},
  });

  // Subsequent valid A_CNXN should still succeed.
  SendConnect();
}

TEST_F(AdbTest, InvalidMagicHeaderRejectedTest) {
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Fatal)
      .BuildAndInitialize();
  auto restore_logs = fit::defer([this] {
    fake_driver_.WaitForExpectations();
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(fuchsia_logging::kDefaultLogLevel)
        .BuildAndInitialize();
  });

  // Split header with invalid magic, also exercising partial RX packet reset.
  amessage bad_msg{
      .command = A_CNXN,
      .arg0 = A_VERSION,
      .arg1 = MAX_PAYLOAD,
      .data_length = 234,
      .data_check = 0,
      .magic = 0,
  };
  const auto* bad_msg_bytes = reinterpret_cast<const uint8_t*>(&bad_msg);
  constexpr size_t kFirstFragmentSize = 10;
  fake_driver_.impl_.ExpectReceive(
      std::vector<uint8_t>(bad_msg_bytes, bad_msg_bytes + kFirstFragmentSize));
  fake_driver_.impl_.ExpectReceive(
      std::vector<uint8_t>(bad_msg_bytes + kFirstFragmentSize, bad_msg_bytes + sizeof(amessage)));

  // Subsequent valid A_CNXN should still succeed.
  SendConnect();
}

TEST_F(AdbTest, RecoveryConnectTest) {
  set_system_type(kCsRecovery);
  SendConnect("recovery");
}

TEST_F(AdbTest, ResetTest) {
  fake_driver_.ExpectStart();
  EXPECT_EQ(dev_->Reset(), ZX_OK);
  EXPECT_EQ(fake_driver_.device_.stop_called_.load(), 1UL);
  fake_driver_.WaitForExpectations();
}

TEST_F(AdbTest, ResetClearsIncompletePacketTest) {
  // Deliver a partial ADB header so UsbSession holds incomplete RX state.
  fake_driver_.impl_.WaitForRxArmed();
  fake_driver_.impl_.ExpectReceive(std::vector<uint8_t>(10, 0xff));
  fake_driver_.impl_.WaitForRxArmed();
  SyncFidlLoop();

  fake_driver_.ExpectStart();
  EXPECT_EQ(dev_->Reset(), ZX_OK);

  SendConnect();
}

TEST_F(AdbTest, ResetWhenDriverClosesImplDuringStopTest) {
  fake_driver_.device_.on_stop_ = [this]() {
    fake_driver_.impl_.Close();
    WaitForImplTeardown();
  };
  fake_driver_.ExpectStart();
  EXPECT_EQ(dev_->Reset(), ZX_OK);
  EXPECT_EQ(fake_driver_.device_.stop_called_.load(), 1UL);
  EXPECT_TRUE(fake_driver_.expectations_empty());

  SendConnect();
}

TEST_F(AdbTest, UsbStatusOfflineAndOnlineReconnectsTest) {
  SendConnect();
  EXPECT_TRUE(is_transport_online());

  // Deliver a partial ADB header before unplugging so reconnect verifies stale fragments are
  // cleared.
  fake_driver_.impl_.WaitForRxArmed();
  fake_driver_.impl_.ExpectReceive(std::vector<uint8_t>(10, 0xff));
  fake_driver_.impl_.WaitForRxArmed();
  SyncFidlLoop();

  // Simulate outgoing packets racing with passive USB disconnect: the in-flight bulk IN transfer is
  // canceled and subsequent stale writes must be dropped locally. Wait for the write thread to
  // observe the failed transfer and drop the second packet before proceeding.
  dev_->ExpectFailedSends(2);
  libsync::Completion tx_failed;
  fake_driver_.impl_.bulk_in_.set_next_tx_error(ZX_ERR_CANCELED, [&]() { tx_failed.Signal(); });
  for (int i = 0; i < 2; ++i) {
    apacket* p = get_apacket();
    p->msg.command = A_OKAY;
    QueueTransportPacket(p);
  }
  tx_failed.Wait();
  dev_->WaitForFailedSends();

  fake_driver_.impl_.ExpectReceiveError(ZX_ERR_BAD_STATE);
  fake_driver_.impl_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags{0});
  SyncFidlLoop();
  SyncFidlLoop();
  EXPECT_FALSE(is_transport_online());
  EXPECT_FALSE(fake_driver_.impl_.bulk_out_.is_armed());

  uint8_t offline_byte = 0x55;
  EXPECT_FALSE(dev_->SendUsbPacket(&offline_byte, sizeof(offline_byte)));

  fake_driver_.impl_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  fake_driver_.impl_.WaitForRxArmed();
  SendConnect();
}

TEST_F(AdbTest, ImplPeerClosedReconnectsTest) {
  SendConnect();

  fake_driver_.ExpectStart();
  fake_driver_.impl_.Close();
  fake_driver_.WaitForExpectations();
  fake_driver_.impl_.WaitForRxArmed();

  SendConnect();
}

TEST_F(AdbTest, ResetWhenUnboundReturnsOkTest) {
  auto unbound_adb = std::make_unique<FakeAdb>(fidl_loop_.dispatcher());
  EXPECT_EQ(unbound_adb->Reset(), ZX_OK);
}

TEST_F(AdbTest, WatcherRebindsAfterDeviceClosureTest) {
  async::Loop svc_loop(&kAsyncLoopConfigNeverAttachToThread);
  ASSERT_EQ(svc_loop.StartThread("adb-test-svc-thread"), ZX_OK);

  auto run_on_svc = [&](fit::closure task) {
    libsync::Completion done;
    ASSERT_EQ(async::PostTask(svc_loop.dispatcher(),
                              [task = std::move(task), &done]() mutable {
                                task();
                                done.Signal();
                              }),
              ZX_OK);
    done.Wait();
  };

  std::optional<component::OutgoingDirectory> outgoing;
  auto cleanup_outgoing = fit::defer([&] {
    run_on_svc([&] { outgoing.reset(); });
    svc_loop.Shutdown();
  });
  FakeAdbDriver watched_driver;

  auto publish_instance = [&](std::string_view instance) {
    fuchsia_hardware_adb::Service::InstanceHandler handler({
        .adb = [&watched_driver](fidl::ServerEnd<fuchsia_hardware_adb::Device> server) {
          watched_driver.device_.Bind(std::move(server));
        },
    });
    ASSERT_TRUE(
        outgoing->AddService<fuchsia_hardware_adb::Service>(std::move(handler), instance).is_ok());
  };

  auto [root_client, root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  run_on_svc([&] {
    outgoing.emplace(svc_loop.dispatcher());
    publish_instance("000");
    ASSERT_TRUE(outgoing->Serve(std::move(root_server)).is_ok());
  });

  zx::result svc_dir = component::OpenDirectoryAt(root_client, "svc");
  ASSERT_TRUE(svc_dir.is_ok()) << svc_dir.status_string();

  watched_driver.ExpectStart();
  auto watched_adb = std::make_unique<FakeAdb>(fidl_loop_.dispatcher());
  ASSERT_EQ(InitWatcher(watched_adb.get(), std::move(svc_dir.value())), ZX_OK);
  watched_driver.WaitForExpectations();
  watched_driver.impl_.WaitForRxArmed();
  SendConnect(&watched_driver);

  // Simulate peripheral driver unbind: remove the old service instance before closing Device and
  // UsbAdbImpl so the watcher fallback cannot re-open "000", then publish a new instance "001".
  run_on_svc(
      [&] { ASSERT_TRUE(outgoing->RemoveService<fuchsia_hardware_adb::Service>("000").is_ok()); });

  watched_driver.device_.Close();
  watched_driver.impl_.Close();
  watched_driver.ExpectStart();

  run_on_svc([&] { publish_instance("001"); });

  watched_driver.WaitForExpectations();
  watched_driver.impl_.WaitForRxArmed();
  SendConnect(&watched_driver);

  watched_adb.reset();
  watched_driver.TearDown();
}

TEST_F(AdbTest, StaleDisconnectCompletionDoesNotHaltNewOnlineEpochTest) {
  fake_driver_.impl_.WaitForRxArmed();

  // Transition offline and back online while the initial bulk OUT request is still in flight.
  fake_driver_.impl_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags(0));
  SyncFidlLoop();
  fake_driver_.impl_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  SyncFidlLoop();

  // Complete the stale request from the prior online epoch with ZX_ERR_IO_NOT_PRESENT; Adb must
  // ignore the stale error and keep RX armed for the active online epoch.
  fake_driver_.impl_.ExpectReceiveError(ZX_ERR_IO_NOT_PRESENT);
  fake_driver_.impl_.WaitForRxArmed();

  SendConnect();
}

TEST_F(AdbTest, IdleMidSessionCnxnResetsInPlaceTest) {
  SendConnect();
  fake_driver_.impl_.WaitForRxArmed();
  EXPECT_EQ(fake_driver_.device_.stop_called_.load(), 0UL);

  // Deliver a new host CNXN header at a clean packet boundary while both directions are idle.
  fake_driver_.impl_.ExpectReceive({
      .msg = {
          .command = A_CNXN,
          .arg0 = A_VERSION,
          .arg1 = MAX_PAYLOAD,
          .data_length = 234,
          .data_check = 0x5b44,
          .magic = A_CNXN ^ 0xffffffff,
      },
      .payload = {},
  });
  fake_driver_.impl_.WaitForRxArmed();
  SyncFidlLoop();

  // Queue a stale packet from the previous session ahead of handle_new_connection()'s reply.
  // UsbSession::SendPacket() must drop it and return false while
  // BlockingConnectionAdapter::write_thread_ stays alive across write errors and transmits the new
  // CNXN response without calling StopAdb().
  dev_->ExpectFailedSends(1);
  apacket* stale = get_apacket();
  stale->msg.command = A_OKAY;
  stale->msg.magic = A_OKAY ^ 0xffffffff;
  QueueTransportPacket(stale);
  dev_->WaitForFailedSends();

  std::string connection_string =
      "device::ro.product.name=zircon;ro.product.model=zircon;ro.product.device=zircon;";
  fake_driver_.ExpectQueueTx(0,
                             {
                                 .msg = {
                                     .command = A_CNXN,
                                     .arg0 = A_VERSION,
                                     .arg1 = MAX_PAYLOAD,
                                     .data_length = static_cast<uint32_t>(connection_string.size()),
                                     .data_check = 0,
                                     .magic = A_CNXN ^ 0xffffffff,
                                 },
                                 .payload = {},
                             });
  fake_driver_.ExpectQueueTx(
      0, std::vector<uint8_t>(connection_string.begin(), connection_string.end()));

  std::string host_banner = "host::features=shell_v2,cmd,stat_v2,ls_v2,fixed_pu";
  std::vector<uint8_t> banner(host_banner.begin(), host_banner.end());
  banner.resize(234);
  fake_driver_.impl_.ExpectReceive(std::move(banner));
  fake_driver_.WaitForExpectations();
  SyncFidlLoop();
  EXPECT_EQ(fake_driver_.device_.stop_called_.load(), 0UL);

  // Verify the transport write thread remains active for subsequent packets in the new session.
  apacket* follow_up = get_apacket();
  follow_up->msg.command = A_OKAY;
  follow_up->msg.arg0 = 7;
  follow_up->msg.arg1 = 8;
  follow_up->msg.magic = A_OKAY ^ 0xffffffff;
  fake_driver_.ExpectQueueTx(0, apacket{.msg = follow_up->msg, .payload = {}});
  QueueTransportPacket(follow_up);
  fake_driver_.WaitForExpectations();
  EXPECT_EQ(fake_driver_.device_.stop_called_.load(), 0UL);
}

TEST_F(AdbTest, MidSessionCnxnResetsConnectionTest) {
  SendConnect();
  fake_driver_.impl_.WaitForRxArmed();

  fake_driver_.ExpectStart();

  // Simulate an interrupted host transfer (one 512-byte full USB packet) followed by a new host
  // CNXN header short packet on the active session.
  amessage cnxn{
      .command = A_CNXN,
      .arg0 = A_VERSION,
      .arg1 = MAX_PAYLOAD,
      .data_length = 234,
      .data_check = 0x5b44,
      .magic = A_CNXN ^ 0xffffffff,
  };
  std::vector<uint8_t> interrupted_plus_cnxn(512 + sizeof(amessage), 0xaa);
  memcpy(interrupted_plus_cnxn.data() + 512, &cnxn, sizeof(amessage));
  fake_driver_.impl_.ExpectReceive(std::move(interrupted_plus_cnxn));

  fake_driver_.WaitUntil([this]() {
    return fake_driver_.device_.stop_called_.load() >= 1u && fake_driver_.expectations_empty();
  });

  SendConnect();
}

TEST_F(AdbTest, BusyTxMidSessionCnxnResetsConnectionTest) {
  SendConnect();
  fake_driver_.impl_.WaitForRxArmed();

  // Hold bulk IN so the write thread has a packet in flight when a new host CNXN arrives.
  fake_driver_.impl_.bulk_in_.set_hold_tx(true);
  apacket* pending = get_apacket();
  pending->msg.command = A_OKAY;
  pending->msg.magic = A_OKAY ^ 0xffffffff;
  QueueTransportPacket(pending);
  fake_driver_.impl_.bulk_in_.WaitForHeldTxCount(1);

  fake_driver_.ExpectStart();
  fake_driver_.impl_.ExpectReceive({
      .msg = {
          .command = A_CNXN,
          .arg0 = A_VERSION,
          .arg1 = MAX_PAYLOAD,
          .data_length = 234,
          .data_check = 0x5b44,
          .magic = A_CNXN ^ 0xffffffff,
      },
      .payload = {},
  });

  fake_driver_.WaitUntil([this]() {
    return fake_driver_.device_.stop_called_.load() >= 1u && fake_driver_.expectations_empty();
  });

  fake_driver_.impl_.bulk_in_.set_hold_tx(false);
  SendConnect();
}

TEST(StateControllerTest, SetSystemTypeHandlesResetError) {
  auto restore_type = fit::defer([prev = get_system_type()] { set_system_type(prev); });
  set_system_type(kCsRecovery);
  std::atomic<zx_status_t> reset_status = ZX_ERR_PEER_CLOSED;
  std::atomic<ConnectionState> expected_callback_state = kCsSideload;
  std::atomic_uint32_t reset_count = 0;

  StateControllerServer server;
  server.set_reset_callback([&]() {
    EXPECT_EQ(get_system_type(), expected_callback_state.load());
    reset_count++;
    return reset_status.load();
  });

  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_EQ(loop.StartThread("state-controller-test-thread"), ZX_OK);
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_hardware_adb::StateController>::Create();
  fidl::BindServer(loop.dispatcher(), std::move(server_end), &server);
  fidl::SyncClient<fuchsia_hardware_adb::StateController> client(std::move(client_end));

  auto failed = client->SetSystemType({fuchsia_hardware_adb::SystemType::kSideload});
  ASSERT_TRUE(failed.is_error());
  ASSERT_TRUE(failed.error_value().is_domain_error());
  EXPECT_EQ(failed.error_value().domain_error(), ZX_ERR_PEER_CLOSED);
  EXPECT_EQ(get_system_type(), kCsRecovery);
  EXPECT_EQ(reset_count.load(), 1u);

  // Requesting the restored system type after a failed reset must still reset adb because
  // UsbAdbImpl was stopped before StartUsbAdbImpl() failed.
  reset_status = ZX_OK;
  expected_callback_state = kCsRecovery;
  EXPECT_TRUE(client->SetSystemType({fuchsia_hardware_adb::SystemType::kRecovery}).is_ok());
  EXPECT_EQ(get_system_type(), kCsRecovery);
  EXPECT_EQ(reset_count.load(), 2u);

  // Repeating the active system type once healthy is a no-op.
  EXPECT_TRUE(client->SetSystemType({fuchsia_hardware_adb::SystemType::kRecovery}).is_ok());
  EXPECT_EQ(reset_count.load(), 2u);

  loop.Shutdown();
}

TEST_F(AdbTest, WriteFailureDoesNotStopTransportTest) {
  libsync::Completion tx_failed;
  fake_driver_.impl_.bulk_in_.set_next_tx_error(ZX_ERR_CANCELED, [&]() { tx_failed.Signal(); });
  apacket* p = get_apacket();
  p->msg.command = A_OKAY;
  QueueTransportPacket(p);
  tx_failed.Wait();

  SendConnect();
}

TEST_F(AdbTest, ResetWhileSendingTest) {
  // Outgoing packets sent via send_packet() on |transport_| race with StopAdb() closing UsbAdbImpl
  // and Reset() replacing the client and connection. Sends during the switch may fail or land on a
  // stopped connection, and the replacement connection must still transmit A_CNXN afterwards.
  fake_driver_.device_.on_stop_ = [this]() { fake_driver_.impl_.Close(); };
  fake_driver_.impl_.bulk_in_.set_ignore_tx_predicate([](const std::vector<uint8_t>& pkt) {
    if (pkt.size() != sizeof(amessage)) {
      return false;
    }
    amessage msg{};
    memcpy(&msg, pkt.data(), sizeof(amessage));
    return msg.command == A_OKAY;
  });
  std::atomic_bool stop = false;
  libsync::Completion sender_started;
  std::thread sender([this, &stop, &sender_started]() {
    while (!stop) {
      apacket* p = get_apacket();
      p->msg.command = A_OKAY;
      QueueTransportPacket(p);
      sender_started.Signal();
      // Sends to a torn down client fail and log a warning, so avoid spinning.
      zx::nanosleep(zx::deadline_after(zx::usec(10)));
    }
  });
  auto join_sender = fit::defer([&stop, &sender]() {
    stop = true;
    if (sender.joinable()) {
      sender.join();
    }
  });
  sender_started.Wait();

  constexpr uint32_t kResets = 20;
  for (uint32_t i = 0; i < kResets; i++) {
    fake_driver_.ExpectStart();
    EXPECT_EQ(dev_->Reset(), ZX_OK) << "at reset " << i;
  }
  join_sender.call();

  SendConnect();

  EXPECT_EQ(fake_driver_.device_.stop_called_.load(), kResets);
}

// Integration tests
class FakeAdbServiceProvider : public fidl::Server<fuchsia_hardware_adb::Provider>,
                               public component_testing::LocalComponentImpl {
 public:
  explicit FakeAdbServiceProvider(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  // fuchsia_hardware_adb::Provider methods
  void ConnectToService(ConnectToServiceRequest& request,
                        ConnectToServiceCompleter::Sync& completer) override {
    socket_ = std::move(request.socket());
    completer.Reply(fit::ok());
  }

  // component_testing::LocalComponentImpl methods
  void OnStart() override {
    started_ = true;
    ASSERT_EQ(outgoing()->AddProtocol<fuchsia_hardware_adb::Provider>(
                  bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure)),
              ZX_OK);
  }

  bool IsStarted() const { return started_; }

  void OnStop() override { started_ = false; }

  zx::socket& socket() { return socket_; }

 private:
  bool started_ = false;
  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingGroup<fuchsia_hardware_adb::Provider> bindings_;
  zx::socket socket_;
};

class AdbRealmTest : public AdbTest, public loop_fixture::RealLoop {
 public:
  void SetUp() override {
    AdbTest::SetUp();
    SendConnect();
    BuildRealm();
  }

  void TearDown() override {
    bool complete = false;
    realm_->Teardown([&](fit::result<fuchsia::component::Error> result) { complete = true; });
    RunLoopUntil([&]() { return complete; });
    AdbTest::TearDown();
  }

  void BuildRealm() {
    auto builder = RealmBuilder::Create();
    dev_ptr_ = dev_.get();
    builder.AddLocalChild(
        "adb", [&]() { return std::move(dev_); }, ChildOptions{.startup_mode = StartupMode::EAGER});

    auto service_provider = std::make_unique<FakeAdbServiceProvider>(dispatcher());
    service_provider_ptr_ = service_provider.get();

    // Add component to the realm, providing a mock implementation
    builder.AddLocalChild(
        std::string(kShellService),
        [provider = std::move(service_provider)]() mutable { return std::move(provider); },
        ChildOptions{});

    builder.AddRoute(Route{
        .capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_hardware_adb::Provider>}},
        .source = ChildRef{std::string(kShellService)},
        .targets = {ParentRef()}});
    realm_ = builder.Build(dispatcher());
    RunLoopUntil([&]() { return dev_ptr_->IsStarted(); });
  }

 protected:
  std::optional<RealmRoot> realm_;
  FakeAdbServiceProvider* service_provider_ptr_ = nullptr;
  FakeAdb* dev_ptr_ = nullptr;
};

TEST_F(AdbRealmTest, ServiceConnectTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());

  zx::socket server, client;
  EXPECT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);
  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });

  RunLoop();
}

TEST_F(AdbRealmTest, ServiceOpenCloseTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  EXPECT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });

  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  // Send A_OPEN
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', '\0'});

  fake_driver_.WaitForExpectations();

  // Expect A_CLSE
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_CLSE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  service_provider_ptr_->socket().reset();
  fake_driver_.WaitForExpectations();
  SyncFidlLoop();

  SendConnect();
}

TEST_F(AdbRealmTest, ServiceReadWriteTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  EXPECT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });

  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  uint8_t helloworld[] = {'H', 'e', 'l', 'l', 'o', 'W', 'o', 'r', 'l', 'd', '\0'};
  size_t actual;

  // Open service
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', '\0'});

  // Test sending data to the service.
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendWrite(std::vector<uint8_t>(helloworld, helloworld + sizeof(helloworld)));
  fake_driver_.WaitForExpectations();

  zx_signals_t signal;
  ASSERT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_READABLE | ZX_SOCKET_PEER_CLOSED,
                                                     zx::deadline_after(zx::sec(5)), &signal),
            ZX_OK);
  ASSERT_FALSE((signal & ZX_SOCKET_READABLE) == 0);
  char out_helloworld[11];
  EXPECT_EQ(
      service_provider_ptr_->socket().read(0, out_helloworld, sizeof(out_helloworld), &actual),
      ZX_OK);
  EXPECT_EQ(actual, sizeof(out_helloworld));

  EXPECT_EQ(sizeof(helloworld), sizeof(out_helloworld));
  for (size_t i = 0; i < sizeof(helloworld); i++) {
    EXPECT_EQ(helloworld[i], out_helloworld[i]);
  }

  // Test service sending data to the client.
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_WRTE,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = sizeof(helloworld),
                                        .data_check = 0,
                                        .magic = A_WRTE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  // Payload is sent in the next packet.
  std::vector<uint8_t> expect_data(sizeof(helloworld));
  std::copy(helloworld, helloworld + sizeof(helloworld), expect_data.begin());
  fake_driver_.ExpectQueueTx(0, expect_data);
  ASSERT_EQ(service_provider_ptr_->socket().write(0, helloworld, sizeof(helloworld), &actual),
            ZX_OK);
  ASSERT_EQ(actual, sizeof(helloworld));

  fake_driver_.WaitForExpectations();

  // Expect A_CLSE
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_CLSE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  service_provider_ptr_->socket().reset();
  fake_driver_.WaitForExpectations();
}

TEST_F(AdbRealmTest, ServiceRemoteCloseTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });
  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', '\0'});
  fake_driver_.WaitForExpectations();

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_CLSE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendClose();
  fake_driver_.WaitForExpectations();
  zx_signals_t observed = 0;
  EXPECT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite(),
                                                     &observed),
            ZX_OK);
}

TEST_F(AdbRealmTest, BidirectionalLargeWriteDoesNotDeadlockTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  zx_info_socket_t info{};
  ASSERT_EQ(client.get_info(ZX_INFO_SOCKET, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  ASSERT_GT(info.tx_buf_max, 4u);
  ASSERT_EQ(
      server.set_property(ZX_PROP_SOCKET_RX_THRESHOLD, &info.tx_buf_max, sizeof(info.tx_buf_max)),
      ZX_OK);

  // Leave 4 bytes of free space in |client| so a 16-byte A_WRTE fills the socket and arms an async
  // wait on |dispatcher_| until the service drains it.
  const std::vector<uint8_t> prefill(info.tx_buf_max - 4, 0xaa);
  size_t actual = 0;
  ASSERT_EQ(client.write(0, prefill.data(), prefill.size(), &actual), ZX_OK);
  ASSERT_EQ(actual, prefill.size());

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });
  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', 'c', 'a', 't', '\0'});
  fake_driver_.WaitForExpectations();

  const std::vector<uint8_t> write_data = {'0', '1', '2', '3', '4', '5', '6', '7',
                                           '8', '9', 'a', 'b', 'c', 'd', 'e', 'f'};
  const std::vector<uint8_t> reply_data = {'p', 'o', 'n', 'g'};

  // First 4 bytes fill the socket without emitting A_OKAY while 12 bytes remain queued.
  fake_driver_.SendWrite(write_data);
  zx_signals_t signals = 0;
  ASSERT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_READ_THRESHOLD,
                                                     zx::deadline_after(zx::sec(5)), &signals),
            ZX_OK);

  // Write "pong" before draining any input, proving local_socket_enqueue() returned without
  // blocking |dispatcher_| or emitting an early A_OKAY.
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_WRTE,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = static_cast<uint32_t>(reply_data.size()),
                                        .data_check = 0,
                                        .magic = A_WRTE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.ExpectQueueTx(0, reply_data);
  size_t written = 0;
  ASSERT_EQ(
      service_provider_ptr_->socket().write(0, reply_data.data(), reply_data.size(), &written),
      ZX_OK);
  ASSERT_EQ(written, reply_data.size());
  fake_driver_.WaitForExpectations();

  // Drain the full socket buffer so the async wait handler flushes the remaining 12 bytes and
  // emits the single A_OKAY for the completed A_WRTE.
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  std::vector<uint8_t> received(prefill.size() + write_data.size());
  size_t first_read = 0;
  ASSERT_EQ(service_provider_ptr_->socket().read(0, received.data(), info.tx_buf_max, &first_read),
            ZX_OK);
  ASSERT_EQ(first_read, info.tx_buf_max);
  fake_driver_.WaitForExpectations();

  size_t tail_read = 0;
  ASSERT_EQ(service_provider_ptr_->socket().read(0, received.data() + first_read,
                                                 received.size() - first_read, &tail_read),
            ZX_OK);
  ASSERT_EQ(first_read + tail_read, received.size());
  EXPECT_TRUE(std::equal(write_data.begin(), write_data.end(), received.begin() + prefill.size()));

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_CLSE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  service_provider_ptr_->socket().reset();
  fake_driver_.WaitForExpectations();
}

TEST_F(AdbRealmTest, ResetClosesOpenServiceSocketsTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  zx_info_socket_t info{};
  ASSERT_EQ(client.get_info(ZX_INFO_SOCKET, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  ASSERT_GT(info.tx_buf_max, 4u);
  ASSERT_EQ(
      server.set_property(ZX_PROP_SOCKET_RX_THRESHOLD, &info.tx_buf_max, sizeof(info.tx_buf_max)),
      ZX_OK);
  const std::vector<uint8_t> prefill(info.tx_buf_max - 4, 0xaa);
  size_t prefilled = 0;
  ASSERT_EQ(client.write(0, prefill.data(), prefill.size(), &prefilled), ZX_OK);
  ASSERT_EQ(prefilled, prefill.size());

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });
  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', '\0'});
  fake_driver_.WaitForExpectations();

  // Flush 4 bytes to fill the socket and leave 4 bytes queued so |incoming_wait| is pending on
  // |dispatcher_| when Reset() runs.
  fake_driver_.SendWrite({'0', '1', '2', '3', '4', '5', '6', '7'});
  zx_signals_t signals = 0;
  ASSERT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_READ_THRESHOLD,
                                                     zx::deadline_after(zx::sec(5)), &signals),
            ZX_OK);

  // Resetting adb while a service socket has pending waits must cancel the waits on |dispatcher_|
  // and close adb's end of the socket so no stale A_WRTE/A_CLSE packets leak into the next session.
  fake_driver_.ExpectStart();
  EXPECT_EQ(dev_ptr_->Reset(), ZX_OK);

  zx_signals_t observed = 0;
  EXPECT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_PEER_CLOSED,
                                                     zx::time::infinite_past(), &observed),
            ZX_OK);
  SendConnect();
}

// Newer host adb releases advertise delayed_ack. adbd's banner does not, so the host keeps
// delayed acks off and sends A_OPEN with arg1 == 0. adbd must accept that A_OPEN instead of
// expecting a delayed-ack send buffer and closing the stream.
TEST_F(AdbRealmTest, HostDelayedAckFeatureNotNegotiatedTest) {
  SendConnect("device", /*delayed_ack=*/true);

  ASSERT_TRUE(realm_.has_value());
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });
  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  // Expect a legacy A_OKAY without an ack payload, not A_CLSE.
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', '\0'});
  fake_driver_.WaitForExpectations();

  // Expect A_CLSE
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_CLSE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  service_provider_ptr_->socket().reset();
  fake_driver_.WaitForExpectations();
}

// In legacy mode, adbd must reject an A_OPEN whose arg1 carries a delayed-ack send buffer by
// replying A_CLSE(0, remote-id) without opening a stream.
TEST_F(AdbRealmTest, OpenWithSendBufferRejectedInLegacyModeTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });
  RunLoop();
  // Give adb a valid service socket so that wrongly accepting the A_OPEN would show up as
  // A_OKAY instead of the A_CLSE adb sends when it can't get a service socket.
  dev_ptr_->SetServiceSocket(std::move(client));

  // adbd logs an error when it rejects the A_OPEN. Silence it so the test does not fail on it.
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Fatal)
      .BuildAndInitialize();
  auto restore_logs = fit::defer([this] {
    fake_driver_.WaitForExpectations();
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(fuchsia_logging::kDefaultLogLevel)
        .BuildAndInitialize();
  });

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 0,  // no local socket was created
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_CLSE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', '\0'},
                        /*arg1=*/static_cast<uint32_t>(INITIAL_DELAYED_ACK_BYTES));
  fake_driver_.WaitForExpectations();
}

// In legacy mode, a remote A_CLSE that arrives while part of an A_WRTE is still queued must not
// drop the queued bytes: local_socket_close() keeps adb's socket on |local_socket_closing_list|
// until the tail is flushed to the service, and only then closes it.
TEST_F(AdbRealmTest, RemoteCloseDrainsQueuedIncomingBytesTest) {
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  zx_info_socket_t info{};
  ASSERT_EQ(client.get_info(ZX_INFO_SOCKET, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  ASSERT_GT(info.tx_buf_max, 4u);
  ASSERT_EQ(
      server.set_property(ZX_PROP_SOCKET_RX_THRESHOLD, &info.tx_buf_max, sizeof(info.tx_buf_max)),
      ZX_OK);

  // Leave 4 bytes of free space in |client| so a 16-byte A_WRTE flushes 4 bytes immediately and
  // leaves 12 bytes queued behind |incoming_wait|.
  const std::vector<uint8_t> prefill(info.tx_buf_max - 4, 0xaa);
  size_t prefilled = 0;
  ASSERT_EQ(client.write(0, prefill.data(), prefill.size(), &prefilled), ZX_OK);
  ASSERT_EQ(prefilled, prefill.size());

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });
  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_OKAY ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', 'c', 'a', 't', '\0'});
  fake_driver_.WaitForExpectations();

  // In legacy mode adb sends no A_OKAY until the whole A_WRTE is flushed, so wait for the socket
  // to fill instead.
  const std::vector<uint8_t> write_data = {'0', '1', '2', '3', '4', '5', '6', '7',
                                           '8', '9', 'a', 'b', 'c', 'd', 'e', 'f'};
  fake_driver_.SendWrite(write_data);
  zx_signals_t signals = 0;
  ASSERT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_READ_THRESHOLD, zx::time::infinite(),
                                                     &signals),
            ZX_OK);

  // The host closes the stream before the service drains the socket.
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 1,
                                        .arg1 = 1,
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = A_CLSE ^ 0xffffffff,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendClose();
  fake_driver_.WaitForExpectations();

  auto close_processed = std::make_shared<libsync::Completion>();
  ASSERT_EQ(
      async::PostTask(fidl_loop_.dispatcher(), [close_processed] { close_processed->Signal(); }),
      ZX_OK);
  close_processed->Wait();

  // local_socket_close() must keep adb's socket open on |local_socket_closing_list| until the
  // queued tail finishes flushing.
  zx_signals_t observed = 0;
  EXPECT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_PEER_CLOSED,
                                                     zx::time::infinite_past(), &observed),
            ZX_ERR_TIMED_OUT);

  std::vector<uint8_t> received(prefill.size() + write_data.size());
  size_t total_read = 0;
  while (total_read < received.size()) {
    signals = 0;
    ASSERT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_READABLE | ZX_SOCKET_PEER_CLOSED,
                                                       zx::time::infinite(), &signals),
              ZX_OK);
    ASSERT_NE(signals & ZX_SOCKET_READABLE, 0u);
    size_t chunk_read = 0;
    ASSERT_EQ(service_provider_ptr_->socket().read(0, received.data() + total_read,
                                                   received.size() - total_read, &chunk_read),
              ZX_OK);
    total_read += chunk_read;
  }

  EXPECT_TRUE(std::equal(write_data.begin(), write_data.end(), received.begin() + prefill.size()));
  EXPECT_EQ(service_provider_ptr_->socket().wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite(),
                                                     &observed),
            ZX_OK);
}

TEST_F(AdbRealmTest, ServiceOutputBeforeCloseTest) {
  ASSERT_TRUE(realm_.has_value());
  auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::Client<fuchsia_hardware_adb::Provider> provider(std::move(*client_end), dispatcher());
  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  provider->ConnectToService({std::move(server), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    QuitLoop();
  });

  RunLoop();
  dev_ptr_->SetServiceSocket(std::move(client));

  // The service writes its output and closes its end before adb reads anything, like a shell
  // command that exits right away. adb must forward the output before closing the stream.
  uint8_t output[] = {'b', 'y', 'e', '\n'};
  size_t actual = 0;
  ASSERT_EQ(service_provider_ptr_->socket().write(0, output, sizeof(output), &actual), ZX_OK);
  ASSERT_EQ(actual, sizeof(output));
  service_provider_ptr_->socket().reset();

  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_OKAY,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = static_cast<uint32_t>(A_OKAY) ^ 0xffffffffu,
                                    },
                                    .payload = {},
                                });
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_WRTE,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = sizeof(output),
                                        .data_check = 0,
                                        .magic = static_cast<uint32_t>(A_WRTE) ^ 0xffffffffu,
                                    },
                                    .payload = {},
                                });
  fake_driver_.ExpectQueueTx(0, std::vector<uint8_t>(output, output + sizeof(output)));
  fake_driver_.ExpectQueueTx(0, {
                                    .msg = {
                                        .command = A_CLSE,
                                        .arg0 = 1,  // local-id
                                        .arg1 = 1,  // remote-id
                                        .data_length = 0,
                                        .data_check = 0,
                                        .magic = static_cast<uint32_t>(A_CLSE) ^ 0xffffffffu,
                                    },
                                    .payload = {},
                                });
  fake_driver_.SendOpen({'s', 'h', 'e', 'l', 'l', ':', '\0'});
  fake_driver_.WaitForExpectations();
}

namespace {

struct FakeSocketAdb : public AdbBase {
  explicit FakeSocketAdb(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}
  async_dispatcher_t* dispatcher() const override { return dispatcher_; }
  bool SendUsbPacket(uint8_t* buf, size_t len) override { return true; }
  zx::result<zx::socket> GetServiceSocket(std::string_view service,
                                          std::string_view args) override {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  async_dispatcher_t* dispatcher_;
};

struct RecordingConnection : public Connection {
  bool Write(std::unique_ptr<apacket> packet) override {
    std::lock_guard<std::mutex> lock(mutex);
    if (packet->msg.command == A_OKAY) {
      okay_packets.push_back(std::move(packet));
    }
    return true;
  }
  void Start() override {}
  void Stop() override {}
  bool DoTlsHandshake(char* key, std::string* auth_key) override { return true; }
  void* adb() override { return nullptr; }

  size_t okay_count() {
    std::lock_guard<std::mutex> lock(mutex);
    return okay_packets.size();
  }

  std::mutex mutex;
  std::vector<std::unique_ptr<apacket>> okay_packets;
};

size_t FillSocketToCapacity(const zx::socket& sock) {
  size_t total = 0;
  std::vector<uint8_t> chunk(4096, 0x5a);
  while (true) {
    size_t actual = 0;
    zx_status_t status = sock.write(0, chunk.data(), chunk.size(), &actual);
    if (status == ZX_OK) {
      total += actual;
    } else {
      EXPECT_EQ(status, ZX_ERR_SHOULD_WAIT);
      break;
    }
  }
  uint8_t byte = 0x5a;
  while (true) {
    size_t actual = 0;
    zx_status_t status = sock.write(0, &byte, 1, &actual);
    if (status == ZX_OK) {
      total += actual;
    } else {
      EXPECT_EQ(status, ZX_ERR_SHOULD_WAIT);
      break;
    }
  }
  return total;
}

void CloseAndWaitLocalSocket(asocket* local) {
  local->zx_socket.reset();
  const unsigned local_id = local->id;
  local->close(local);
  EXPECT_EQ(find_local_socket(local_id, 0), nullptr);
}

void DrainSocketBytes(const zx::socket& server, size_t remaining) {
  std::vector<uint8_t> read_buf(4096);
  while (remaining > 0) {
    zx_signals_t pending = 0;
    zx_status_t status = server.wait_one(ZX_SOCKET_READABLE | ZX_SOCKET_PEER_CLOSED,
                                         zx::deadline_after(zx::sec(5)), &pending);
    EXPECT_EQ(status, ZX_OK);
    if (status != ZX_OK) {
      return;
    }
    if (pending & ZX_SOCKET_READABLE) {
      size_t read_bytes = 0;
      status = server.read(0, read_buf.data(), std::min(read_buf.size(), remaining), &read_bytes);
      EXPECT_EQ(status, ZX_OK);
      if (status != ZX_OK) {
        return;
      }
      remaining -= read_bytes;
      continue;
    }
    ADD_FAILURE() << "Socket peer closed before draining remaining " << remaining << " bytes";
    return;
  }
}

}  // namespace

TEST(AdbSocketFlowControlTest, LegacyModeSendsSingleOkayAfterPartialWritesComplete) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  FakeSocketAdb fake_adb(loop.dispatcher());

  atransport t(kCsDevice);
  t.online = true;
  t.SetDelayedAck(false);
  auto conn = std::make_shared<RecordingConnection>();
  t.SetConnection(conn);

  asocket* local = create_local_socket();
  local->adb = &fake_adb;
  local->transport = &t;
  local->available_send_bytes = std::nullopt;
  asocket* remote = create_remote_socket(10, &t);
  local->peer = remote;
  remote->peer = local;

  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  constexpr size_t kInitialFreeSpace = 100;
  constexpr size_t kPayloadSize = 250;
  const size_t capacity = FillSocketToCapacity(client);
  ASSERT_GT(capacity, kInitialFreeSpace);

  std::vector<uint8_t> drain_buf(kInitialFreeSpace);
  size_t actual = 0;
  ASSERT_EQ(server.read(0, drain_buf.data(), drain_buf.size(), &actual), ZX_OK);
  ASSERT_EQ(actual, kInitialFreeSpace);

  local->zx_socket = std::move(client);

  apacket::payload_type payload(kPayloadSize);
  memset(payload.data(), 'A', payload.size());
  EXPECT_EQ(local->enqueue(local, std::move(payload)), 1);

  zx_info_socket_t info{};
  ASSERT_EQ(server.get_info(ZX_INFO_SOCKET, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  EXPECT_EQ(info.rx_buf_available, capacity);
  loop.RunUntilIdle();
  // No A_OKAY should have been sent after only a partial write of the packet.
  EXPECT_EQ(conn->okay_count(), 0u);

  // Drain the full buffer so the async wait flushes the remaining 150 bytes and emits A_OKAY.
  DrainSocketBytes(server, capacity);
  loop.RunUntilIdle();
  DrainSocketBytes(server, kPayloadSize - kInitialFreeSpace);

  ASSERT_EQ(conn->okay_packets.size(), 1u);
  EXPECT_EQ(conn->okay_packets[0]->msg.command, static_cast<uint32_t>(A_OKAY));
  EXPECT_EQ(conn->okay_packets[0]->msg.arg0, local->id);
  EXPECT_EQ(conn->okay_packets[0]->msg.arg1, remote->id);
  EXPECT_EQ(conn->okay_packets[0]->msg.data_length, 0u);

  CloseAndWaitLocalSocket(local);
}

TEST(AdbSocketFlowControlTest, DelayedAckModeSkipsZeroByteOkayAndReportsExactFlushedBytes) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  FakeSocketAdb fake_adb(loop.dispatcher());

  atransport t(kCsDevice);
  t.online = true;
  t.SetDelayedAck(true);
  auto conn = std::make_shared<RecordingConnection>();
  t.SetConnection(conn);

  asocket* local = create_local_socket();
  local->adb = &fake_adb;
  local->transport = &t;
  local->available_send_bytes = INITIAL_DELAYED_ACK_BYTES;
  asocket* remote = create_remote_socket(20, &t);
  local->peer = remote;
  remote->peer = local;

  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  constexpr size_t kInitialFreeSpace = 100;
  constexpr size_t kFirstPayloadSize = 200;
  constexpr size_t kSecondPayloadSize = 50;
  constexpr size_t kTotalPayloadSize = kFirstPayloadSize + kSecondPayloadSize;
  const size_t capacity = FillSocketToCapacity(client);
  ASSERT_GT(capacity, kInitialFreeSpace);

  std::vector<uint8_t> drain_buf(kInitialFreeSpace);
  size_t actual = 0;
  ASSERT_EQ(server.read(0, drain_buf.data(), drain_buf.size(), &actual), ZX_OK);
  ASSERT_EQ(actual, kInitialFreeSpace);

  local->zx_socket = std::move(client);

  apacket::payload_type first_payload(kFirstPayloadSize);
  memset(first_payload.data(), 'B', first_payload.size());
  EXPECT_EQ(local->enqueue(local, std::move(first_payload)), 1);
  EXPECT_EQ(conn->okay_count(), 1u);

  // Enqueue another packet while the socket buffer is completely full (bytes_flushed == 0) and
  // verify no 0-byte A_OKAY packet is emitted.
  apacket::payload_type second_payload(kSecondPayloadSize);
  memset(second_payload.data(), 'B', second_payload.size());
  EXPECT_EQ(local->enqueue(local, std::move(second_payload)), 1);
  loop.RunUntilIdle();
  EXPECT_EQ(conn->okay_count(), 1u);

  DrainSocketBytes(server, capacity);
  loop.RunUntilIdle();
  DrainSocketBytes(server, kTotalPayloadSize - kInitialFreeSpace);

  ASSERT_EQ(conn->okay_packets.size(), 2u);
  uint32_t total_acked = 0;
  for (const auto& pkt : conn->okay_packets) {
    ASSERT_EQ(pkt->msg.data_length, sizeof(uint32_t));
    ASSERT_EQ(pkt->payload.size(), sizeof(uint32_t));
    uint32_t acked = 0;
    memcpy(&acked, pkt->payload.data(), sizeof(acked));
    EXPECT_GT(acked, 0u);
    total_acked += acked;
  }
  EXPECT_EQ(total_acked, kTotalPayloadSize);

  CloseAndWaitLocalSocket(local);
}

TEST(AdbSocketFlowControlTest, DelayedAckModeDoesNotSendZeroByteOkayOnClosedPeer) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  FakeSocketAdb fake_adb(loop.dispatcher());

  atransport t(kCsDevice);
  t.online = true;
  t.SetDelayedAck(true);
  auto conn = std::make_shared<RecordingConnection>();
  t.SetConnection(conn);

  asocket* local = create_local_socket();
  local->adb = &fake_adb;
  local->transport = &t;
  local->available_send_bytes = INITIAL_DELAYED_ACK_BYTES;
  asocket* remote = create_remote_socket(30, &t);
  local->peer = remote;
  remote->peer = local;

  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);
  server.reset();
  local->zx_socket = std::move(client);

  apacket::payload_type payload(64);
  memset(payload.data(), 'C', payload.size());
  EXPECT_EQ(local->enqueue(local, std::move(payload)), 0);
  EXPECT_EQ(conn->okay_count(), 0u);

  CloseAndWaitLocalSocket(local);
}

}  // namespace adb
