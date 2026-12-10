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
#include <lib/zx/pager.h>
#include <lib/zx/port.h>

#include <atomic>
#include <limits>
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
    req.data().emplace().emplace_back().vmo_id(vmo_id).offset(0).size(64);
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

  // Untagged off-RPC orphan requests after rebind must be rejected by get_iter() (leaving
  // origin_generation == 0) and dropped by RequestComplete() rather than resolving client2's VMO 1.
  {
    usb::FidlRequest orphan;
    orphan->defer_completion(false);
    orphan.add_vmo_id(1, 64, 0);
    usb::RequestVariant orphan_var(std::move(orphan));
    EXPECT_STATUS(ep->get_iter(orphan_var, page_size).status_value(), ZX_ERR_CANCELED);
    EXPECT_EQ(std::get<usb::FidlRequest>(orphan_var).origin_generation(), 0u);
    ep->RequestComplete(ZX_OK, 55, std::move(orphan_var));
  }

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

TEST_F(UsbEndpointServerSdkTest, RegisterClientProvidedVmoSharesPhysicalMemoryTest) {
  const size_t page_size = zx_system_get_page_size();
  auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep = std::make_unique<FakeSdkEndpoint>(fake_bti_, 2, server_loop_.dispatcher(),
                                              std::move(endpoints.server));
  auto shutdown_loop = fit::defer([&] { server_loop_.Shutdown(); });
  fidl::SyncClient<fendpoint::Endpoint> client(std::move(endpoints.client));

  zx::vmo shared_vmo;
  ASSERT_OK(zx::vmo::create(page_size * 2, 0, &shared_vmo));

  zx_info_handle_basic_t orig_info{};
  ASSERT_OK(
      shared_vmo.get_info(ZX_INFO_HANDLE_BASIC, &orig_info, sizeof(orig_info), nullptr, nullptr));

  const uint8_t pattern[] = {0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE};
  ASSERT_OK(shared_vmo.write(pattern, 0, sizeof(pattern)));

  zx::vmo dup_for_ep;
  ASSERT_OK(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_for_ep));
  zx::vmo dup_duplicate_id;
  ASSERT_OK(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_duplicate_id));
  zx::vmo dup_invalid_both;
  ASSERT_OK(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_invalid_both));
  zx::vmo resizable_vmo;
  ASSERT_OK(zx::vmo::create(page_size, ZX_VMO_RESIZABLE, &resizable_vmo));
  zx::pager pager;
  ASSERT_OK(zx::pager::create(0, &pager));
  zx::port pager_port;
  ASSERT_OK(zx::port::create(0, &pager_port));
  zx::vmo pager_vmo;
  ASSERT_OK(pager.create_vmo(0, pager_port, 0, page_size, &pager_vmo));
  zx::vmo no_dup_vmo;
  ASSERT_OK(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_DUPLICATE, &no_dup_vmo));
  zx::vmo unbounded_vmo;
  ASSERT_OK(zx::vmo::create(0, ZX_VMO_UNBOUNDED, &unbounded_vmo));
  zx::vmo zero_vmo;
  ASSERT_OK(zx::vmo::create(0, 0, &zero_vmo));
  zx::vmo no_map_vmo;
  ASSERT_OK(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_MAP, &no_map_vmo));
  zx::vmo no_read_vmo;
  ASSERT_OK(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_READ, &no_read_vmo));
  zx::vmo no_write_vmo;
  ASSERT_OK(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_WRITE, &no_write_vmo));
  zx::vmo discardable_vmo;
  ASSERT_OK(zx::vmo::create(page_size, ZX_VMO_DISCARDABLE, &discardable_vmo));
  zx::vmo uncached_vmo;
  ASSERT_OK(zx::vmo::create(page_size, 0, &uncached_vmo));
  ASSERT_OK(uncached_vmo.set_cache_policy(ZX_CACHE_POLICY_UNCACHED));

  std::vector<fendpoint::VmoInfo> vmo_info;
  // Valid client-supplied VMO (`size` omitted).
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(42).vmo(std::move(dup_for_ep))));
  // Invalid: missing `id`.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().size(page_size)));
  // Invalid: duplicate `id`.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(42).vmo(std::move(dup_duplicate_id))));
  // Invalid: `size == 0`.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(43).size(0)));
  // Invalid: both `size` and `vmo` provided.
  vmo_info.emplace_back(
      std::move(fendpoint::VmoInfo().id(44).size(page_size).vmo(std::move(dup_invalid_both))));
  // Invalid: neither `size` nor `vmo` provided.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(45)));
  // Invalid: resizable VMO.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(46).vmo(std::move(resizable_vmo))));
  // Invalid: pager-backed VMO.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(47).vmo(std::move(pager_vmo))));
  // Invalid: missing `ZX_RIGHT_DUPLICATE`.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(48).vmo(std::move(no_dup_vmo))));
  // Invalid: oversized `ZX_VMO_UNBOUNDED` VMO exceeds quota / address limit.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(49).vmo(std::move(unbounded_vmo))));
  // Invalid: oversized `size` exceeds quota / address limit.
  vmo_info.emplace_back(
      std::move(fendpoint::VmoInfo().id(50).size(std::numeric_limits<uint64_t>::max())));
  // Invalid: 0-byte client VMO.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(51).vmo(std::move(zero_vmo))));
  // Invalid: missing `ZX_RIGHT_MAP`.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(52).vmo(std::move(no_map_vmo))));
  // Invalid: missing `ZX_RIGHT_READ`.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(53).vmo(std::move(no_read_vmo))));
  // Invalid: missing `ZX_RIGHT_WRITE`.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(54).vmo(std::move(no_write_vmo))));
  // Invalid: discardable VMO.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(55).vmo(std::move(discardable_vmo))));
  // Invalid: non-cached VMO.
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(56).vmo(std::move(uncached_vmo))));

  auto res = client->RegisterVmos({std::move(vmo_info)});
  ASSERT_TRUE(res.is_ok(), "%s", res.error_value().FormatDescription().c_str());
  ASSERT_EQ(res->vmos().size(), 1u);
  EXPECT_EQ(res->vmos().at(0).id(), 42u);
  auto& opt_vmo = res->vmos().at(0).vmo();
  ASSERT_TRUE(opt_vmo.has_value());
  zx::vmo returned_vmo = std::move(*opt_vmo);
  ASSERT_TRUE(returned_vmo.is_valid());

  zx_info_handle_basic_t ret_info{};
  ASSERT_OK(
      returned_vmo.get_info(ZX_INFO_HANDLE_BASIC, &ret_info, sizeof(ret_info), nullptr, nullptr));
  EXPECT_EQ(ret_info.koid, orig_info.koid);

  EXPECT_EQ(GetPinnedVmoCount(), 1u);
  EXPECT_EQ(ep->GetTotalPinnedBytes(), page_size * 2);

  usb::FidlRequest req;
  req.add_vmo_id(42, sizeof(pattern), 0);
  usb::RequestVariant req_var(std::move(req));
  auto iters = ep->get_iter(req_var, page_size);
  ASSERT_OK(iters);
  ASSERT_EQ(iters->size(), 1u);
  EXPECT_EQ((*iters->at(0).begin()).second, sizeof(pattern));

  auto& fidl_req = std::get<usb::FidlRequest>(req_var);
  uint8_t read_back[sizeof(pattern)] = {};
  auto copy_res =
      fidl_req.CachedCopyFrom(0, read_back, sizeof(read_back),
                              [&](frequest::VmoId vmo_id) { return ep->GetMapped(vmo_id); });
  ASSERT_OK(copy_res);
  EXPECT_BYTES_EQ(read_back, pattern, sizeof(pattern));
}

TEST_F(UsbEndpointServerSdkTest, RegisterClientProvidedVmoSharedAcrossEndpointsTest) {
  const size_t page_size = zx_system_get_page_size();
  auto endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep1 = std::make_unique<FakeSdkEndpoint>(fake_bti_, 2, server_loop_.dispatcher(),
                                               std::move(endpoints1.server));
  auto endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep2 = std::make_unique<FakeSdkEndpoint>(fake_bti_, 3, server_loop_.dispatcher(),
                                               std::move(endpoints2.server));
  auto shutdown_loop = fit::defer([&] { server_loop_.Shutdown(); });
  fidl::SyncClient<fendpoint::Endpoint> client1(std::move(endpoints1.client));
  fidl::SyncClient<fendpoint::Endpoint> client2(std::move(endpoints2.client));

  zx::vmo shared_vmo;
  ASSERT_OK(zx::vmo::create(page_size * 2, 0, &shared_vmo));
  zx_info_handle_basic_t orig_info{};
  ASSERT_OK(
      shared_vmo.get_info(ZX_INFO_HANDLE_BASIC, &orig_info, sizeof(orig_info), nullptr, nullptr));

  auto register_shared = [&](fidl::SyncClient<fendpoint::Endpoint>& client) {
    zx::vmo dup;
    ASSERT_OK(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup));
    std::vector<fendpoint::VmoInfo> vmo_info;
    vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(42).vmo(std::move(dup))));
    auto res = client->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(res.is_ok(), "%s", res.error_value().FormatDescription().c_str());
    ASSERT_EQ(res->vmos().size(), 1u);
    EXPECT_EQ(res->vmos().at(0).id(), 42u);
    const auto& opt_vmo = res->vmos().at(0).vmo();
    ASSERT_TRUE(opt_vmo.has_value());
    zx_info_handle_basic_t ret_info{};
    ASSERT_OK(
        opt_vmo->get_info(ZX_INFO_HANDLE_BASIC, &ret_info, sizeof(ret_info), nullptr, nullptr));
    EXPECT_EQ(ret_info.koid, orig_info.koid);
  };

  auto verify_read = [&](FakeSdkEndpoint* endpoint, const uint8_t* expected, size_t len) {
    usb::FidlRequest req;
    req.add_vmo_id(42, len, 0);
    usb::RequestVariant req_var(std::move(req));
    auto iters = endpoint->get_iter(req_var, page_size);
    ASSERT_OK(iters);
    ASSERT_EQ(iters->size(), 1u);
    EXPECT_EQ((*iters->at(0).begin()).second, len);

    auto& fidl_req = std::get<usb::FidlRequest>(req_var);
    std::vector<uint8_t> read_back(len, 0);
    auto copy_res = fidl_req.CachedCopyFrom(
        0, read_back.data(), read_back.size(),
        [endpoint](frequest::VmoId vmo_id) { return endpoint->GetMapped(vmo_id); });
    ASSERT_OK(copy_res);
    EXPECT_BYTES_EQ(read_back.data(), expected, len);
  };

  ASSERT_NO_FATAL_FAILURE(register_shared(client1));
  ASSERT_NO_FATAL_FAILURE(register_shared(client2));
  EXPECT_EQ(GetPinnedVmoCount(), 2u);
  EXPECT_EQ(ep1->GetTotalPinnedBytes(), page_size * 2);
  EXPECT_EQ(ep2->GetTotalPinnedBytes(), page_size * 2);

  // Writes to shared_vmo after registration must be visible to both endpoints.
  const uint8_t updated_pattern[] = {0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC};
  ASSERT_OK(shared_vmo.write(updated_pattern, 0, sizeof(updated_pattern)));
  ASSERT_NO_FATAL_FAILURE(verify_read(ep1.get(), updated_pattern, sizeof(updated_pattern)));
  ASSERT_NO_FATAL_FAILURE(verify_read(ep2.get(), updated_pattern, sizeof(updated_pattern)));

  // Unregistering VmoId 42 on ep1 must unpin only ep1's PMT while keeping ep2 pinned and usable.
  auto unreg1 = client1->UnregisterVmos({{42}});
  ASSERT_TRUE(unreg1.is_ok(), "%s", unreg1.error_value().FormatDescription().c_str());
  EXPECT_TRUE(unreg1->failed_vmo_ids().empty());
  EXPECT_TRUE(unreg1->errors().empty());
  EXPECT_EQ(GetPinnedVmoCount(), 1u);
  EXPECT_EQ(ep1->GetTotalPinnedBytes(), 0u);
  EXPECT_EQ(ep2->GetTotalPinnedBytes(), page_size * 2);

  const uint8_t post_unreg_pattern[] = {0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54};
  ASSERT_OK(shared_vmo.write(post_unreg_pattern, 0, sizeof(post_unreg_pattern)));
  ASSERT_NO_FATAL_FAILURE(verify_read(ep2.get(), post_unreg_pattern, sizeof(post_unreg_pattern)));

  auto unreg2 = client2->UnregisterVmos({{42}});
  ASSERT_TRUE(unreg2.is_ok(), "%s", unreg2.error_value().FormatDescription().c_str());
  EXPECT_TRUE(unreg2->failed_vmo_ids().empty());
  EXPECT_TRUE(unreg2->errors().empty());
  EXPECT_EQ(GetPinnedVmoCount(), 0u);
  EXPECT_EQ(ep2->GetTotalPinnedBytes(), 0u);
}

TEST_F(UsbEndpointServerSdkTest, NeverBoundServerRejectsGetIter) {
  auto shutdown_loop = fit::defer([&] { server_loop_.Shutdown(); });
  auto ep = std::make_unique<FakeSdkEndpoint>(fake_bti_, 2, server_loop_.dispatcher(),
                                              fidl::ServerEnd<fendpoint::Endpoint>{});
  usb::FidlRequest req;
  req.add_vmo_id(1, 64, 0);
  usb::RequestVariant req_var(std::move(req));
  EXPECT_STATUS(ep->get_iter(req_var, zx_system_get_page_size()).status_value(), ZX_ERR_CANCELED);
  EXPECT_EQ(std::get<usb::FidlRequest>(req_var).origin_generation(), 0u);
}

}  // namespace
