// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/adb/bin/adb/usb-session.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>
#include <lib/syslog/cpp/log_settings.h>

#include <condition_variable>
#include <cstring>
#include <future>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <thread>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/adb/bin/adb/fake-endpoint-server.h"
#include "src/developer/adb/third_party/adb/adb-protocol.h"

namespace adb {
namespace {

amessage MakeAdbHeader(uint32_t command, uint32_t arg0 = A_VERSION, uint32_t data_length = 64) {
  return amessage{
      .command = command,
      .arg0 = arg0,
      .arg1 = MAX_PAYLOAD,
      .data_length = data_length,
      .data_check = 0,
      .magic = command ^ 0xffffffff,
  };
}

std::vector<uint8_t> MakeAdbHeaderBytes(uint32_t command, uint32_t data_length = 0,
                                        uint32_t arg0 = A_VERSION) {
  const amessage hdr = MakeAdbHeader(command, arg0, data_length);
  std::vector<uint8_t> bytes(sizeof(amessage));
  memcpy(bytes.data(), &hdr, sizeof(amessage));
  return bytes;
}

std::vector<uint8_t> MakeAdbPacketBytes(uint32_t command, std::span<const uint8_t> payload,
                                        uint32_t arg0 = A_VERSION) {
  std::vector<uint8_t> bytes =
      MakeAdbHeaderBytes(command, static_cast<uint32_t>(payload.size()), arg0);
  bytes.insert(bytes.end(), payload.begin(), payload.end());
  return bytes;
}

class MinimalUsbAdbImplServer : public fidl::Server<fuchsia_hardware_adb::UsbAdbImpl> {
 public:
  ~MinimalUsbAdbImplServer() override { Close(); }

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_hardware_adb::UsbAdbImpl> server) {
    Close();
    auto unbound = std::make_shared<libsync::Completion>();
    {
      std::lock_guard<std::mutex> lock(mutex_);
      unbound_ = unbound;
      binding_.emplace(fidl::BindServer(
          dispatcher, std::move(server), this,
          [unbound](MinimalUsbAdbImplServer*, fidl::UnbindInfo,
                    fidl::ServerEnd<fuchsia_hardware_adb::UsbAdbImpl>) { unbound->Signal(); }));
    }
  }

  void Close() {
    std::shared_ptr<libsync::Completion> unbound;
    {
      std::lock_guard<std::mutex> lock(mutex_);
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
    std::lock_guard<std::mutex> lock(mutex_);
    ASSERT_TRUE(binding_.has_value());
    EXPECT_TRUE(fidl::WireSendEvent(*binding_)->OnStatusChanged(flags).ok());
  }

  void QueueTx(QueueTxRequest&, QueueTxCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }

  void Receive(ReceiveCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }

 private:
  std::mutex mutex_;
  std::shared_ptr<libsync::Completion> unbound_ __TA_GUARDED(mutex_);
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_adb::UsbAdbImpl>> binding_
      __TA_GUARDED(mutex_);
};

struct RecordedPacket {
  amessage msg;
  std::vector<uint8_t> payload;
};

class RecordingDelegate : public UsbSession::Delegate {
 public:
  void OnOfflineOnDispatcher() override {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      offline_count_++;
    }
    cv_.notify_all();
  }

  size_t MaxPayload() const override {
    std::lock_guard<std::mutex> lock(mutex_);
    return max_payload_;
  }

  void set_max_payload(size_t max_payload) {
    std::lock_guard<std::mutex> lock(mutex_);
    max_payload_ = max_payload;
  }

  void HandleReceivedPacket(std::unique_ptr<apacket> packet) override {
    fit::function<void(const RecordedPacket&)> callback;
    RecordedPacket recorded{
        .msg = packet->msg,
        .payload = std::vector<uint8_t>(packet->payload.begin(), packet->payload.end()),
    };
    {
      std::lock_guard<std::mutex> lock(mutex_);
      received_packets_.push_back(recorded);
      if (on_received_) {
        callback = on_received_.share();
      }
    }
    cv_.notify_all();
    if (callback) {
      callback(recorded);
    }
  }

  void set_on_received(fit::function<void(const RecordedPacket&)> callback) {
    std::lock_guard<std::mutex> lock(mutex_);
    on_received_ = std::move(callback);
  }

  void RequestReconnect(const std::shared_ptr<UsbSession>& session) override {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      reconnect_count_++;
      last_reconnect_session_ = session;
    }
    cv_.notify_all();
  }

  void OnImplError(const std::shared_ptr<UsbSession>& session, fidl::UnbindInfo info) override {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      impl_error_count_++;
      last_impl_error_session_ = session;
    }
    cv_.notify_all();
  }

  void WaitForPacketCount(size_t count) {
    WaitFor([this, count]() __TA_REQUIRES(mutex_) { return received_packets_.size() >= count; });
  }

  void WaitForOfflineCount(size_t count) {
    WaitFor([this, count]() __TA_REQUIRES(mutex_) { return offline_count_ >= count; });
  }

  void WaitForReconnectCount(size_t count) {
    WaitFor([this, count]() __TA_REQUIRES(mutex_) { return reconnect_count_ >= count; });
  }

  void WaitForImplErrorCount(size_t count) {
    WaitFor([this, count]() __TA_REQUIRES(mutex_) { return impl_error_count_ >= count; });
  }

  std::vector<RecordedPacket> received_packets() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return received_packets_;
  }

  size_t offline_count() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return offline_count_;
  }

  size_t reconnect_count() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return reconnect_count_;
  }

  size_t impl_error_count() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return impl_error_count_;
  }

  std::shared_ptr<UsbSession> last_reconnect_session() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return last_reconnect_session_.lock();
  }

  std::shared_ptr<UsbSession> last_impl_error_session() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return last_impl_error_session_.lock();
  }

 private:
  template <typename Predicate>
  void WaitFor(Predicate&& predicate) {
    std::unique_lock<std::mutex> lock(mutex_);
    cv_.wait(lock, std::forward<Predicate>(predicate));
  }

  mutable std::mutex mutex_;
  std::condition_variable cv_;
  size_t max_payload_ __TA_GUARDED(mutex_) = MAX_PAYLOAD;
  size_t offline_count_ __TA_GUARDED(mutex_) = 0;
  size_t reconnect_count_ __TA_GUARDED(mutex_) = 0;
  size_t impl_error_count_ __TA_GUARDED(mutex_) = 0;
  fit::function<void(const RecordedPacket&)> on_received_ __TA_GUARDED(mutex_);
  std::vector<RecordedPacket> received_packets_ __TA_GUARDED(mutex_);
  std::weak_ptr<UsbSession> last_reconnect_session_ __TA_GUARDED(mutex_);
  std::weak_ptr<UsbSession> last_impl_error_session_ __TA_GUARDED(mutex_);
};

class UsbSessionTest : public testing::Test {
 protected:
  UsbSessionTest()
      : server_loop_(&kAsyncLoopConfigNeverAttachToThread),
        client_loop_(&kAsyncLoopConfigNeverAttachToThread) {
    EXPECT_EQ(server_loop_.StartThread("usb-session-test-server"), ZX_OK);
    EXPECT_EQ(client_loop_.StartThread("usb-session-test-client"), ZX_OK);
  }

  ~UsbSessionTest() override {
    EXPECT_TRUE(rx_server_.expectations_empty());
    EXPECT_TRUE(tx_server_.expectations_empty());
    TearDownSession();
    impl_server_.Close();
    rx_server_.Close();
    tx_server_.Close();
    server_loop_.Shutdown();
    client_loop_.Shutdown();
  }

  zx_status_t StartSession(size_t rx_slot_size = kScatterGatherRxSlotSize,
                           size_t tx_slot_size = kScatterGatherTxSlotSize,
                           std::shared_ptr<UsbSessionInspect> inspect = nullptr) {
    auto impl_ends = fidl::Endpoints<fuchsia_hardware_adb::UsbAdbImpl>::Create();
    auto rx_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto tx_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();

    impl_server_.Bind(server_loop_.dispatcher(), std::move(impl_ends.server));
    rx_server_.Bind(server_loop_.dispatcher(), std::move(rx_ends.server));
    tx_server_.Bind(server_loop_.dispatcher(), std::move(tx_ends.server));

    impl_teardown_ = std::make_shared<libsync::Completion>();
    session_teardown_ = std::make_shared<libsync::Completion>();
    rx_packets_delivered_ = delegate_.received_packets().size();
    session_ = std::make_shared<UsbSession>(&delegate_, rx_slot_size, tx_slot_size,
                                            session_teardown_, std::move(inspect));
    return session_->Init(std::move(impl_ends.client), std::move(rx_ends.client),
                          std::move(tx_ends.client), client_loop_.dispatcher(), impl_teardown_);
  }

  void TearDownSession() {
    if (session_) {
      session_->BeginTeardown();
      session_.reset();
    }
    if (session_teardown_) {
      session_teardown_->Wait();
      session_teardown_.reset();
    }
    if (impl_teardown_) {
      impl_teardown_->Wait();
      impl_teardown_.reset();
    }
  }

  void SyncClientLoop() {
    libsync::Completion done;
    ASSERT_EQ(async::PostTask(client_loop_.dispatcher(), [&]() { done.Signal(); }), ZX_OK);
    done.Wait();
  }

  void DeliverRxChunk(std::vector<uint8_t> data, size_t expected_completed_packets) {
    rx_server_.ExpectReceive(std::move(data));
    if (expected_completed_packets > 0) {
      rx_packets_delivered_ += expected_completed_packets;
      delegate_.WaitForPacketCount(rx_packets_delivered_);
    }
    rx_server_.WaitForArmed();
    SyncClientLoop();
  }

  // Starts an online session and exchanges an initial CNXN handshake so both directions are idle
  // with an active host session.
  void EstablishIdleHostSession(size_t rx_slot_size = kScatterGatherRxSlotSize,
                                size_t tx_slot_size = kScatterGatherTxSlotSize) {
    tx_server_.set_auto_complete_tx(true);
    ASSERT_EQ(StartSession(rx_slot_size, tx_slot_size), ZX_OK);
    impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
    rx_server_.WaitForArmed();

    ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbHeaderBytes(A_CNXN, 16), 0));
    ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(std::vector<uint8_t>(16, 'h'), 1));

    const std::vector<uint8_t> dev_cnxn_hdr = MakeAdbHeaderBytes(A_CNXN, 16);
    const std::vector<uint8_t> dev_cnxn_banner(16, 'd');
    ASSERT_TRUE(session_->SendPacket(dev_cnxn_hdr));
    ASSERT_TRUE(session_->SendPacket(dev_cnxn_banner));
    tx_server_.clear_sent_packets();
  }

  async::Loop server_loop_;
  async::Loop client_loop_;
  MinimalUsbAdbImplServer impl_server_;
  FakeRxEndpointServer rx_server_;
  FakeTxEndpointServer tx_server_;
  RecordingDelegate delegate_;
  std::shared_ptr<UsbSession> session_;
  std::shared_ptr<libsync::Completion> impl_teardown_;
  std::shared_ptr<libsync::Completion> session_teardown_;
  size_t rx_packets_delivered_ = 0;
};

TEST_F(UsbSessionTest, QueryBulkSlotSizeSelectsAsymmetricScatterGatherAnd4KiBFallback) {
  auto sg_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  rx_server_.set_supports_scatter_gather(true);
  rx_server_.Bind(server_loop_.dispatcher(), std::move(sg_ends.server));
  EXPECT_EQ(QueryBulkSlotSize(sg_ends.client.borrow(), /*writable=*/false),
            kScatterGatherRxSlotSize);
  EXPECT_EQ(QueryBulkSlotSize(sg_ends.client.borrow(), /*writable=*/true),
            kScatterGatherTxSlotSize);

  auto non_sg_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  rx_server_.set_supports_scatter_gather(false);
  rx_server_.Bind(server_loop_.dispatcher(), std::move(non_sg_ends.server));
  EXPECT_EQ(QueryBulkSlotSize(non_sg_ends.client.borrow(), /*writable=*/false),
            kDefaultBulkSlotSize);
  EXPECT_EQ(QueryBulkSlotSize(non_sg_ends.client.borrow(), /*writable=*/true),
            kDefaultBulkSlotSize);

  auto err_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  rx_server_.set_get_info_status(ZX_ERR_NOT_SUPPORTED);
  rx_server_.Bind(server_loop_.dispatcher(), std::move(err_ends.server));
  EXPECT_EQ(QueryBulkSlotSize(err_ends.client.borrow(), /*writable=*/false), kDefaultBulkSlotSize);
  EXPECT_EQ(QueryBulkSlotSize(err_ends.client.borrow(), /*writable=*/true), kDefaultBulkSlotSize);
}

TEST_F(UsbSessionTest, IsAdbConnectPacketValidatesHeaderAnd512ByteAlignment) {
  const std::vector<uint8_t> standalone = MakeAdbHeaderBytes(A_CNXN, 64);
  EXPECT_TRUE(IsAdbConnectPacket(standalone, kScatterGatherRxSlotSize));

  // CNXN header following two 512-byte full USB packets from an interrupted transfer.
  std::vector<uint8_t> after_full_packets(2 * kBulkMaxPacketSize, 0xaa);
  after_full_packets.insert(after_full_packets.end(), standalone.begin(), standalone.end());
  EXPECT_TRUE(IsAdbConnectPacket(after_full_packets, kScatterGatherRxSlotSize));

  // Unaligned prefix (not a multiple of 512 bytes) is rejected.
  std::vector<uint8_t> unaligned(100, 0xaa);
  unaligned.insert(unaligned.end(), standalone.begin(), standalone.end());
  EXPECT_FALSE(IsAdbConnectPacket(unaligned, kScatterGatherRxSlotSize));

  // Non-CNXN command is rejected.
  EXPECT_FALSE(IsAdbConnectPacket(MakeAdbHeaderBytes(A_WRTE, 64), kScatterGatherRxSlotSize));

  // Oversized data_length > MAX_PAYLOAD_V1 is rejected.
  EXPECT_FALSE(
      IsAdbConnectPacket(MakeAdbHeaderBytes(A_CNXN, MAX_PAYLOAD_V1 + 1), kScatterGatherRxSlotSize));

  // Transfer exceeding max_slot_size is rejected.
  EXPECT_FALSE(IsAdbConnectPacket(after_full_packets, kBulkMaxPacketSize));
}

TEST_F(UsbSessionTest, InitValidatesArgumentsAndFailsCleanlyWhenRegisterVmosFails) {
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Fatal)
      .BuildAndInitialize();
  auto restore_logs = fit::defer([]() {
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(fuchsia_logging::kDefaultLogLevel)
        .BuildAndInitialize();
  });

  // Invalid slot size fails immediately and signals impl_teardown.
  EXPECT_EQ(StartSession(/*rx_slot_size=*/0, kScatterGatherTxSlotSize), ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(impl_teardown_->signaled());
  TearDownSession();

  // Invalid impl client fails immediately and signals impl_teardown.
  auto rx_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto tx_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  impl_teardown_ = std::make_shared<libsync::Completion>();
  session_teardown_ = std::make_shared<libsync::Completion>();
  session_ = std::make_shared<UsbSession>(&delegate_, kScatterGatherRxSlotSize,
                                          kScatterGatherTxSlotSize, session_teardown_);
  EXPECT_EQ(
      session_->Init(fidl::ClientEnd<fuchsia_hardware_adb::UsbAdbImpl>{}, std::move(rx_ends.client),
                     std::move(tx_ends.client), client_loop_.dispatcher(), impl_teardown_),
      ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(impl_teardown_->signaled());
  TearDownSession();

  // RX RegisterVmos failure signals impl_teardown immediately.
  rx_server_.set_fail_register_vmos(true);
  EXPECT_EQ(StartSession(), ZX_ERR_INTERNAL);
  EXPECT_TRUE(impl_teardown_->signaled());
  TearDownSession();
  rx_server_.set_fail_register_vmos(false);

  // TX RegisterVmos failure signals impl_teardown immediately.
  tx_server_.set_fail_register_vmos(true);
  EXPECT_EQ(StartSession(), ZX_ERR_INTERNAL);
  EXPECT_TRUE(impl_teardown_->signaled());
  TearDownSession();
  tx_server_.set_fail_register_vmos(false);
}

TEST_F(UsbSessionTest, RxParsesSplitHeadersPayloadsCoalescedPacketsAndRejectsInvalidHeaders) {
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Fatal)
      .BuildAndInitialize();
  auto restore_logs = fit::defer([]() {
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(fuchsia_logging::kDefaultLogLevel)
        .BuildAndInitialize();
  });

  delegate_.set_max_payload(64);
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Deliver a packet split across header and two payload chunks.
  const std::vector<uint8_t> payload_a = {0x01, 0x02, 0x03, 0x04, 0x05, 0x06};
  const std::vector<uint8_t> pkt_a = MakeAdbPacketBytes(A_WRTE, payload_a);
  ASSERT_NO_FATAL_FAILURE(
      DeliverRxChunk(std::vector<uint8_t>(pkt_a.begin(), pkt_a.begin() + 10), 0));
  ASSERT_NO_FATAL_FAILURE(
      DeliverRxChunk(std::vector<uint8_t>(pkt_a.begin() + 10, pkt_a.begin() + 26), 0));
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(std::vector<uint8_t>(pkt_a.begin() + 26, pkt_a.end()), 1));

  // Deliver two coalesced packets in one USB transfer (one zero-length, one with payload).
  std::vector<uint8_t> coalesced = MakeAdbHeaderBytes(A_OKAY, 0);
  const std::vector<uint8_t> payload_b = {0xaa, 0xbb, 0xcc};
  const std::vector<uint8_t> pkt_b = MakeAdbPacketBytes(A_WRTE, payload_b);
  coalesced.insert(coalesced.end(), pkt_b.begin(), pkt_b.end());
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(std::move(coalesced), 2));

  // Oversized data_length (> delegate_.MaxPayload()) resets framing; subsequent valid packet works.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbHeaderBytes(A_WRTE, 128), 0));
  const std::vector<uint8_t> payload_c = {0x55};
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbPacketBytes(A_WRTE, payload_c), 1));

  const std::vector<RecordedPacket> packets = delegate_.received_packets();
  ASSERT_EQ(packets.size(), 4u);
  EXPECT_EQ(packets[0].msg.command, static_cast<uint32_t>(A_WRTE));
  EXPECT_EQ(packets[0].payload, payload_a);
  EXPECT_EQ(packets[1].msg.command, static_cast<uint32_t>(A_OKAY));
  EXPECT_TRUE(packets[1].payload.empty());
  EXPECT_EQ(packets[2].msg.command, static_cast<uint32_t>(A_WRTE));
  EXPECT_EQ(packets[2].payload, payload_b);
  EXPECT_EQ(packets[3].msg.command, static_cast<uint32_t>(A_WRTE));
  EXPECT_EQ(packets[3].payload, payload_c);
}

TEST_F(UsbSessionTest, SendPacketChunksAcrossTxSlotSize) {
  tx_server_.set_auto_complete_tx(true);
  ASSERT_EQ(StartSession(kDefaultBulkSlotSize, kDefaultBulkSlotSize), ZX_OK);

  std::vector<uint8_t> payload(2 * kDefaultBulkSlotSize + 321);
  for (size_t i = 0; i < payload.size(); ++i) {
    payload[i] = static_cast<uint8_t>((i * 7 + 3) & 0xff);
  }

  ASSERT_TRUE(session_->SendPacket(payload));

  const std::vector<std::vector<uint8_t>> chunks = tx_server_.sent_packets();
  ASSERT_EQ(chunks.size(), 3u);
  EXPECT_EQ(chunks[0].size(), kDefaultBulkSlotSize);
  EXPECT_EQ(chunks[1].size(), kDefaultBulkSlotSize);
  EXPECT_EQ(chunks[2].size(), 321u);

  std::vector<uint8_t> reassembled;
  for (const auto& chunk : chunks) {
    reassembled.insert(reassembled.end(), chunk.begin(), chunk.end());
  }
  EXPECT_EQ(reassembled, payload);
}

TEST_F(UsbSessionTest, MultiChunkSendPacketAbortsAcrossOfflineOnlineBounce) {
  tx_server_.set_hold_tx(true);
  ASSERT_EQ(StartSession(kDefaultBulkSlotSize, kDefaultBulkSlotSize), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  std::vector<uint8_t> payload(2 * kDefaultBulkSlotSize, 0x3c);
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer([session = session_, &payload, promise = std::move(send_result)]() mutable {
    promise.set_value(session->SendPacket(payload));
  });
  auto join_writer = fit::defer([&]() {
    if (writer.joinable()) {
      writer.join();
    }
  });

  // Hold chunk 1 while USB bounces offline and back online, advancing online_epoch_ and tx_epoch_.
  tx_server_.WaitForHeldTxCount(1);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags(0));
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  SyncClientLoop();

  // Completing chunk 1 with ZX_OK must NOT send chunk 2 into the new online epoch.
  tx_server_.CompleteHeldTx(ZX_OK);
  EXPECT_FALSE(send_future.get());
  EXPECT_EQ(tx_server_.sent_packets().size(), 1u);
}

TEST_F(UsbSessionTest, StaleOfflineCompletionDoesNotHaltNewOnlineEpoch) {
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Transition offline and back online while the epoch-1 bulk OUT request is still pending.
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags(0));
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  SyncClientLoop();

  // Complete the epoch-1 request with ZX_ERR_IO_NOT_PRESENT; UsbSession must requeue for epoch 2.
  rx_server_.ExpectReceiveError(ZX_ERR_IO_NOT_PRESENT);
  rx_server_.WaitForArmed();
  SyncClientLoop();
  EXPECT_EQ(delegate_.offline_count(), 1u);

  const std::vector<uint8_t> payload = {0x10, 0x20, 0x30, 0x40};
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbPacketBytes(A_WRTE, payload), 1));
  ASSERT_EQ(delegate_.received_packets().size(), 1u);
  EXPECT_EQ(delegate_.received_packets()[0].payload, payload);
}

TEST_F(UsbSessionTest, StaleCrossEpochRxOkCompletionIsDiscardedAndRearmed) {
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Bounce offline then online while the epoch-1 bulk OUT request is still in flight.
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags(0));
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  SyncClientLoop();

  // Completing the epoch-1 request with ZX_OK must discard stale pre-disconnect bytes and re-arm.
  rx_server_.ExpectReceive(MakeAdbHeaderBytes(A_OKAY, 0));
  rx_server_.WaitForArmed();
  SyncClientLoop();
  EXPECT_TRUE(delegate_.received_packets().empty());

  const std::vector<uint8_t> fresh = {0x01, 0x02, 0x03};
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbPacketBytes(A_WRTE, fresh), 1));
  ASSERT_EQ(delegate_.received_packets().size(), 1u);
  EXPECT_EQ(delegate_.received_packets()[0].payload, fresh);
}

TEST_F(UsbSessionTest, SameEpochRxShutdownHaltsUntilOnlineRecovery) {
  tx_server_.set_auto_complete_tx(true);
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Same-epoch shutdown error halts RX, disables TX, and notifies offline without re-arming.
  rx_server_.ExpectReceiveError(ZX_ERR_IO_NOT_PRESENT);
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  EXPECT_FALSE(rx_server_.is_armed());
  const std::vector<uint8_t> pkt = MakeAdbHeaderBytes(A_OKAY, 0);
  EXPECT_FALSE(session_->SendPacket(pkt));

  // Transitioning offline then back online clears the halt and resumes both directions.
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags(0));
  delegate_.WaitForOfflineCount(2);
  SyncClientLoop();
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();
  EXPECT_TRUE(session_->SendPacket(pkt));
  const std::vector<uint8_t> fresh = {0xaa, 0xbb};
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbPacketBytes(A_WRTE, fresh), 1));
  ASSERT_EQ(delegate_.received_packets().size(), 1u);
  EXPECT_EQ(delegate_.received_packets()[0].payload, fresh);
}

TEST_F(UsbSessionTest, TransientRxErrorResetsPendingPacketAndRepeatedErrorsHalt) {
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Fatal)
      .BuildAndInitialize();
  auto restore_logs = fit::defer([]() {
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(fuchsia_logging::kDefaultLogLevel)
        .BuildAndInitialize();
  });

  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Start a partial packet, then inject a transient error: partial framing must be discarded.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbHeaderBytes(A_WRTE, 64), 0));
  rx_server_.ExpectReceiveError(ZX_ERR_IO);
  rx_server_.WaitForArmed();
  SyncClientLoop();
  EXPECT_EQ(delegate_.offline_count(), 0u);

  const std::vector<uint8_t> payload = {0x42, 0x43};
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbPacketBytes(A_WRTE, payload), 1));
  ASSERT_EQ(delegate_.received_packets().size(), 1u);
  EXPECT_EQ(delegate_.received_packets()[0].payload, payload);

  // Repeated consecutive non-disconnect errors halt RX and notify offline.
  for (size_t i = 0; i < kMaxConsecutiveRxErrors; ++i) {
    rx_server_.ExpectReceiveError(ZX_ERR_IO_REFUSED);
    if (i + 1 < kMaxConsecutiveRxErrors) {
      rx_server_.WaitForArmed();
    }
  }
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  EXPECT_FALSE(rx_server_.is_armed());
}

TEST_F(UsbSessionTest, MissingRxCompletionRequestHaltsSession) {
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Fatal)
      .BuildAndInitialize();
  auto restore_logs = fit::defer([]() {
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(fuchsia_logging::kDefaultLogLevel)
        .BuildAndInitialize();
  });

  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  rx_server_.SendMissingRequestCompletion(ZX_OK);
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  EXPECT_FALSE(rx_server_.is_armed());
}

TEST_F(UsbSessionTest, DelegateSynchronousTeardownInHandleReceivedPacketIsSafe) {
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Drop the last external shared_ptr and call BeginTeardown synchronously inside the callback.
  delegate_.set_on_received([this](const RecordedPacket&) {
    if (session_) {
      session_->BeginTeardown();
      session_.reset();
    }
  });

  std::vector<uint8_t> two_packets = MakeAdbHeaderBytes(A_OKAY, 0);
  const std::vector<uint8_t> second = MakeAdbHeaderBytes(A_CLSE, 0);
  two_packets.insert(two_packets.end(), second.begin(), second.end());
  rx_server_.ExpectReceive(std::move(two_packets));
  delegate_.WaitForPacketCount(1);
  session_teardown_->Wait();
  session_teardown_.reset();
  impl_teardown_->Wait();
  impl_teardown_.reset();
  delegate_.set_on_received(nullptr);

  // Only the first packet should be delivered; BeginTeardown stops delivery of the second.
  EXPECT_EQ(delegate_.received_packets().size(), 1u);
}

TEST_F(UsbSessionTest, BulkInPeerCloseUnblocksInFlightSendPacket) {
  tx_server_.set_hold_tx(true);
  ASSERT_EQ(StartSession(), ZX_OK);

  const uint8_t payload[] = {0x01, 0x02, 0x03, 0x04};
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer([session = session_, &payload, promise = std::move(send_result)]() mutable {
    promise.set_value(session->SendPacket(payload));
  });
  auto join_writer = fit::defer([&]() {
    if (writer.joinable()) {
      writer.join();
    }
  });

  tx_server_.WaitForHeldTxCount(1);
  tx_server_.Close();
  EXPECT_FALSE(send_future.get());
}

TEST_F(UsbSessionTest, IdleMidSessionCnxnResetsInPlaceAndDropsStaleTxUntilHandshake) {
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession());

  constexpr uint32_t kBannerSize = 32;
  const std::vector<uint8_t> new_cnxn_hdr = MakeAdbHeaderBytes(A_CNXN, kBannerSize);
  const std::vector<uint8_t> new_cnxn_banner(kBannerSize, 'h');
  const std::vector<uint8_t> stale_wrte_hdr = MakeAdbHeaderBytes(A_WRTE, 22);
  const std::vector<uint8_t> stale_wrte_payload(22, 0xcd);

  for (uint32_t answer_cmd : {A_AUTH, A_STLS, A_CNXN}) {
    SCOPED_TRACE(testing::Message() << "answer_cmd=" << answer_cmd);
    const std::vector<uint8_t> answer_hdr = MakeAdbHeaderBytes(answer_cmd, 16);
    const std::vector<uint8_t> answer_payload(16, 'd');

    // Deliver only the CNXN header first. Until the full CNXN banner has arrived, even a
    // handshake response header belongs to the previous session and is dropped with false.
    ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(new_cnxn_hdr, 0));
    EXPECT_FALSE(session_->SendPacket(answer_hdr));
    EXPECT_TRUE(tx_server_.sent_packets().empty());

    // Deliver the CNXN banner to complete the incoming CNXN packet.
    ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(new_cnxn_banner, 1));

    // Queued stale writes from the previous session are dropped with false so FdConnection::Write
    // skips any follow-up payload write.
    EXPECT_FALSE(session_->SendPacket(stale_wrte_hdr));
    EXPECT_FALSE(session_->SendPacket(stale_wrte_payload));
    EXPECT_FALSE(session_->SendPacket(stale_wrte_hdr));
    EXPECT_TRUE(tx_server_.sent_packets().empty());

    // The client's handshake response (AUTH, STLS, or CNXN) transitions back to active and
    // transmits both header and payload on bulk IN.
    ASSERT_TRUE(session_->SendPacket(answer_hdr));
    ASSERT_TRUE(session_->SendPacket(answer_payload));
    EXPECT_EQ(tx_server_.sent_packets(),
              (std::vector<std::vector<uint8_t>>{answer_hdr, answer_payload}));
    tx_server_.clear_sent_packets();
  }

  SyncClientLoop();
  EXPECT_EQ(delegate_.reconnect_count(), 0u);
}

TEST_F(UsbSessionTest, IdleMidSessionCnxnUpdatesRxFramingBeforeHandleReceivedPacket) {
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession());

  constexpr uint32_t kBannerSize = 16;
  const std::vector<uint8_t> new_cnxn_hdr = MakeAdbHeaderBytes(A_CNXN, kBannerSize);
  const std::vector<uint8_t> new_cnxn_banner(kBannerSize, 'b');
  const std::vector<uint8_t> answer_hdr = MakeAdbHeaderBytes(A_CNXN, 0);

  // Deliver the CNXN header first so rx_pending_packet_ is awaiting kBannerSize bytes.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(new_cnxn_hdr, 0));

  libsync::Completion start_send;
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer(
      [session = session_, &start_send, &answer_hdr, promise = std::move(send_result)]() mutable {
        start_send.Wait();
        promise.set_value(session->SendPacket(answer_hdr));
      });
  auto join_writer = fit::defer([&]() {
    start_send.Signal();
    if (writer.joinable()) {
      writer.join();
    }
  });

  // Inside HandleReceivedPacket for the completed CNXN packet, trigger SendPacket on the writer
  // thread and wait for the bulk IN server to observe it before HandleReceivedPacket returns. This
  // verifies rx_pending_packet_ is already null under mutex_ before HandleReceivedPacket runs.
  delegate_.set_on_received([&](const RecordedPacket& pkt) {
    if (pkt.msg.command == A_CNXN && pkt.payload.size() == kBannerSize) {
      start_send.Signal();
      tx_server_.WaitForSentCount(1);
    }
  });

  rx_server_.ExpectReceive(new_cnxn_banner);
  delegate_.WaitForPacketCount(++rx_packets_delivered_);
  EXPECT_TRUE(send_future.get());
  delegate_.set_on_received(nullptr);

  EXPECT_EQ(tx_server_.sent_packets(), (std::vector<std::vector<uint8_t>>{answer_hdr}));
  SyncClientLoop();
  EXPECT_EQ(delegate_.reconnect_count(), 0u);
}

TEST_F(UsbSessionTest, BusyRxMidSessionCnxnCasesTriggerRequestReconnect) {
  struct BusyRxCase {
    const char* name;
    std::vector<std::vector<uint8_t>> pre_chunks;
    size_t pre_expected_packets;
    std::vector<uint8_t> trigger_cnxn;
  };

  const std::vector<uint8_t> cnxn_64 = MakeAdbHeaderBytes(A_CNXN, 64);
  std::vector<uint8_t> trailing_cnxn(kBulkMaxPacketSize, 0xcd);
  trailing_cnxn.insert(trailing_cnxn.end(), cnxn_64.begin(), cnxn_64.end());

  std::vector<uint8_t> coalesced = MakeAdbHeaderBytes(A_WRTE, kBulkMaxPacketSize);
  coalesced.resize(coalesced.size() + kBulkMaxPacketSize, 0xab);
  const std::vector<uint8_t> next_hdr = MakeAdbHeaderBytes(A_WRTE, 100);
  coalesced.insert(coalesced.end(), next_hdr.begin(), next_hdr.end());
  coalesced.resize(coalesced.size() + 10, 0xcd);

  const std::vector<BusyRxCase> cases = {
      {
          .name = "interrupted_512b_prefix_plus_cnxn",
          .pre_chunks = {},
          .pre_expected_packets = 0,
          .trigger_cnxn = std::move(trailing_cnxn),
      },
      {
          .name = "incomplete_payload_then_cnxn",
          .pre_chunks = {MakeAdbHeaderBytes(A_WRTE, 2048), std::vector<uint8_t>(1024, 0xef)},
          .pre_expected_packets = 0,
          .trigger_cnxn = MakeAdbHeaderBytes(A_CNXN, 0),
      },
      {
          .name = "coalesced_packets_with_partial_tail_then_cnxn",
          .pre_chunks = {std::move(coalesced)},
          .pre_expected_packets = 1,
          .trigger_cnxn = MakeAdbHeaderBytes(A_CNXN, 0),
      },
      {
          .name = "split_header_then_cnxn",
          .pre_chunks = {std::vector<uint8_t>(10, 0x55)},
          .pre_expected_packets = 0,
          .trigger_cnxn = MakeAdbHeaderBytes(A_CNXN, 0),
      },
  };

  for (const BusyRxCase& tc : cases) {
    SCOPED_TRACE(tc.name);
    const size_t prior_reconnects = delegate_.reconnect_count();
    ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession());

    for (size_t i = 0; i < tc.pre_chunks.size(); ++i) {
      const size_t expect_pkts = (i + 1 == tc.pre_chunks.size()) ? tc.pre_expected_packets : 0;
      ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(tc.pre_chunks[i], expect_pkts));
    }
    const size_t expected_received = delegate_.received_packets().size();

    rx_server_.ExpectReceive(tc.trigger_cnxn);
    delegate_.WaitForReconnectCount(prior_reconnects + 1);
    EXPECT_EQ(delegate_.last_reconnect_session(), session_);
    EXPECT_EQ(delegate_.received_packets().size(), expected_received);

    // SendPacket must be rejected immediately once reconnect is pending, before BeginTeardown.
    const std::vector<uint8_t> stale_pkt = MakeAdbHeaderBytes(A_OKAY, 0);
    EXPECT_FALSE(session_->SendPacket(stale_pkt));
    EXPECT_TRUE(tx_server_.sent_packets().empty());

    TearDownSession();
  }
}

TEST_F(UsbSessionTest, BusyTxInFlightCnxnTriggersRequestReconnectAndUnblocksWriter) {
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession());

  tx_server_.set_hold_tx(true);
  const std::vector<uint8_t> wrte_hdr = MakeAdbHeaderBytes(A_WRTE, 16);
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer([session = session_, &wrte_hdr, promise = std::move(send_result)]() mutable {
    promise.set_value(session->SendPacket(wrte_hdr));
  });
  auto join_writer = fit::defer([&]() {
    if (writer.joinable()) {
      writer.join();
    }
  });

  tx_server_.WaitForHeldTxCount(1);
  rx_server_.ExpectReceive(MakeAdbHeaderBytes(A_CNXN, 0));
  delegate_.WaitForReconnectCount(1);
  EXPECT_EQ(delegate_.last_reconnect_session(), session_);

  // SendPacket unblocks immediately on kReconnecting without waiting for BeginTeardown.
  EXPECT_FALSE(send_future.get());
  TearDownSession();
}

TEST_F(UsbSessionTest, BusyTxIncompleteOutgoingPacketCnxnTriggersRequestReconnect) {
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession());

  // Send an outgoing WRTE header without its 100-byte payload, leaving tx_remaining_payload_bytes_
  // non-zero while bulk IN has no request in flight.
  const std::vector<uint8_t> wrte_hdr = MakeAdbHeaderBytes(A_WRTE, 100);
  ASSERT_TRUE(session_->SendPacket(wrte_hdr));

  rx_server_.ExpectReceive(MakeAdbHeaderBytes(A_CNXN, 0));
  delegate_.WaitForReconnectCount(1);
  EXPECT_EQ(delegate_.last_reconnect_session(), session_);
  EXPECT_EQ(delegate_.received_packets().size(), rx_packets_delivered_);
}

TEST_F(UsbSessionTest, PartialTxFailureKeepsRemainingPayloadBytesAndTriggersReconnect) {
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession(kDefaultBulkSlotSize, kDefaultBulkSlotSize));

  // Send a WRTE header declaring an 8 KiB payload (two 4 KiB chunks).
  const std::vector<uint8_t> wrte_hdr = MakeAdbHeaderBytes(A_WRTE, 2 * kDefaultBulkSlotSize);
  ASSERT_TRUE(session_->SendPacket(wrte_hdr));

  // Hold TX so chunk 1 completes ZX_OK and chunk 2 fails with ZX_ERR_IO.
  tx_server_.set_hold_tx(true);
  const std::vector<uint8_t> payload(2 * kDefaultBulkSlotSize, 0x5a);
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer([session = session_, &payload, promise = std::move(send_result)]() mutable {
    promise.set_value(session->SendPacket(payload));
  });
  auto join_writer = fit::defer([&]() {
    if (writer.joinable()) {
      writer.join();
    }
  });

  tx_server_.WaitForHeldTxCount(1);
  tx_server_.CompleteHeldTx(ZX_OK);
  tx_server_.WaitForHeldTxCount(1);
  tx_server_.CompleteHeldTx(ZX_ERR_IO);
  EXPECT_FALSE(send_future.get());

  // Because 4 KiB of the outgoing payload was never sent, a mid-session CNXN must reconnect.
  rx_server_.ExpectReceive(MakeAdbHeaderBytes(A_CNXN, 0));
  delegate_.WaitForReconnectCount(1);
  EXPECT_EQ(delegate_.last_reconnect_session(), session_);
}

TEST_F(UsbSessionTest, StaleTxFailureDoesNotDisableTxAfterIncomingCnxn) {
  tx_server_.set_hold_tx(true);
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Start a TX write before any host data arrives, and hold it in flight.
  const std::vector<uint8_t> stale_pkt = MakeAdbHeaderBytes(A_OKAY, 0);
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer([session = session_, &stale_pkt, promise = std::move(send_result)]() mutable {
    promise.set_value(session->SendPacket(stale_pkt));
  });
  auto join_writer = fit::defer([&]() {
    if (writer.joinable()) {
      writer.join();
    }
  });
  tx_server_.WaitForHeldTxCount(1);

  // Incoming A_CNXN advances tx_epoch_ and clears tx_offline_ while the stale TX is still held.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbHeaderBytes(A_CNXN, 0), 1));

  // Completing the stale TX with ZX_ERR_CANCELED must not re-disable TX for the new CNXN.
  tx_server_.CompleteHeldTx(ZX_ERR_CANCELED);
  EXPECT_FALSE(send_future.get());

  tx_server_.set_hold_tx(false);
  tx_server_.set_auto_complete_tx(true);
  const std::vector<uint8_t> cnxn_reply = MakeAdbHeaderBytes(A_CNXN, 0);
  EXPECT_TRUE(session_->SendPacket(cnxn_reply));
}

TEST_F(UsbSessionTest, SecondCnxnBeforeHandshakeAnswerTriggersRequestReconnect) {
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession());

  // First idle CNXN resets in place and awaits the handshake reply.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbHeaderBytes(A_CNXN, 0), 1));
  EXPECT_EQ(delegate_.reconnect_count(), 0u);

  // A second CNXN arrives before the client answers the first; tx_busy must trigger reconnect.
  rx_server_.ExpectReceive(MakeAdbHeaderBytes(A_CNXN, 0));
  delegate_.WaitForReconnectCount(1);
  EXPECT_EQ(delegate_.last_reconnect_session(), session_);
  EXPECT_EQ(delegate_.received_packets().size(), rx_packets_delivered_);
}

TEST_F(UsbSessionTest, InitialIncompleteCnxnFollowedByNewCnxnTriggersRequestReconnect) {
  tx_server_.set_auto_complete_tx(true);
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Host sends its very first CNXN header (expecting a 32-byte banner) before the device has sent
  // anything, then restarts and sends a fresh CNXN header without completing the banner.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbHeaderBytes(A_CNXN, 32), 0));

  rx_server_.ExpectReceive(MakeAdbHeaderBytes(A_CNXN, 0));
  delegate_.WaitForReconnectCount(1);
  EXPECT_EQ(delegate_.last_reconnect_session(), session_);
  EXPECT_EQ(delegate_.received_packets().size(), rx_packets_delivered_);
}

TEST_F(UsbSessionTest, BeginTeardownUnblocksInFlightSendPacketAndSignalsCompletion) {
  tx_server_.set_hold_tx(true);
  ASSERT_EQ(StartSession(), ZX_OK);

  const uint8_t payload[] = {0xde, 0xad, 0xbe, 0xef};
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer([session = session_, &payload, promise = std::move(send_result)]() mutable {
    promise.set_value(session->SendPacket(payload));
  });
  auto join_writer = fit::defer([&]() {
    if (writer.joinable()) {
      writer.join();
    }
  });

  tx_server_.WaitForHeldTxCount(1);
  session_->BeginTeardown();
  EXPECT_FALSE(send_future.get());

  TearDownSession();
}

TEST_F(UsbSessionTest, OfflineAndTxErrorDropSubsequentSendPacketUntilOnlineOrCnxn) {
  tx_server_.set_auto_complete_tx(true);
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  const std::vector<uint8_t> pkt = MakeAdbHeaderBytes(A_OKAY, 0);
  tx_server_.set_next_tx_error(ZX_ERR_CANCELED);
  EXPECT_FALSE(session_->SendPacket(pkt));
  EXPECT_EQ(tx_server_.sent_packets().size(), 1u);

  // Subsequent writes drop locally until a fresh A_CNXN or online transition clears offline state.
  EXPECT_FALSE(session_->SendPacket(pkt));
  EXPECT_EQ(tx_server_.sent_packets().size(), 1u);

  // Receiving A_CNXN while online re-enables TX.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(MakeAdbHeaderBytes(A_CNXN, 0), 1));
  EXPECT_TRUE(session_->SendPacket(pkt));
  EXPECT_EQ(tx_server_.sent_packets().size(), 2u);

  // Transitioning offline notifies the delegate and drops writes until online resumes.
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags(0));
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  EXPECT_FALSE(session_->SendPacket(pkt));
  EXPECT_EQ(tx_server_.sent_packets().size(), 2u);

  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  SyncClientLoop();
  EXPECT_TRUE(session_->SendPacket(pkt));
  EXPECT_EQ(tx_server_.sent_packets().size(), 3u);
}

TEST_F(UsbSessionTest, ImplPeerCloseNotifiesDelegateOnImplError) {
  ASSERT_EQ(StartSession(), ZX_OK);
  impl_server_.Close();
  delegate_.WaitForImplErrorCount(1);
  EXPECT_EQ(delegate_.last_impl_error_session(), session_);
}

TEST_F(UsbSessionTest, BeginTeardownSuppressesOnImplError) {
  ASSERT_EQ(StartSession(), ZX_OK);
  session_->BeginTeardown();
  impl_server_.Close();
  TearDownSession();
  SyncClientLoop();
  EXPECT_EQ(delegate_.impl_error_count(), 0u);
}

TEST_F(UsbSessionTest, CnxnImmediatelyAfterFinalTxCompletionResetsInPlace) {
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession());

  constexpr uint32_t kPayloadSize = 16;
  const std::vector<uint8_t> wrte_hdr = MakeAdbHeaderBytes(A_WRTE, kPayloadSize);
  const std::vector<uint8_t> wrte_payload(kPayloadSize, 0x7e);
  const std::vector<uint8_t> cnxn_hdr = MakeAdbHeaderBytes(A_CNXN, 0);

  for (int i = 0; i < 20; ++i) {
    SCOPED_TRACE(testing::Message() << "iteration=" << i);
    tx_server_.set_hold_tx(false);
    tx_server_.set_auto_complete_tx(true);
    ASSERT_TRUE(session_->SendPacket(wrte_hdr));

    // Hold the final payload TX so we can deliver its ZX_OK completion and a fresh host CNXN
    // back-to-back on the FIDL dispatcher before the writer thread wakes from SendPacket().
    tx_server_.set_auto_complete_tx(false);
    tx_server_.set_hold_tx(true);
    std::promise<bool> send_result;
    std::future<bool> send_future = send_result.get_future();
    std::thread writer(
        [session = session_, &wrte_payload, promise = std::move(send_result)]() mutable {
          promise.set_value(session->SendPacket(wrte_payload));
        });
    auto join_writer = fit::defer([&] {
      if (writer.joinable()) {
        writer.join();
      }
    });

    tx_server_.WaitForHeldTxCount(1);

    libsync::Completion client_blocked;
    libsync::Completion release_client;
    ASSERT_EQ(async::PostTask(client_loop_.dispatcher(),
                              [&] {
                                client_blocked.Signal();
                                release_client.Wait();
                              }),
              ZX_OK);
    client_blocked.Wait();

    // Enqueue TX completion first and RX CNXN second while the dispatcher is paused so both
    // completions run back-to-back on the dispatcher thread.
    tx_server_.CompleteHeldTx(ZX_OK);
    rx_server_.ExpectReceive(cnxn_hdr);
    release_client.Signal();

    EXPECT_TRUE(send_future.get());
    delegate_.WaitForPacketCount(++rx_packets_delivered_);
    rx_server_.WaitForArmed();
    SyncClientLoop();
    ASSERT_EQ(delegate_.reconnect_count(), 0u);

    // Complete the in-place handshake so the session returns to kActive for the next iteration.
    tx_server_.set_hold_tx(false);
    tx_server_.set_auto_complete_tx(true);
    ASSERT_TRUE(session_->SendPacket(cnxn_hdr));
  }
}

TEST_F(UsbSessionTest, CnxnAfterFirstChunkOfMultiChunkTxTriggersRequestReconnect) {
  // Use a slot size that is an exact multiple of kAdbHeaderSize so chunk 1 ends on a clean ADB
  // packet boundary (tx_remaining_payload_bytes_ == 0) while chunk 2 is still pending.
  constexpr size_t kAlignedSlotSize = 170 * kAdbHeaderSize;
  ASSERT_NO_FATAL_FAILURE(EstablishIdleHostSession(kDefaultBulkSlotSize, kAlignedSlotSize));

  const std::vector<uint8_t> okay_hdr = MakeAdbHeaderBytes(A_OKAY, 0);
  std::vector<uint8_t> multi_chunk;
  multi_chunk.reserve(kAlignedSlotSize + kAdbHeaderSize);
  for (size_t i = 0; i < 171; ++i) {
    multi_chunk.insert(multi_chunk.end(), okay_hdr.begin(), okay_hdr.end());
  }

  tx_server_.set_auto_complete_tx(false);
  tx_server_.set_hold_tx(true);
  std::promise<bool> send_result;
  std::future<bool> send_future = send_result.get_future();
  std::thread writer(
      [session = session_, &multi_chunk, promise = std::move(send_result)]() mutable {
        promise.set_value(session->SendPacket(multi_chunk));
      });
  auto join_writer = fit::defer([&] {
    if (writer.joinable()) {
      writer.join();
    }
  });

  tx_server_.WaitForHeldTxCount(1);

  libsync::Completion client_blocked;
  libsync::Completion release_client;
  ASSERT_EQ(async::PostTask(client_loop_.dispatcher(),
                            [&] {
                              client_blocked.Signal();
                              release_client.Wait();
                            }),
            ZX_OK);
  client_blocked.Wait();

  tx_server_.CompleteHeldTx(ZX_OK);
  rx_server_.ExpectReceive(MakeAdbHeaderBytes(A_CNXN, 0));
  release_client.Signal();

  delegate_.WaitForReconnectCount(1);
  EXPECT_EQ(delegate_.last_reconnect_session(), session_);
  EXPECT_FALSE(send_future.get());
  TearDownSession();
}

inspect::Hierarchy ReadInspectHierarchy(const inspect::Inspector& inspector) {
  fpromise::result<inspect::Hierarchy> result =
      fpromise::run_single_threaded(inspect::ReadFromInspector(inspector));
  EXPECT_TRUE(result.is_ok());
  return std::move(result.value());
}

bool HasInspectEvent(const inspect::Hierarchy* ep_node, std::string_view expected_event) {
  if (ep_node == nullptr) {
    return false;
  }
  const inspect::Hierarchy* history = ep_node->GetByPath({"event_history"});
  if (history == nullptr) {
    return false;
  }
  for (const inspect::Hierarchy& entry : history->children()) {
    const auto* event = entry.node().get_property<inspect::StringPropertyValue>("event");
    if (event != nullptr && event->value() == expected_event) {
      return true;
    }
  }
  return false;
}

uint64_t GetInspectUint(const inspect::Hierarchy* node, const std::string& property) {
  if (node == nullptr) {
    return 0;
  }
  const auto* prop = node->node().get_property<inspect::UintPropertyValue>(property);
  return prop != nullptr ? prop->value() : 0;
}

bool GetInspectBool(const inspect::Hierarchy* node, const std::string& property) {
  if (node == nullptr) {
    return false;
  }
  const auto* prop = node->node().get_property<inspect::BoolPropertyValue>(property);
  return prop != nullptr && prop->value();
}

TEST_F(UsbSessionTest, InspectRecordsBytesErrorsPoolCountsAndCnxnEvents) {
  tx_server_.set_auto_complete_tx(true);
  inspect::Inspector inspector;
  auto session_inspect = std::make_shared<UsbSessionInspect>(inspector.GetRoot());

  ASSERT_EQ(StartSession(kScatterGatherRxSlotSize, kScatterGatherTxSlotSize, session_inspect),
            ZX_OK);
  {
    inspect::Hierarchy root = ReadInspectHierarchy(inspector);
    const auto* session_node = root.GetByPath({"usb_session"});
    ASSERT_NE(session_node, nullptr);
    EXPECT_FALSE(GetInspectBool(session_node, "online"));
    const auto* bulk_out = root.GetByPath({"usb_session", "bulk_out"});
    const auto* bulk_in = root.GetByPath({"usb_session", "bulk_in"});
    ASSERT_NE(bulk_out, nullptr);
    ASSERT_NE(bulk_in, nullptr);
    EXPECT_EQ(GetInspectUint(bulk_out, "total_requests"), 1u);
    EXPECT_EQ(GetInspectUint(bulk_out, "in_flight_requests"), 0u);
    EXPECT_EQ(GetInspectUint(bulk_in, "total_requests"), 1u);
    EXPECT_EQ(GetInspectUint(bulk_in, "in_flight_requests"), 0u);
  }

  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();
  SyncClientLoop();
  {
    inspect::Hierarchy root = ReadInspectHierarchy(inspector);
    const auto* session_node = root.GetByPath({"usb_session"});
    const auto* bulk_out = root.GetByPath({"usb_session", "bulk_out"});
    EXPECT_TRUE(GetInspectBool(session_node, "online"));
    EXPECT_EQ(GetInspectUint(bulk_out, "in_flight_requests"), 1u);
    EXPECT_TRUE(HasInspectEvent(bulk_out, "online"));
  }

  // Exchange initial CNXN handshake.
  const std::vector<uint8_t> cnxn = MakeAdbHeaderBytes(A_CNXN, 0);
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(cnxn, 1));
  EXPECT_TRUE(session_->SendPacket(cnxn));

  // Inject one transient RX error and one transient TX error.
  rx_server_.ExpectReceiveError(ZX_ERR_IO);
  rx_server_.WaitForArmed();
  SyncClientLoop();
  const std::vector<uint8_t> okay = MakeAdbHeaderBytes(A_OKAY, 0);
  tx_server_.set_next_tx_error(ZX_ERR_IO);
  EXPECT_FALSE(session_->SendPacket(okay));

  // Trigger an idle in-place CNXN reset followed by a dropped stale TX write.
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(cnxn, 1));
  EXPECT_FALSE(session_->SendPacket(okay));

  {
    inspect::Hierarchy root = ReadInspectHierarchy(inspector);
    const auto* bulk_out = root.GetByPath({"usb_session", "bulk_out"});
    const auto* bulk_in = root.GetByPath({"usb_session", "bulk_in"});
    ASSERT_NE(bulk_out, nullptr);
    ASSERT_NE(bulk_in, nullptr);
    EXPECT_EQ(GetInspectUint(bulk_out, "total_bytes_rx"), 2 * cnxn.size());
    EXPECT_EQ(GetInspectUint(bulk_out, "failed_bytes_rx"), kScatterGatherRxSlotSize);
    EXPECT_TRUE(HasInspectEvent(bulk_out, "host_reconnected: CNXN in-place"));
    EXPECT_EQ(GetInspectUint(bulk_in, "total_bytes_tx"), cnxn.size());
    EXPECT_EQ(GetInspectUint(bulk_in, "failed_bytes_tx"), okay.size());
    EXPECT_TRUE(HasInspectEvent(bulk_in, "dropped_stale_tx_for_new_session"));
  }

  // Disconnect RX completion must update pool counts without incrementing failed_bytes_rx.
  rx_server_.ExpectReceiveError(ZX_ERR_IO_NOT_PRESENT);
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();
  {
    inspect::Hierarchy root = ReadInspectHierarchy(inspector);
    const auto* bulk_out = root.GetByPath({"usb_session", "bulk_out"});
    ASSERT_NE(bulk_out, nullptr);
    EXPECT_EQ(GetInspectUint(bulk_out, "failed_bytes_rx"), kScatterGatherRxSlotSize);
    EXPECT_EQ(GetInspectUint(bulk_out, "in_flight_requests"), 0u);
    EXPECT_TRUE(HasInspectEvent(bulk_out, "usb_disconnect_observed: RxComplete"));
  }
}

TEST_F(UsbSessionTest, InspectPersistsAcrossReconnectAndIgnoresRetiredSessionTeardown) {
  tx_server_.set_auto_complete_tx(true);
  inspect::Inspector inspector;
  auto session_inspect = std::make_shared<UsbSessionInspect>(inspector.GetRoot());

  ASSERT_EQ(StartSession(kScatterGatherRxSlotSize, kScatterGatherTxSlotSize, session_inspect),
            ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();

  // Complete a handshake and start an incomplete RX packet, then send a busy CNXN to trigger
  // reconnect telemetry.
  const std::vector<uint8_t> cnxn = MakeAdbHeaderBytes(A_CNXN, 0);
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(cnxn, 1));
  EXPECT_TRUE(session_->SendPacket(cnxn));
  const std::vector<uint8_t> partial_wrte = MakeAdbHeaderBytes(A_WRTE, 32);
  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(partial_wrte, 0));
  rx_server_.ExpectReceive(cnxn);
  delegate_.WaitForReconnectCount(1);

  // Start a replacement session sharing the same UsbSessionInspect while the retired session has
  // not yet completed BeginTeardown().
  std::shared_ptr<UsbSession> retired_session = std::move(session_);
  std::shared_ptr<libsync::Completion> retired_session_teardown = std::move(session_teardown_);
  std::shared_ptr<libsync::Completion> retired_impl_teardown = std::move(impl_teardown_);

  ASSERT_EQ(StartSession(kScatterGatherRxSlotSize, kScatterGatherTxSlotSize, session_inspect),
            ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();
  SyncClientLoop();

  // Tear down the retired session; it must not overwrite the new session's online/pool state.
  retired_session->BeginTeardown();
  retired_session.reset();
  retired_session_teardown->Wait();
  retired_impl_teardown->Wait();

  ASSERT_NO_FATAL_FAILURE(DeliverRxChunk(cnxn, 1));
  EXPECT_TRUE(session_->SendPacket(cnxn));

  {
    inspect::Hierarchy root = ReadInspectHierarchy(inspector);
    const auto* session_node = root.GetByPath({"usb_session"});
    const auto* bulk_out = root.GetByPath({"usb_session", "bulk_out"});
    const auto* bulk_in = root.GetByPath({"usb_session", "bulk_in"});
    ASSERT_NE(session_node, nullptr);
    ASSERT_NE(bulk_out, nullptr);
    ASSERT_NE(bulk_in, nullptr);
    EXPECT_TRUE(GetInspectBool(session_node, "online"));
    EXPECT_EQ(GetInspectUint(bulk_out, "total_requests"), 1u);
    EXPECT_EQ(GetInspectUint(bulk_out, "in_flight_requests"), 1u);
    EXPECT_EQ(GetInspectUint(bulk_out, "total_bytes_rx"), 3 * cnxn.size() + partial_wrte.size());
    EXPECT_EQ(GetInspectUint(bulk_in, "total_bytes_tx"), 2 * cnxn.size());
    EXPECT_TRUE(HasInspectEvent(bulk_out, "host_reconnected: CNXN rx-busy"));
  }

  TearDownSession();
  {
    inspect::Hierarchy root = ReadInspectHierarchy(inspector);
    const auto* session_node = root.GetByPath({"usb_session"});
    const auto* bulk_out = root.GetByPath({"usb_session", "bulk_out"});
    const auto* bulk_in = root.GetByPath({"usb_session", "bulk_in"});
    EXPECT_FALSE(GetInspectBool(session_node, "online"));
    EXPECT_EQ(GetInspectUint(bulk_out, "total_requests"), 0u);
    EXPECT_EQ(GetInspectUint(bulk_in, "total_requests"), 0u);
    EXPECT_EQ(bulk_out->node().get_property<inspect::UintPropertyValue>("failed_bytes_rx"),
              nullptr);
  }
}

TEST_F(UsbSessionTest, InspectDisconnectDoesNotPublishFailedRxBytes) {
  inspect::Inspector inspector;
  auto session_inspect = std::make_shared<UsbSessionInspect>(inspector.GetRoot());

  ASSERT_EQ(StartSession(kScatterGatherRxSlotSize, kScatterGatherTxSlotSize, session_inspect),
            ZX_OK);
  impl_server_.SendStatusChanged(fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  rx_server_.WaitForArmed();
  SyncClientLoop();

  rx_server_.ExpectReceiveError(ZX_ERR_IO_NOT_PRESENT);
  delegate_.WaitForOfflineCount(1);
  SyncClientLoop();

  inspect::Hierarchy root = ReadInspectHierarchy(inspector);
  const auto* bulk_out = root.GetByPath({"usb_session", "bulk_out"});
  ASSERT_NE(bulk_out, nullptr);
  EXPECT_EQ(bulk_out->node().get_property<inspect::UintPropertyValue>("failed_bytes_rx"), nullptr);
  EXPECT_EQ(GetInspectUint(bulk_out, "in_flight_requests"), 0u);
  EXPECT_TRUE(HasInspectEvent(bulk_out, "usb_disconnect_observed: RxComplete"));
}

}  // namespace
}  // namespace adb
