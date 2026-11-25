// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fake-bti/bti.h>
#include <lib/fit/defer.h>
#include <lib/sync/completion.h>

#include <atomic>
#include <memory>
#include <mutex>
#include <vector>

#include <usb-endpoint/sdk/usb-endpoint-server.h>
#include <zxtest/zxtest.h>

namespace {

namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

class FakeSdkEndpoint : public usb::EndpointServer {
 public:
  FakeSdkEndpoint(const zx::bti& bti, uint8_t ep_addr, async_dispatcher_t* dispatcher,
                  fidl::ServerEnd<fendpoint::Endpoint> server_end)
      : usb::EndpointServer(bti, ep_addr, usb::ScatterGatherSupport::kSupported),
        dispatcher_(dispatcher) {
    if (server_end.is_valid()) {
      Connect(dispatcher_, std::move(server_end));
    }
  }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    get_info_count_.fetch_add(1, std::memory_order_relaxed);
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    std::scoped_lock lock(queued_lock_);
    for (auto& req : request.req()) {
      queued_reqs_.emplace_back(usb::FidlRequest{std::move(req)});
    }
    sync_completion_signal(&queued_signal_);
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override { completer.Reply(fit::ok()); }

  void SetHasPendingRequests(bool pending) {
    has_pending_requests_.store(pending, std::memory_order_release);
  }

  std::vector<usb::RequestVariant> TakeQueuedRequests() {
    std::scoped_lock lock(queued_lock_);
    sync_completion_reset(&queued_signal_);
    return std::exchange(queued_reqs_, {});
  }

  zx_status_t WaitForQueuedRequest() {
    return sync_completion_wait(&queued_signal_, zx::sec(10).get());
  }

  size_t unbound_count() const { return unbound_count_.load(std::memory_order_acquire); }
  size_t get_info_count() const { return get_info_count_.load(std::memory_order_relaxed); }

 protected:
  bool HasPendingRequests() const override {
    return has_pending_requests_.load(std::memory_order_acquire);
  }

  void OnUnbound(fidl::UnbindInfo info, fidl::ServerEnd<fendpoint::Endpoint> server_end) override {
    usb::EndpointServer::OnUnbound(info, std::move(server_end));
    unbound_count_.fetch_add(1, std::memory_order_release);
  }

 private:
  async_dispatcher_t* dispatcher_;
  std::atomic<bool> has_pending_requests_{false};
  std::atomic<size_t> unbound_count_{0};
  std::atomic<size_t> get_info_count_{0};
  std::mutex queued_lock_;
  std::vector<usb::RequestVariant> queued_reqs_;
  sync_completion_t queued_signal_;
};

class SyncEventHandler : public fidl::SyncEventHandler<fendpoint::Endpoint> {
 public:
  void OnCompletion(fidl::Event<fendpoint::Endpoint::OnCompletion>& event) override {
    completions_received_ += event.completion().size();
  }

  size_t completions_received() const { return completions_received_; }

 private:
  size_t completions_received_ = 0;
};

class UsbEndpointServerSdkTest : public zxtest::Test {
 public:
  void SetUp() override {
    ASSERT_OK(server_loop_.StartThread("sdk-ep-server"));
    ASSERT_OK(fake_bti_create(fake_bti_.reset_and_get_address()));
  }

  void TearDown() override { server_loop_.Shutdown(); }

  void DrainServerDispatcher() {
    auto done = std::make_shared<sync_completion_t>();
    ASSERT_OK(
        async::PostTask(server_loop_.dispatcher(), [done] { sync_completion_signal(done.get()); }));
    ASSERT_OK(sync_completion_wait(done.get(), zx::sec(10).get()));
  }

  void DestroyOnServerDispatcher(std::unique_ptr<FakeSdkEndpoint>& ep) {
    sync_completion_t destroyed;
    ASSERT_OK(async::PostTask(server_loop_.dispatcher(), [&] {
      ep.reset();
      sync_completion_signal(&destroyed);
    }));
    ASSERT_OK(sync_completion_wait(&destroyed, zx::sec(10).get()));
  }

  size_t GetPinnedVmoCount() const {
    size_t actual = 0;
    EXPECT_OK(fake_bti_get_pinned_vmos(fake_bti_.get(), nullptr, 0, &actual));
    return actual;
  }

  static void RegisterOneVmo(fidl::SyncClient<fendpoint::Endpoint>& client, uint64_t id,
                             uint64_t size) {
    std::vector<fendpoint::VmoInfo> vmos;
    vmos.emplace_back(std::move(fendpoint::VmoInfo().id(id).size(size)));
    auto res = client->RegisterVmos({std::move(vmos)});
    ASSERT_TRUE(res.is_ok(), "%s", res.error_value().FormatDescription().c_str());
    ASSERT_EQ(res->vmos().size(), 1u);
    EXPECT_EQ(res->vmos().at(0).id(), id);
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_{FUCHSIA_LOG_FATAL};
  async::Loop server_loop_{&kAsyncLoopConfigNeverAttachToThread};
  zx::bti fake_bti_;
};

TEST_F(UsbEndpointServerSdkTest, DestroyWhileDispatcherAliveDoesNotUseAfterFree) {
  auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep = std::make_unique<FakeSdkEndpoint>(fake_bti_, 2, server_loop_.dispatcher(),
                                              std::move(endpoints.server));
  auto shutdown_on_early_exit = fit::defer([&] {
    if (ep) {
      server_loop_.Shutdown();
    }
  });
  fidl::SyncClient<fendpoint::Endpoint> client(std::move(endpoints.client));
  ASSERT_NO_FATAL_FAILURE(RegisterOneVmo(client, 1, zx_system_get_page_size()));
  EXPECT_EQ(GetPinnedVmoCount(), 1u);

  // Destroy the server on server_loop_.dispatcher() while server_loop_ is still running; pending
  // async teardown tasks must observe the invalidated BindingProxy without dereferencing the
  // destroyed EndpointServer.
  ASSERT_NO_FATAL_FAILURE(DestroyOnServerDispatcher(ep));
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  EXPECT_EQ(GetPinnedVmoCount(), 0u);

  SyncEventHandler handler;
  fidl::Status status = client.HandleOneEvent(handler);
  EXPECT_FALSE(status.ok());
}

TEST_F(UsbEndpointServerSdkTest, TryConnectValidationAndDisconnectQuarantine) {
  const size_t page_size = zx_system_get_page_size();
  auto endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep = std::make_unique<FakeSdkEndpoint>(fake_bti_, 2, server_loop_.dispatcher(),
                                              std::move(endpoints1.server));
  auto shutdown_loop = fit::defer([&] { server_loop_.Shutdown(); });
  fidl::SyncClient<fendpoint::Endpoint> client1(std::move(endpoints1.client));
  ASSERT_NO_FATAL_FAILURE(RegisterOneVmo(client1, 7, page_size));
  EXPECT_EQ(GetPinnedVmoCount(), 1u);

  // Invalid handle and overlapping TryConnect must fail without mutating state.
  EXPECT_STATUS(ep->TryConnect(server_loop_.dispatcher(), fidl::ServerEnd<fendpoint::Endpoint>{}),
                ZX_ERR_INVALID_ARGS);
  auto dup_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  EXPECT_STATUS(ep->TryConnect(server_loop_.dispatcher(), std::move(dup_endpoints.server)),
                ZX_ERR_ALREADY_BOUND);
  EXPECT_TRUE(ep->IsBound());
  EXPECT_FALSE(ep->HasDeferredUnpinVmos());

  // Disconnect closes client1 with ZX_ERR_CANCELED, skips OnUnbound, and quarantines VMOs.
  ep->Disconnect();
  EXPECT_FALSE(ep->IsBound());
  EXPECT_TRUE(ep->HasDeferredUnpinVmos());
  EXPECT_EQ(GetPinnedVmoCount(), 1u);
  EXPECT_EQ(ep->GetTotalPinnedBytes(), page_size);

  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  EXPECT_EQ(ep->unbound_count(), 0u);

  SyncEventHandler handler1;
  fidl::Status status = client1.HandleOneEvent(handler1);
  ASSERT_FALSE(status.ok());
  EXPECT_STATUS(status.status(), ZX_ERR_CANCELED);

  // Invalid handle while unbound must still fail with ZX_ERR_INVALID_ARGS.
  EXPECT_STATUS(ep->TryConnect(server_loop_.dispatcher(), fidl::ServerEnd<fendpoint::Endpoint>{}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_FALSE(ep->IsBound());

  // Rebinding succeeds and keeps deferred VMOs pinned until UnpinDeferredVmos().
  auto endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  ASSERT_OK(ep->TryConnect(server_loop_.dispatcher(), std::move(endpoints2.server)));
  fidl::SyncClient<fendpoint::Endpoint> client2(std::move(endpoints2.client));
  ASSERT_NO_FATAL_FAILURE(RegisterOneVmo(client2, 7, page_size));
  EXPECT_EQ(GetPinnedVmoCount(), 2u);
  EXPECT_EQ(ep->GetTotalPinnedBytes(), 2 * page_size);

  ep->UnpinDeferredVmos();
  EXPECT_FALSE(ep->HasDeferredUnpinVmos());
  EXPECT_EQ(GetPinnedVmoCount(), 1u);
  EXPECT_EQ(ep->GetTotalPinnedBytes(), page_size);
}

TEST_F(UsbEndpointServerSdkTest, RetiredRequestsCannotAliasNewClientVmosOrDeliverCompletions) {
  const size_t page_size = zx_system_get_page_size();
  auto endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep = std::make_unique<FakeSdkEndpoint>(fake_bti_, 2, server_loop_.dispatcher(),
                                              std::move(endpoints1.server));
  auto shutdown_loop = fit::defer([&] { server_loop_.Shutdown(); });
  fidl::SyncClient<fendpoint::Endpoint> client1(std::move(endpoints1.client));
  ASSERT_NO_FATAL_FAILURE(RegisterOneVmo(client1, 1, page_size));

  // Queue two requests from client1 (both automatically tagged via ScopedOrigin): one mapped
  // before disconnect (simulating an in-flight transfer completing late) and one still unmapped
  // (simulating a queued transfer resolved lazily after rebind).
  auto make_vmo_req = [](uint64_t vmo_id) {
    frequest::Request req;
    req.defer_completion(false);
    req.data()
        .emplace()
        .emplace_back()
        .buffer(frequest::Buffer::WithVmoId(vmo_id))
        .offset(0)
        .size(64);
    return req;
  };
  {
    std::vector<frequest::Request> reqs;
    reqs.push_back(make_vmo_req(1));
    reqs.push_back(make_vmo_req(1));
    ASSERT_TRUE(client1->QueueRequests({std::move(reqs)}).is_ok());
  }
  ASSERT_OK(ep->WaitForQueuedRequest());
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  auto old_reqs = ep->TakeQueuedRequests();
  ASSERT_EQ(old_reqs.size(), 2u);

  // Map the first request while client1 is still bound.
  ASSERT_OK(ep->get_iter(old_reqs[0], page_size));

  // Disconnect client1 and bind client2, which registers the same VMO ID (1).
  ep->Disconnect();
  ep->UnpinDeferredVmos();
  auto endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  ASSERT_OK(ep->TryConnect(server_loop_.dispatcher(), std::move(endpoints2.server)));
  fidl::SyncClient<fendpoint::Endpoint> client2(std::move(endpoints2.client));
  ASSERT_NO_FATAL_FAILURE(RegisterOneVmo(client2, 1, page_size));

  // Deferred get_iter on client1's unmapped request must fail with ZX_ERR_CANCELED rather than
  // resolving client2's VMO ID 1.
  EXPECT_STATUS(ep->get_iter(old_reqs[1], page_size).status_value(), ZX_ERR_CANCELED);

  // Completing client1's previously mapped request must drop the completion rather than delivering
  // it to client2.
  ep->RequestComplete(ZX_OK, 64, std::move(old_reqs[0]));

  // Queue and complete a fresh request on client2; client2 must receive only its own completion.
  {
    std::vector<frequest::Request> reqs;
    reqs.push_back(make_vmo_req(1));
    ASSERT_TRUE(client2->QueueRequests({std::move(reqs)}).is_ok());
  }
  ASSERT_OK(ep->WaitForQueuedRequest());
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  auto new_reqs = ep->TakeQueuedRequests();
  ASSERT_EQ(new_reqs.size(), 1u);
  ASSERT_OK(ep->get_iter(new_reqs[0], page_size));
  ep->RequestComplete(ZX_OK, 64, std::move(new_reqs[0]));

  SyncEventHandler handler2;
  ASSERT_OK(client2.HandleOneEvent(handler2).status());
  EXPECT_EQ(handler2.completions_received(), 1u);
}

TEST_F(UsbEndpointServerSdkTest, UnregisterVmosDefersWhilePendingRequestsAndEnforcesQuota) {
  const size_t page_size = zx_system_get_page_size();
  auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep = std::make_unique<FakeSdkEndpoint>(fake_bti_, 2, server_loop_.dispatcher(),
                                              std::move(endpoints.server));
  auto shutdown_loop = fit::defer([&] { server_loop_.Shutdown(); });
  fidl::SyncClient<fendpoint::Endpoint> client(std::move(endpoints.client));

  ASSERT_NO_FATAL_FAILURE(RegisterOneVmo(client, 1, usb::EndpointServer::kMaxTotalPinnedBytes));
  EXPECT_EQ(ep->GetTotalPinnedBytes(), usb::EndpointServer::kMaxTotalPinnedBytes);

  // Quota blocks an additional VMO while full quota is registered.
  {
    std::vector<fendpoint::VmoInfo> extra;
    extra.emplace_back(std::move(fendpoint::VmoInfo().id(2).size(page_size)));
    auto res = client->RegisterVmos({std::move(extra)});
    ASSERT_TRUE(res.is_ok());
    EXPECT_TRUE(res->vmos().empty());
  }

  // Unregistering while HasPendingRequests() is true defers unpinning and retains quota accounting.
  ep->SetHasPendingRequests(true);
  {
    auto res = client->UnregisterVmos(std::vector<uint64_t>{1});
    ASSERT_TRUE(res.is_ok());
    EXPECT_TRUE(res->failed_vmo_ids().empty());
  }
  EXPECT_TRUE(ep->HasDeferredUnpinVmos());
  EXPECT_EQ(ep->GetTotalPinnedBytes(), usb::EndpointServer::kMaxTotalPinnedBytes);
  EXPECT_EQ(GetPinnedVmoCount(), 1u);

  ep->SetHasPendingRequests(false);
  ep->UnpinDeferredVmos();
  EXPECT_FALSE(ep->HasDeferredUnpinVmos());
  EXPECT_EQ(ep->GetTotalPinnedBytes(), 0u);
  EXPECT_EQ(GetPinnedVmoCount(), 0u);

  ASSERT_NO_FATAL_FAILURE(RegisterOneVmo(client, 2, page_size));
  EXPECT_EQ(ep->GetTotalPinnedBytes(), page_size);
}

}  // namespace
