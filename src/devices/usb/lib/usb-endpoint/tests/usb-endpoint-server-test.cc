// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-endpoint/usb-endpoint-server.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-testing/dispatcher_stub.h>
#include <lib/async/cpp/task.h>
#include <lib/fake-bti/bti.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/completion.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/pager.h>
#include <lib/zx/port.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <atomic>
#include <deque>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <thread>
#include <utility>
#include <vector>

#include <zxtest/zxtest.h>

namespace {

namespace frequest = fuchsia_hardware_usb_request;

class SyncCompletionHandler
    : public fidl::SyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint> {
 public:
  void OnCompletion(
      fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) override {
    for (const auto& c : event.completion()) {
      statuses.push_back(c.status());
      transfer_sizes.push_back(c.transfer_size());
    }
  }
  std::vector<std::optional<zx_status_t>> statuses;
  std::vector<std::optional<uint64_t>> transfer_sizes;
};

// Wraps an async_loop dispatcher so tests can force async_cancel_wait() to return
// ZX_ERR_NOT_FOUND while a channel-readable packet is already queued.
struct NoCancelWaitDispatcher final : public async::DispatcherStub {
  explicit NoCancelWaitDispatcher(async_dispatcher_t* inner_disp) : inner(inner_disp) {}

  zx::time Now() override { return zx::time(async_now(inner)); }
  zx_status_t BeginWait(async_wait_t* wait) override { return async_begin_wait(inner, wait); }
  zx_status_t CancelWait(async_wait_t* wait) override {
    if (deny_cancel_wait.load(std::memory_order_acquire)) {
      cancel_wait_denied_count.fetch_add(1, std::memory_order_relaxed);
      return ZX_ERR_NOT_FOUND;
    }
    return async_cancel_wait(inner, wait);
  }
  zx_status_t PostTask(async_task_t* task) override { return async_post_task(inner, task); }
  zx_status_t CancelTask(async_task_t* task) override { return async_cancel_task(inner, task); }

  async_dispatcher_t* inner;
  std::atomic<bool> deny_cancel_wait{false};
  std::atomic<size_t> cancel_wait_denied_count{0};
};

// Thread-safe FIFO buffer for FidlRequests constructed inside QueueRequests() so tests observe
// requests automatically stamped by BindingProxy's ScopedOrigin.
class QueuedRequestBuffer {
 public:
  void Push(std::vector<fuchsia_hardware_usb_request::Request>& requests) {
    std::lock_guard<std::mutex> lock(lock_);
    for (auto& req : requests) {
      queue_.emplace_back(std::move(req));
    }
    if (!queue_.empty()) {
      sync_completion_signal(&queued_);
    }
  }

  usb::FidlRequest Pop() {
    while (true) {
      {
        std::lock_guard<std::mutex> lock(lock_);
        if (!queue_.empty()) {
          auto req = std::move(queue_.front());
          queue_.pop_front();
          if (queue_.empty()) {
            sync_completion_reset(&queued_);
          }
          return req;
        }
      }
      zx_status_t status = sync_completion_wait(&queued_, zx::sec(30).get());
      EXPECT_OK(status);
      if (status != ZX_OK) {
        return usb::FidlRequest{
            std::move(fuchsia_hardware_usb_request::Request{}.defer_completion(false))};
      }
    }
  }

 private:
  std::mutex lock_;
  sync_completion_t queued_;
  std::deque<usb::FidlRequest> queue_;
};

template <typename EndpointT, typename ClientT>
usb::FidlRequest SendAndPopRequest(ClientT& client, EndpointT* ep, bool defer_completion,
                                   std::optional<uint64_t> vmo_id = std::nullopt,
                                   uint64_t size = 0) {
  fuchsia_hardware_usb_request::Request req;
  req.defer_completion(defer_completion);
  usb::FidlRequest fidl_req(std::move(req));
  if (vmo_id.has_value()) {
    fidl_req.add_vmo_id(*vmo_id, size, 0);
  }
  std::vector<fuchsia_hardware_usb_request::Request> reqs;
  reqs.push_back(fidl_req.take_request());
  auto result = client->QueueRequests(
      fuchsia_hardware_usb_endpoint::EndpointQueueRequestsRequest{std::move(reqs)});
  if (result.is_error()) {
    ADD_FAILURE("QueueRequests failed: %s", result.error_value().FormatDescription().c_str());
    return usb::FidlRequest{
        std::move(fuchsia_hardware_usb_request::Request{}.defer_completion(defer_completion))};
  }
  return ep->PopQueuedRequest();
}

template <typename EndpointT>
void ExpectRequestRejectedAndUnadopted(EndpointT* ep, usb::FidlRequest req,
                                       uint64_t transfer_size) {
  usb::RequestVariant req_var(std::move(req));
  EXPECT_STATUS(ep->get_iter(req_var, zx_system_get_page_size()), ZX_ERR_CANCELED);
  EXPECT_EQ(std::get<usb::FidlRequest>(req_var).origin_generation(), 0u);

  zx::eventpair wake_local, wake_remote;
  ASSERT_OK(zx::eventpair::create(0, &wake_local, &wake_remote));
  ep->RequestComplete(ZX_OK, transfer_size, std::move(req_var), std::move(wake_local));
  zx_signals_t wake_observed = 0;
  ASSERT_OK(
      wake_remote.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &wake_observed));
  EXPECT_NE(wake_observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);
}

template <typename EndpointT>
void ExpectOffRpcOrphanRejected(EndpointT* ep, uint64_t vmo_id, uint64_t transfer_size) {
  usb::FidlRequest orphan;
  orphan->defer_completion(false);
  orphan.add_vmo_id(vmo_id, 64, 0);
  ASSERT_NO_FATAL_FAILURE(ExpectRequestRejectedAndUnadopted(ep, std::move(orphan), transfer_size));
}

void ExpectSingleCompletion(fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint>& client,
                            uint64_t expected_size, zx_status_t expected_status = ZX_OK) {
  zx_signals_t observed = 0;
  ASSERT_OK(client.client_end().channel().wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                                   zx::deadline_after(zx::sec(30)), &observed));
  ASSERT_NE(observed & ZX_CHANNEL_READABLE, 0u);
  SyncCompletionHandler handler;
  ASSERT_TRUE(client.HandleOneEvent(handler).ok());
  ASSERT_EQ(handler.statuses.size(), 1u);
  EXPECT_EQ(handler.statuses[0], expected_status);
  ASSERT_EQ(handler.transfer_sizes.size(), 1u);
  EXPECT_EQ(handler.transfer_sizes[0], expected_size);
}

class FakeEndpoint : public usb::EndpointServer {
 public:
  FakeEndpoint(const zx::bti& bti, uint8_t ep_addr,
               fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server,
               usb::ScatterGatherSupport sg_support = usb::ScatterGatherSupport::kSupported,
               bool wrap_cancel_wait = false)
      : usb::EndpointServer(bti, ep_addr, sg_support),
        wrapped_dispatcher_(loop_.dispatcher()),
        active_dispatcher_(wrap_cancel_wait ? &wrapped_dispatcher_ : loop_.dispatcher()) {
    loop_.StartThread("fake-endpoint-loop");
    if (server.is_valid()) {
      Connect(active_dispatcher_, std::move(server));
    }
  }

  ~FakeEndpoint() override { loop_.Shutdown(); }

  // fuchsia_hardware_usb_new.Endpoint protocol implementation.
  void GetInfo(GetInfoCompleter::Sync& completer) override {
    get_info_count_.fetch_add(1, std::memory_order_relaxed);
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    get_alignment_info_count_.fetch_add(1, std::memory_order_relaxed);
    usb::EndpointServer::GetAlignmentInfo(completer);
  }
  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    queued_requests_.Push(request.req());
    queue_requests_count_.fetch_add(1, std::memory_order_relaxed);
  }

  usb::FidlRequest PopQueuedRequest() { return queued_requests_.Pop(); }

  void DenyCancelWaitForTesting(bool deny) {
    wrapped_dispatcher_.deny_cancel_wait.store(deny, std::memory_order_release);
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    cancel_all_count_.fetch_add(1, std::memory_order_relaxed);
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void TriggerUnbound(fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) {
    OnUnbound(fidl::UnbindInfo::Close(ZX_OK), std::move(server_end));
  }

  void TriggerConnectDirect(fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) {
    auto done = std::make_shared<sync_completion_t>();
    ASSERT_OK(
        async::PostTask(loop_.dispatcher(), [this, server = std::move(server_end), done]() mutable {
          Connect(active_dispatcher_, std::move(server));
          sync_completion_signal(done.get());
        }));
    ASSERT_OK(sync_completion_wait(done.get(), ZX_TIME_INFINITE));
  }

  void TriggerDisconnectAndTryConnect(
      fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end,
      zx_status_t close_epitaph) {
    struct State {
      sync_completion_t done;
      zx_status_t status = ZX_ERR_INTERNAL;
    };
    auto state = std::make_shared<State>();
    ASSERT_OK(async::PostTask(
        loop_.dispatcher(), [this, server = std::move(server_end), close_epitaph, state]() mutable {
          Disconnect(close_epitaph);
          state->status = TryConnect(active_dispatcher_, std::move(server));
          sync_completion_signal(&state->done);
        }));
    ASSERT_OK(sync_completion_wait(&state->done, ZX_TIME_INFINITE));
    ASSERT_OK(state->status);
  }

  void Shutdown() { loop_.Shutdown(); }

  void SetSkipBaseOnUnbound(bool skip) {
    skip_base_on_unbound_.store(skip, std::memory_order_release);
  }

  void SetHasPendingRequests(bool pending) {
    has_pending_requests_.store(pending, std::memory_order_release);
  }

  async_dispatcher_t* dispatcher() { return loop_.dispatcher(); }

  size_t cancel_wait_denied_count() const {
    return wrapped_dispatcher_.cancel_wait_denied_count.load(std::memory_order_relaxed);
  }
  size_t get_info_count() const { return get_info_count_.load(std::memory_order_relaxed); }
  size_t get_alignment_info_count() const {
    return get_alignment_info_count_.load(std::memory_order_relaxed);
  }
  size_t queue_requests_count() const {
    return queue_requests_count_.load(std::memory_order_relaxed);
  }
  size_t cancel_all_count() const { return cancel_all_count_.load(std::memory_order_relaxed); }
  size_t unbound_count() const { return unbound_count_.load(std::memory_order_acquire); }

  sync_completion_t unbound_;

 protected:
  bool HasPendingRequests() const override {
    return has_pending_requests_.load(std::memory_order_acquire);
  }

  void OnUnbound(fidl::UnbindInfo info,
                 fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) override {
    if (!skip_base_on_unbound_.load(std::memory_order_acquire)) {
      usb::EndpointServer::OnUnbound(info, std::move(server_end));
    }
    unbound_count_.fetch_add(1, std::memory_order_release);
    sync_completion_signal(&unbound_);
  }

 private:
  std::atomic<bool> skip_base_on_unbound_{false};
  std::atomic<bool> has_pending_requests_{false};
  std::atomic<size_t> unbound_count_{0};
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  NoCancelWaitDispatcher wrapped_dispatcher_;
  async_dispatcher_t* active_dispatcher_;
  std::atomic<size_t> get_info_count_{0};
  std::atomic<size_t> get_alignment_info_count_{0};
  std::atomic<size_t> queue_requests_count_{0};
  std::atomic<size_t> cancel_all_count_{0};
  QueuedRequestBuffer queued_requests_;
};

class UsbEndpointServerTest : public zxtest::Test {
 public:
  void SetUp() override {
    client_loop_.StartThread("client-loop");
    for (size_t i = 0; i < std::size(fake_bti_paddrs_); i++) {
      fake_bti_paddrs_[i] = FAKE_BTI_PHYS_ADDR * (i + 1);
    }
    ASSERT_OK(fake_bti_create_with_paddrs(fake_bti_paddrs_, std::size(fake_bti_paddrs_),
                                          fake_bti_.reset_and_get_address()));

    auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    ep_ = std::make_unique<FakeEndpoint>(fake_bti_, 0, std::move(endpoints.server));

    client_.Bind(std::move(endpoints.client), client_loop_.dispatcher(), &event_handler_);
  }

  void TearDown() override {
    client_loop_.Shutdown();
    ep_.reset();
  }

  static void RegisterClientVmos(fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint>& client,
                                 const std::vector<uint64_t>& ids,
                                 std::vector<zx::vmo>* out_vmos = nullptr) {
    std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmos;
    for (uint64_t id : ids) {
      vmos.emplace_back(std::move(
          fuchsia_hardware_usb_endpoint::VmoInfo().id(id).size(zx_system_get_page_size())));
    }
    auto res = client->RegisterVmos({std::move(vmos)});
    ASSERT_TRUE(res.is_ok());
    ASSERT_EQ(res->vmos().size(), ids.size());
    for (size_t i = 0; i < ids.size(); ++i) {
      EXPECT_EQ(res->vmos().at(i).id(), ids[i]);
      if (out_vmos != nullptr && res->vmos().at(i).vmo().has_value()) {
        out_vmos->push_back(std::move(res->vmos().at(i).vmo().value()));
      }
    }
  }

  static void RegisterSharedClientVmos(
      fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint>& client,
      const std::vector<uint64_t>& ids) {
    std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmos;
    for (uint64_t id : ids) {
      vmos.emplace_back(std::move(
          fuchsia_hardware_usb_endpoint::VmoInfo().id(id).size(zx_system_get_page_size())));
    }
    struct State {
      sync_completion_t done;
      std::atomic<bool> ok{false};
      std::vector<uint64_t> returned_ids;
    };
    auto state = std::make_shared<State>();
    client->RegisterVmos({std::move(vmos)})
        .Then([state](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& res) {
          if (res.is_ok()) {
            state->ok.store(true, std::memory_order_release);
            for (const auto& v : res->vmos()) {
              if (v.id().has_value()) {
                state->returned_ids.push_back(*v.id());
              }
            }
          }
          sync_completion_signal(&state->done);
        });
    ASSERT_OK(sync_completion_wait(&state->done, zx::sec(30).get()));
    ASSERT_TRUE(state->ok.load(std::memory_order_acquire));
    ASSERT_EQ(state->returned_ids.size(), ids.size());
    for (size_t i = 0; i < ids.size(); ++i) {
      EXPECT_EQ(state->returned_ids[i], ids[i]);
    }
  }

  void DrainServerDispatcher(async_dispatcher_t* dispatcher = nullptr) {
    async_dispatcher_t* target = dispatcher ? dispatcher : ep_->dispatcher();
    auto done = std::make_shared<sync_completion_t>();
    ASSERT_OK(async::PostTask(target, [done] { sync_completion_signal(done.get()); }));
    ASSERT_OK(sync_completion_wait(done.get(), zx::sec(30).get()));
  }

  std::vector<std::shared_ptr<const void>> TakePinnedVmosOnDispatcher() {
    struct TakeState {
      sync_completion_t done;
      std::vector<std::shared_ptr<const void>> out;
    };
    auto state = std::make_shared<TakeState>();
    zx_status_t post_status = async::PostTask(ep_->dispatcher(), [ep = ep_.get(), state] {
      state->out = ep->TakePinnedVmosForQuarantine();
      sync_completion_signal(&state->done);
    });
    EXPECT_OK(post_status);
    if (post_status != ZX_OK) {
      return {};
    }
    EXPECT_OK(sync_completion_wait(&state->done, ZX_TIME_INFINITE));
    return std::move(state->out);
  }

  void VerifyRegisteredVmos(size_t count) {
    size_t actual;
    EXPECT_OK(fake_bti_get_pinned_vmos(fake_bti_.get(), nullptr, 0, &actual));
    EXPECT_EQ(actual, count);
  }

 protected:
  async::Loop client_loop_{&kAsyncLoopConfigNeverAttachToThread};
  zx_paddr_t fake_bti_paddrs_[256];
  zx::bti fake_bti_;
  std::unique_ptr<FakeEndpoint> ep_;
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client_;

  class EventHandler : public fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint> {
   public:
    void OnCompletion(
        fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) override {
      completion_count_++;
      request_count_ += static_cast<uint32_t>(event.completion().size());
      sync_completion_signal(&received_on_completion_);
    }

    void on_fidl_error(fidl::UnbindInfo error) override {
      fidl_error_status_.store(error.status());
      sync_completion_signal(&fidl_error_);
    }

    sync_completion_t received_on_completion_;
    sync_completion_t fidl_error_;
    std::atomic_uint32_t completion_count_{0};
    std::atomic_uint32_t request_count_{0};
    std::atomic<zx_status_t> fidl_error_status_{ZX_OK};
  };
  EventHandler event_handler_;
};

TEST_F(UsbEndpointServerTest, RegisterVmosTest) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(32)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        EXPECT_EQ(result->vmos().size(), 1);
        EXPECT_EQ(result->vmos().at(0).id(), 8);
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  VerifyRegisteredVmos(1);
  auto tmp_req = fuchsia_hardware_usb_request::Request();
  tmp_req.data().emplace().emplace_back().vmo_id(8).offset(0).size(32);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(tmp_req)));
  auto iters = ep_->get_iter(req_var, zx_system_get_page_size());
  ASSERT_TRUE(iters.is_ok());
  EXPECT_EQ(iters->size(), 1);
  EXPECT_EQ((*iters->at(0).begin()).second, 32);
}

TEST_F(UsbEndpointServerTest, RegisterMultipleVmosTest) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(32)));
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(5).size(16)));
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(48)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        EXPECT_EQ(result->vmos().size(), 2);
        EXPECT_EQ(result->vmos().at(0).id(), 8);
        EXPECT_EQ(result->vmos().at(1).id(), 5);
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  VerifyRegisteredVmos(2);
  auto tmp_req = fuchsia_hardware_usb_request::Request();
  tmp_req.data().emplace().emplace_back().vmo_id(8).offset(0).size(32);
  tmp_req.data()->emplace_back().vmo_id(5).offset(0).size(16);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(tmp_req)));
  auto iters = ep_->get_iter(req_var, zx_system_get_page_size());
  ASSERT_TRUE(iters.is_ok());
  EXPECT_EQ(iters->size(), 2);
  EXPECT_EQ((*iters->at(0).begin()).second, 32);
  EXPECT_EQ((*iters->at(1).begin()).second, 16);
}

TEST_F(UsbEndpointServerTest, RegisterVmoWithOffsetTest) {
  const size_t page_size = zx_system_get_page_size();
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size * 4)));
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(9).size(page_size / 2)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        EXPECT_EQ(result->vmos().size(), 2);
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  VerifyRegisteredVmos(2);

  // Request with offset 0
  auto req0 = fuchsia_hardware_usb_request::Request();
  req0.data().emplace().emplace_back().vmo_id(8).offset(0).size(64);
  auto req0_var = usb::RequestVariant(usb::FidlRequest(std::move(req0)));
  auto iters0 = ep_->get_iter(req0_var, page_size);
  ASSERT_TRUE(iters0.is_ok());
  auto [phys0, size0] = *iters0->at(0).begin();
  EXPECT_EQ(size0, 64);

  // Request with non-zero page-aligned offset
  auto req1 = fuchsia_hardware_usb_request::Request();
  req1.data().emplace().emplace_back().vmo_id(8).offset(page_size).size(128);
  auto req1_var = usb::RequestVariant(usb::FidlRequest(std::move(req1)));
  auto iters1 = ep_->get_iter(req1_var, page_size);
  ASSERT_TRUE(iters1.is_ok());
  auto [phys1, size1] = *iters1->at(0).begin();
  EXPECT_EQ(size1, 128);
  EXPECT_NE(phys0, phys1);

  // Request with non-page-aligned offset
  auto req2 = fuchsia_hardware_usb_request::Request();
  req2.data().emplace().emplace_back().vmo_id(8).offset(page_size + 64).size(128);
  auto req2_var = usb::RequestVariant(usb::FidlRequest(std::move(req2)));
  auto iters2 = ep_->get_iter(req2_var, page_size);
  ASSERT_TRUE(iters2.is_ok());
  auto [phys2, size2] = *iters2->at(0).begin();
  EXPECT_EQ(size2, 128);
  EXPECT_EQ(phys2, phys1 + 64);

  // Request spanning page boundary (64 bytes in page 0, 64 bytes in page 1)
  auto req3 = fuchsia_hardware_usb_request::Request();
  req3.data().emplace().emplace_back().vmo_id(8).offset(page_size - 64).size(128);
  auto req3_var = usb::RequestVariant(usb::FidlRequest(std::move(req3)));
  auto iters3 = ep_->get_iter(req3_var, page_size);
  ASSERT_TRUE(iters3.is_ok());
  auto it3 = iters3->at(0).begin();
  auto [phys3_0, size3_0] = *it3;
  EXPECT_EQ(size3_0, 64);
  ++it3;
  auto [phys3_1, size3_1] = *it3;
  EXPECT_EQ(size3_1, 64);
  EXPECT_EQ(phys3_1, phys1);

  // Request on single-page VMO (id 9) with non-zero offset
  auto req4 = fuchsia_hardware_usb_request::Request();
  req4.data().emplace().emplace_back().vmo_id(9).offset(32).size(64);
  auto req4_var = usb::RequestVariant(usb::FidlRequest(std::move(req4)));
  auto iters4 = ep_->get_iter(req4_var, page_size);
  ASSERT_TRUE(iters4.is_ok());
  auto [phys4, size4] = *iters4->at(0).begin();
  EXPECT_EQ(size4, 64);
}

TEST_F(UsbEndpointServerTest, GetIterInvalidVmoIdTest) {
  const size_t page_size = zx_system_get_page_size();
  auto req = fuchsia_hardware_usb_request::Request();
  req.data().emplace().emplace_back().vmo_id(999).offset(0).size(64);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(req)));
  auto iters = ep_->get_iter(req_var, page_size);
  ASSERT_TRUE(iters.is_error());
  EXPECT_EQ(iters.status_value(), ZX_ERR_NOT_FOUND);
}

TEST_F(UsbEndpointServerTest, GetIterOutOfBoundsOffsetTest) {
  const size_t page_size = zx_system_get_page_size();
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  // Offset equal to VMO size
  auto req0 = fuchsia_hardware_usb_request::Request();
  req0.data().emplace().emplace_back().vmo_id(8).offset(page_size).size(64);
  auto req0_var = usb::RequestVariant(usb::FidlRequest(std::move(req0)));
  auto iters0 = ep_->get_iter(req0_var, page_size);
  ASSERT_TRUE(iters0.is_error());
  EXPECT_EQ(iters0.status_value(), ZX_ERR_OUT_OF_RANGE);

  // Offset exceeding VMO size
  auto req1 = fuchsia_hardware_usb_request::Request();
  req1.data().emplace().emplace_back().vmo_id(8).offset(page_size * 2).size(64);
  auto req1_var = usb::RequestVariant(usb::FidlRequest(std::move(req1)));
  auto iters1 = ep_->get_iter(req1_var, page_size);
  ASSERT_TRUE(iters1.is_error());
  EXPECT_EQ(iters1.status_value(), ZX_ERR_OUT_OF_RANGE);
}

TEST_F(UsbEndpointServerTest, GetIterOutOfBoundsRangeTest) {
  const size_t page_size = zx_system_get_page_size();
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  // Offset + size > VMO size
  auto req = fuchsia_hardware_usb_request::Request();
  req.data().emplace().emplace_back().vmo_id(8).offset(page_size - 32).size(64);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(req)));
  auto iters = ep_->get_iter(req_var, page_size);
  ASSERT_TRUE(iters.is_error());
  EXPECT_EQ(iters.status_value(), ZX_ERR_OUT_OF_RANGE);
}

TEST_F(UsbEndpointServerTest, GetIterInvalidSizeTest) {
  const size_t page_size = zx_system_get_page_size();
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  // Size 0
  auto req = fuchsia_hardware_usb_request::Request();
  req.data().emplace().emplace_back().vmo_id(8).offset(0).size(0);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(req)));
  auto iters = ep_->get_iter(req_var, page_size);
  ASSERT_TRUE(iters.is_error());
  EXPECT_EQ(iters.status_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(UsbEndpointServerTest, UnregisterVmosTest) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(32)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  sync_completion_reset(&wait);

  VerifyRegisteredVmos(1);

  client_->UnregisterVmos(std::vector<uint64_t>{4})
      .Then(
          [&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::UnregisterVmos>& result) {
            ASSERT_TRUE(result.is_ok());
            EXPECT_EQ(result->failed_vmo_ids().size(), 1);
            EXPECT_EQ(result->failed_vmo_ids().at(0), 4);
            sync_completion_signal(&wait);
          });
  sync_completion_wait(&wait, zx::time::infinite().get());
  sync_completion_reset(&wait);

  VerifyRegisteredVmos(1);

  client_->UnregisterVmos(std::vector<uint64_t>{8, 3})
      .Then(
          [&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::UnregisterVmos>& result) {
            ASSERT_TRUE(result.is_ok());
            EXPECT_EQ(result->failed_vmo_ids().size(), 1);
            EXPECT_EQ(result->failed_vmo_ids().at(0), 3);
            sync_completion_signal(&wait);
          });
  sync_completion_wait(&wait, zx::time::infinite().get());
  sync_completion_reset(&wait);

  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, UnboundTest) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(32)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  VerifyRegisteredVmos(1);

  // Trigger unbind
  {
    auto unused = std::move(client_);
  }

  sync_completion_wait(&ep_->unbound_, zx::time::infinite().get());
  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, RequestCompleteFidlTest) {
  ep_->RequestComplete(
      ZX_OK, 0,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(false))));
  sync_completion_wait(&event_handler_.received_on_completion_, zx::time::infinite().get());
  EXPECT_EQ(event_handler_.completion_count_.load(), 1);
  EXPECT_EQ(event_handler_.request_count_.load(), 1);
  sync_completion_reset(&event_handler_.received_on_completion_);

  ep_->RequestComplete(
      ZX_OK, 0,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(false))));
  sync_completion_wait(&event_handler_.received_on_completion_, zx::time::infinite().get());
  EXPECT_EQ(event_handler_.completion_count_.load(), 2);
  EXPECT_EQ(event_handler_.request_count_.load(), 2);
  sync_completion_reset(&event_handler_.received_on_completion_);
}

TEST_F(UsbEndpointServerTest, RequestCompleteDeferredFidlTest) {
  ep_->RequestComplete(
      ZX_OK, 5,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(true))));

  ep_->RequestComplete(
      ZX_OK, 9,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(true))));

  ep_->RequestComplete(
      ZX_ERR_INTERNAL, 0,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(true))));

  sync_completion_wait(&event_handler_.received_on_completion_, zx::time::infinite().get());
  EXPECT_EQ(event_handler_.completion_count_.load(), 1);
  EXPECT_EQ(event_handler_.request_count_.load(), 3);
  sync_completion_reset(&event_handler_.received_on_completion_);

  ep_->RequestComplete(
      ZX_OK, 15,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(true))));

  ep_->RequestComplete(
      ZX_OK, 3,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(false))));

  sync_completion_wait(&event_handler_.received_on_completion_, zx::time::infinite().get());
  EXPECT_EQ(event_handler_.completion_count_.load(), 2);
  EXPECT_EQ(event_handler_.request_count_.load(), 5);
  sync_completion_reset(&event_handler_.received_on_completion_);
}

TEST_F(UsbEndpointServerTest, RequestCompleteBatchSplittingTest) {
  // Queue 70 deferred completions.
  for (size_t i = 0; i < 70; ++i) {
    ep_->RequestComplete(ZX_OK, 1,
                         usb::FidlRequest(std::move(
                             fuchsia_hardware_usb_request::Request().defer_completion(true))));
  }

  // Queue 1 non-deferred completion to trigger the flush of all 71 accumulated completions.
  ep_->RequestComplete(
      ZX_OK, 1,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(false))));

  // Wait until all 71 completions are received by the client.
  while (event_handler_.request_count_.load() < 71) {
    ASSERT_OK(sync_completion_wait(&event_handler_.received_on_completion_, zx::sec(60).get()));
    sync_completion_reset(&event_handler_.received_on_completion_);
  }

  EXPECT_EQ(event_handler_.request_count_.load(), 71);
  // With kMaxBatchSize = 64 (fendpoint::kMaxCompletionsPerEvent), 71 completions must be split
  // across 2 events (64, 7).
  EXPECT_EQ(event_handler_.completion_count_.load(), 2);
}

TEST_F(UsbEndpointServerTest, OnUnboundBatchSplittingTest) {
  // Queue 71 deferred completions.
  for (size_t i = 0; i < 71; ++i) {
    ep_->RequestComplete(ZX_OK, 1,
                         usb::FidlRequest(std::move(
                             fuchsia_hardware_usb_request::Request().defer_completion(true))));
  }

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  // OnUnbound() consumes the server end, so the client observes PEER_CLOSED and tears down
  // asynchronously on client_loop_. Co-own the handler with the client so that it outlives the
  // teardown callback, which runs after this test body returns.
  auto unbound_handler = std::make_shared<EventHandler>();
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> unbound_client(
      std::move(endpoints.client), client_loop_.dispatcher(), unbound_handler.get(),
      fidl::ShareUntilTeardown(unbound_handler));

  ep_->TriggerUnbound(std::move(endpoints.server));

  while (unbound_handler->request_count_.load() < 71) {
    ASSERT_OK(sync_completion_wait(&unbound_handler->received_on_completion_, zx::sec(60).get()));
    sync_completion_reset(&unbound_handler->received_on_completion_);
  }

  EXPECT_EQ(unbound_handler->request_count_.load(), 71);
  EXPECT_EQ(unbound_handler->completion_count_.load(), 2);
}

TEST_F(UsbEndpointServerTest, RequestCompleteBanjoTest) {
  constexpr size_t kBaseReqSize = sizeof(usb_request_t);
  constexpr size_t kFirstLayerReqSize = usb::Request<void>::RequestSize(kBaseReqSize);

  bool called = false;
  auto callback = [](void* ctx, usb_request_t* request) {
    *static_cast<bool*>(ctx) = true;
    // We take ownership.
    usb::Request<void> unused(request, kBaseReqSize);
  };
  usb_request_complete_callback_t complete_cb = {
      .callback = callback,
      .ctx = &called,
  };

  std::optional<usb::Request<void>> request;
  ASSERT_EQ(usb::Request<void>::Alloc(&request, 0, 0, kFirstLayerReqSize), ZX_OK);

  ep_->RequestComplete(ZX_OK, 0,
                       usb::BorrowedRequest<void>(request->take(), complete_cb, kBaseReqSize));
  EXPECT_TRUE(called);
}

TEST_F(UsbEndpointServerTest, ConcurrentRequestCompleteAndUnbind) {
  std::atomic<bool> stop{false};
  std::thread complete_thread([&]() {
    while (!stop.load()) {
      ep_->RequestComplete(ZX_OK, 0,
                           usb::FidlRequest(std::move(
                               fuchsia_hardware_usb_request::Request().defer_completion(false))));
      zx::nanosleep(zx::deadline_after(zx::usec(10)));
    }
  });

  // Let it run for a bit
  zx::nanosleep(zx::deadline_after(zx::msec(10)));

  // Trigger unbind
  {
    auto unused = std::move(client_);
  }

  sync_completion_wait(&ep_->unbound_, zx::time::infinite().get());

  stop.store(true);
  complete_thread.join();
}

TEST_F(UsbEndpointServerTest, GetIterUnsupportedScatterGatherTest) {
  const size_t page_size = zx_system_get_page_size();
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto unsupported_ep = std::make_unique<FakeEndpoint>(fake_bti_, 1, std::move(endpoints.server),
                                                       usb::ScatterGatherSupport::kUnsupported);
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client{std::move(endpoints.client),
                                                                     client_loop_.dispatcher()};

  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size * 2)));
  sync_completion_t wait;
  client->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  // Single-page request should succeed
  auto req_single = fuchsia_hardware_usb_request::Request();
  req_single.data().emplace().emplace_back().vmo_id(8).offset(0).size(page_size);
  auto req_single_var = usb::RequestVariant(usb::FidlRequest(std::move(req_single)));
  auto iters_single = unsupported_ep->get_iter(req_single_var, page_size);
  ASSERT_TRUE(iters_single.is_ok());

  // Multi-page request should return ZX_ERR_NOT_SUPPORTED
  auto req_multi = fuchsia_hardware_usb_request::Request();
  req_multi.data().emplace().emplace_back().vmo_id(8).offset(0).size(page_size * 2);
  auto req_multi_var = usb::RequestVariant(usb::FidlRequest(std::move(req_multi)));
  auto iters_multi = unsupported_ep->get_iter(req_multi_var, page_size);
  ASSERT_TRUE(iters_multi.is_error());
  EXPECT_EQ(iters_multi.status_value(), ZX_ERR_NOT_SUPPORTED);

  // Multi-buffer request should return ZX_ERR_NOT_SUPPORTED
  auto req_multi_buf = fuchsia_hardware_usb_request::Request();
  req_multi_buf.data().emplace().emplace_back().vmo_id(8).offset(0).size(page_size);
  req_multi_buf.data()->emplace_back().vmo_id(8).offset(page_size).size(page_size);
  auto req_multi_buf_var = usb::RequestVariant(usb::FidlRequest(std::move(req_multi_buf)));
  auto iters_multi_buf = unsupported_ep->get_iter(req_multi_buf_var, page_size);
  ASSERT_TRUE(iters_multi_buf.is_error());
  EXPECT_EQ(iters_multi_buf.status_value(), ZX_ERR_NOT_SUPPORTED);

  // Supported endpoint should succeed with multi-page requests
  auto endpoints_supp = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto supported_ep = std::make_unique<FakeEndpoint>(fake_bti_, 1, std::move(endpoints_supp.server),
                                                     usb::ScatterGatherSupport::kSupported);
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client_supp{
      std::move(endpoints_supp.client), client_loop_.dispatcher()};
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info_supp;
  vmo_info_supp.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size * 2)));
  sync_completion_t wait_supp;
  client_supp->RegisterVmos({std::move(vmo_info_supp)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait_supp);
      });
  sync_completion_wait(&wait_supp, zx::time::infinite().get());

  auto req_supp_multi = fuchsia_hardware_usb_request::Request();
  req_supp_multi.data().emplace().emplace_back().vmo_id(8).offset(0).size(page_size * 2);
  auto req_supp_var = usb::RequestVariant(usb::FidlRequest(std::move(req_supp_multi)));
  auto iters_supp = supported_ep->get_iter(req_supp_var, page_size);
  ASSERT_TRUE(iters_supp.is_ok());
  EXPECT_EQ(iters_supp->size(), 1);

  // Supported endpoint should also succeed with multi-buffer requests
  auto req_supp_multi_buf = fuchsia_hardware_usb_request::Request();
  req_supp_multi_buf.data().emplace().emplace_back().vmo_id(8).offset(0).size(page_size);
  req_supp_multi_buf.data()->emplace_back().vmo_id(8).offset(page_size).size(page_size);
  auto req_supp_multi_buf_var =
      usb::RequestVariant(usb::FidlRequest(std::move(req_supp_multi_buf)));
  auto iters_supp_multi_buf = supported_ep->get_iter(req_supp_multi_buf_var, page_size);
  ASSERT_TRUE(iters_supp_multi_buf.is_ok());
  EXPECT_EQ(iters_supp_multi_buf->size(), 2);

  // Zero-length request on unsupported endpoint should succeed
  auto req_zero = fuchsia_hardware_usb_request::Request();
  auto req_zero_var = usb::RequestVariant(usb::FidlRequest(std::move(req_zero)));
  auto iters_zero = unsupported_ep->get_iter(req_zero_var, page_size);
  ASSERT_TRUE(iters_zero.is_ok());
  EXPECT_EQ(iters_zero->size(), 0);
}

TEST_F(UsbEndpointServerTest, UnregisterVmoWhileRequestInFlightDefersUnpinTest) {
  const size_t page_size = zx_system_get_page_size();
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  VerifyRegisteredVmos(1);

  frequest::Request req;
  req.defer_completion(false);
  req.data().emplace().emplace_back().vmo_id(8).offset(0).size(64);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(req)));
  auto iters = ep_->get_iter(req_var, page_size);
  ASSERT_TRUE(iters.is_ok());

  // Unregister VMO while req_var is still holding the shared_context from get_iter().
  sync_completion_reset(&wait);
  client_->UnregisterVmos({{8}}).Then(
      [&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::UnregisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        EXPECT_TRUE(result->failed_vmo_ids().empty());
        EXPECT_TRUE(result->errors().empty());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  // The VMO is removed from the server's map, but its PMT remains pinned in BTI while req_var is
  // in flight.
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  VerifyRegisteredVmos(1);

  // Completing the request invokes take_request() -> Unpin(), releasing the shared_context and
  // unpinning the PMT.
  ep_->RequestComplete(ZX_OK, 64, std::move(req_var));
  VerifyRegisteredVmos(0);
  sync_completion_wait(&event_handler_.received_on_completion_, zx::time::infinite().get());
}

TEST_F(UsbEndpointServerTest, UnbindWhileRequestInFlightDefersUnpinTest) {
  const size_t page_size = zx_system_get_page_size();
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(8).size(page_size)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  VerifyRegisteredVmos(1);

  frequest::Request req;
  req.defer_completion(false);
  req.data().emplace().emplace_back().vmo_id(8).offset(0).size(64);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(req)));
  auto iters = ep_->get_iter(req_var, page_size);
  ASSERT_TRUE(iters.is_ok());

  // Trigger unbind while req_var is still holding the shared_context from get_iter().
  {
    auto unused = std::move(client_);
  }
  sync_completion_wait(&ep_->unbound_, zx::time::infinite().get());

  // OnUnbound clears the server's registered VMO map, but the VMO's PMT remains pinned in BTI
  // while req_var is in flight.
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  VerifyRegisteredVmos(1);

  // Completing the request invokes take_request() -> Unpin(), releasing the shared_context and
  // unpinning the PMT.
  ep_->RequestComplete(ZX_OK, 64, std::move(req_var));
  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, GetMappedRegisteredVmoAndCacheFlushTest) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(12).size(zx_system_get_page_size())));

  sync_completion_t wait;
  zx::vmo client_vmo;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        ASSERT_EQ(result->vmos().size(), 1u);
        client_vmo = std::move(result->vmos().at(0).vmo().value());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  uint8_t pattern[] = {0x11, 0x22, 0x33, 0x44};
  ASSERT_OK(client_vmo.write(pattern, 0, sizeof(pattern)));

  usb::FidlRequest req;
  req.add_vmo_id(12, 1024, 0);

  usb::RequestVariant req_var(std::move(req));
  ASSERT_OK(ep_->get_iter(req_var, zx_system_get_page_size()));

  auto& fidl_req = std::get<usb::FidlRequest>(req_var);
  ASSERT_OK(fidl_req.CacheFlushInvalidate(
      [this](fuchsia_hardware_usb_request::VmoId vmo_id) { return ep_->GetMapped(vmo_id); }));

  uint8_t buf[4] = {};
  auto copy_res = fidl_req.CachedCopyFrom(
      0, buf, sizeof(buf),
      [this](fuchsia_hardware_usb_request::VmoId vmo_id) { return ep_->GetMapped(vmo_id); });
  ASSERT_OK(copy_res);
  ASSERT_EQ(copy_res.value().size(), 1u);
  ASSERT_EQ(copy_res.value()[0], 4u);
  EXPECT_EQ(buf[0], 0x11);
  EXPECT_EQ(buf[1], 0x22);
  EXPECT_EQ(buf[2], 0x33);
  EXPECT_EQ(buf[3], 0x44);
}

TEST_F(UsbEndpointServerTest, GetMappedSucceedsForInFlightRequestAfterUnregisterVmosTest) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(12).size(zx_system_get_page_size())));

  sync_completion_t wait;
  zx::vmo client_vmo;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        ASSERT_EQ(result->vmos().size(), 1u);
        client_vmo = std::move(result->vmos().at(0).vmo().value());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  uint8_t pattern[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(client_vmo.write(pattern, 0, sizeof(pattern)));

  usb::FidlRequest req;
  req.add_vmo_id(12, 1024, 0);

  usb::RequestVariant req_var(std::move(req));
  ASSERT_OK(ep_->get_iter(req_var, zx_system_get_page_size()));

  // Unregister while in-flight
  sync_completion_t unreg_wait;
  client_->UnregisterVmos({{12}}).Then(
      [&](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::UnregisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        sync_completion_signal(&unreg_wait);
      });
  sync_completion_wait(&unreg_wait, zx::time::infinite().get());

  // Still readable!
  auto& fidl_req = std::get<usb::FidlRequest>(req_var);
  ASSERT_OK(fidl_req.CacheFlushInvalidate(
      [this](fuchsia_hardware_usb_request::VmoId vmo_id) { return ep_->GetMapped(vmo_id); }));

  uint8_t buf[4] = {};
  auto copy_res = fidl_req.CachedCopyFrom(
      0, buf, sizeof(buf),
      [this](fuchsia_hardware_usb_request::VmoId vmo_id) { return ep_->GetMapped(vmo_id); });
  ASSERT_OK(copy_res);
  ASSERT_EQ(copy_res.value().size(), 1u);
  ASSERT_EQ(copy_res.value()[0], 4u);
  EXPECT_EQ(buf[0], 0xAA);
  EXPECT_EQ(buf[1], 0xBB);
  EXPECT_EQ(buf[2], 0xCC);
  EXPECT_EQ(buf[3], 0xDD);

  // Complete the request to drop the shared_context
  ep_->RequestComplete(ZX_OK, 1024, std::move(req_var));
  EXPECT_STATUS(ep_->GetMapped(12).status_value(), ZX_ERR_NOT_FOUND);
}

TEST_F(UsbEndpointServerTest, GetMappedSucceedsForInFlightRequestAfterClientUnbindTest) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(12).size(zx_system_get_page_size())));

  sync_completion_t wait;
  zx::vmo client_vmo;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        ASSERT_EQ(result->vmos().size(), 1u);
        client_vmo = std::move(result->vmos().at(0).vmo().value());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());

  uint8_t pattern[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(client_vmo.write(pattern, 0, sizeof(pattern)));

  usb::FidlRequest req;
  req.add_vmo_id(12, 1024, 0);

  usb::RequestVariant req_var(std::move(req));
  ASSERT_OK(ep_->get_iter(req_var, zx_system_get_page_size()));

  // Unbind while in-flight
  client_ = {};
  sync_completion_wait(&ep_->unbound_, zx::time::infinite().get());

  // Still readable!
  auto& fidl_req = std::get<usb::FidlRequest>(req_var);
  ASSERT_OK(fidl_req.CacheFlushInvalidate(
      [this](fuchsia_hardware_usb_request::VmoId vmo_id) { return ep_->GetMapped(vmo_id); }));

  uint8_t buf[4] = {};
  auto copy_res = fidl_req.CachedCopyFrom(
      0, buf, sizeof(buf),
      [this](fuchsia_hardware_usb_request::VmoId vmo_id) { return ep_->GetMapped(vmo_id); });
  ASSERT_OK(copy_res);
  ASSERT_EQ(copy_res.value().size(), 1u);
  ASSERT_EQ(copy_res.value()[0], 4u);
  EXPECT_EQ(buf[0], 0xAA);
  EXPECT_EQ(buf[1], 0xBB);
  EXPECT_EQ(buf[2], 0xCC);
  EXPECT_EQ(buf[3], 0xDD);

  // Complete the request to drop the shared_context
  ep_->RequestComplete(ZX_OK, 1024, std::move(req_var));
  EXPECT_STATUS(ep_->GetMapped(12).status_value(), ZX_ERR_NOT_FOUND);
}

TEST_F(UsbEndpointServerTest, BindingProxyForwardsActiveRequests) {
  auto invoke_and_expect_not_supported = [](auto make_call) {
    auto done = std::make_shared<sync_completion_t>();
    make_call().Then([done](const auto& res) {
      EXPECT_TRUE(res.is_error());
      if (res.is_error()) {
        EXPECT_TRUE(res.error_value().is_domain_error());
        if (res.error_value().is_domain_error()) {
          EXPECT_STATUS(res.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);
        }
      }
      sync_completion_signal(done.get());
    });
    ASSERT_OK(sync_completion_wait(done.get(), zx::sec(30).get()));
  };

  ASSERT_NO_FATAL_FAILURE(invoke_and_expect_not_supported([&] { return client_->GetInfo(); }));
  EXPECT_EQ(ep_->get_info_count(), 1u);

  ASSERT_NO_FATAL_FAILURE(
      invoke_and_expect_not_supported([&] { return client_->GetAlignmentInfo(); }));
  EXPECT_EQ(ep_->get_alignment_info_count(), 1u);

  ASSERT_TRUE(client_->QueueRequests({}).is_ok());
  ASSERT_NO_FATAL_FAILURE(invoke_and_expect_not_supported([&] { return client_->CancelAll(); }));
  EXPECT_EQ(ep_->queue_requests_count(), 1u);
  EXPECT_EQ(ep_->cancel_all_count(), 1u);
}

TEST_F(UsbEndpointServerTest, OnUnboundDropsDelayedCompletionAndRetiresBindingBeforeCallback) {
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client_, {5}));
  usb::FidlRequest req;
  req->defer_completion(false);
  req.add_vmo_id(5, 64, 0);
  usb::RequestVariant req_var(std::move(req));
  ASSERT_OK(ep_->get_iter(req_var, zx_system_get_page_size()));

  // Unbind client_, then deliver a delayed RequestComplete() for its in-flight request before
  // reconnecting a new client via Connect(); the stale completion must be dropped rather than
  // buffered and delivered to client2.
  client_ = {};
  ASSERT_OK(sync_completion_wait(&ep_->unbound_, zx::sec(30).get()));
  sync_completion_reset(&ep_->unbound_);

  ep_->RequestComplete(ZX_OK, 5, std::move(req_var));
  VerifyRegisteredVmos(0);

  auto ep2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(ep_->TriggerConnectDirect(std::move(ep2.server)));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(ep2.client));
  ep_->RequestComplete(ZX_OK, 99,
                       SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/false));
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(client2, 99u));

  // Buffer a deferred completion while client2 is bound with SkipBaseOnUnbound(true), then unbind
  // client2 and send a delayed in-flight RequestComplete() afterwards; BindServerLocked must retire
  // binding_ref_/active_proxy_ beforehand so delayed completions are dropped, and Connect() for
  // client3 must clear stale deferred completions and quarantine idle VMOs left behind by skipping
  // base OnUnbound() until UnpinDeferredVmos() runs.
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client2, {6}));
  VerifyRegisteredVmos(1);
  // After normal OnUnbound() + Connect(), binding_generation_ advanced past initial_generation_ so
  // untagged off-RPC orphan requests cannot be adopted onto client2.
  ASSERT_NO_FATAL_FAILURE(ExpectOffRpcOrphanRejected(ep_.get(), 6, 44));
  ep_->RequestComplete(ZX_OK, 33, SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/true));

  usb::RequestVariant req2_var(
      SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/false, 6, 64));
  ASSERT_OK(ep_->get_iter(req2_var, zx_system_get_page_size()));
  const uint64_t req2_gen = std::get<usb::FidlRequest>(req2_var).origin_generation();
  ASSERT_NE(req2_gen, 0u);

  usb::RequestVariant post_reconnect_var(
      SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/false));
  ASSERT_OK(ep_->get_iter(post_reconnect_var, zx_system_get_page_size()));
  EXPECT_EQ(std::get<usb::FidlRequest>(post_reconnect_var).origin_generation(), req2_gen);

  ep_->SetSkipBaseOnUnbound(true);
  client2 = {};
  ASSERT_OK(sync_completion_wait(&ep_->unbound_, ZX_TIME_INFINITE));
  sync_completion_reset(&ep_->unbound_);
  VerifyRegisteredVmos(1);

  ep_->RequestComplete(ZX_OK, 42, std::move(req2_var));
  // VMO 6 remains pinned until ep3 Connect() quarantines registered_vmos_ into deferred_unpin_vmos_
  // and UnpinDeferredVmos() runs (since SkipBaseOnUnbound skipped EndpointServer::OnUnbound()).
  VerifyRegisteredVmos(1);

  // An untagged request arriving while unbound after OnUnbound() must return ZX_ERR_CANCELED
  // from get_iter() and be dropped by RequestComplete() (releasing wake_lease) rather than falling
  // back to VMO lookup or buffering into completions_.
  usb::FidlRequest unbound_untagged;
  unbound_untagged.add_vmo_id(6, 64, 0);
  usb::RequestVariant unbound_var(std::move(unbound_untagged));
  EXPECT_STATUS(ep_->get_iter(unbound_var, zx_system_get_page_size()), ZX_ERR_CANCELED);

  zx::eventpair wake_local, wake_remote;
  ASSERT_OK(zx::eventpair::create(0, &wake_local, &wake_remote));
  ep_->RequestComplete(
      ZX_OK, 99,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(false))),
      std::move(wake_local));
  zx_signals_t wake_observed = 0;
  ASSERT_OK(
      wake_remote.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &wake_observed));
  EXPECT_NE(wake_observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);

  ep_->SetSkipBaseOnUnbound(false);
  auto ep3 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(ep_->TriggerConnectDirect(std::move(ep3.server)));
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(1);
  ep_->UnpinDeferredVmos();
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(0);
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client3(std::move(ep3.client));
  // Delayed completion from superseded client2 arriving AFTER client3 connected (so binding_ref_
  // is present again) must still be dropped because RetireActiveBindingLocked() invalidated
  // active_proxy_ before invoking subclass OnUnbound().
  ep_->RequestComplete(ZX_OK, 88, std::move(post_reconnect_var));
  ep_->RequestComplete(ZX_OK, 77,
                       SendAndPopRequest(client3, ep_.get(), /*defer_completion=*/false));
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(client3, 77u));

  client3 = {};
  ASSERT_OK(sync_completion_wait(&ep_->unbound_, zx::sec(30).get()));
  VerifyRegisteredVmos(0);
}

class TaggedEndpoint final : public usb::EndpointServer {
 public:
  explicit TaggedEndpoint(const zx::bti& bti)
      : usb::EndpointServer(bti, 0, usb::ScatterGatherSupport::kSupported) {}

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server) {
    Connect(dispatcher, std::move(server));
  }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    queued_requests_.Push(request.req());
  }
  usb::FidlRequest PopQueuedRequest() { return queued_requests_.Pop(); }
  void CancelAll(CancelAllCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

 private:
  QueuedRequestBuffer queued_requests_;
};

TEST_F(UsbEndpointServerTest, SubclassOnUnboundTryConnectPreservesNewBinding) {
  class ReconnectOnUnboundEndpoint final : public FakeEndpoint {
   public:
    ReconnectOnUnboundEndpoint(const zx::bti& bti,
                               fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> initial,
                               fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> next)
        : FakeEndpoint(bti, 0, {}), next_server_(std::move(next)) {
      TriggerConnectDirect(std::move(initial));
    }

    ~ReconnectOnUnboundEndpoint() override { Shutdown(); }

   protected:
    void OnUnbound(fidl::UnbindInfo info,
                   fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) override {
      if (next_server_.is_valid()) {
        EXPECT_OK(TryConnect(dispatcher(), std::move(next_server_)));
      }
      FakeEndpoint::OnUnbound(info, std::move(server_end));
    }

   private:
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> next_server_;
  };

  ep_.reset();
  client_ = {};

  auto endpoints1 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto endpoints2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto ep = std::make_unique<ReconnectOnUnboundEndpoint>(fake_bti_, std::move(endpoints1.server),
                                                         std::move(endpoints2.server));

  endpoints1.client.reset();
  ASSERT_OK(sync_completion_wait(&ep->unbound_, ZX_TIME_INFINITE));
  sync_completion_reset(&ep->unbound_);
  EXPECT_TRUE(ep->IsBound());

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(endpoints2.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client2, {7}));
  VerifyRegisteredVmos(1);

  ep->RequestComplete(ZX_OK, 88, SendAndPopRequest(client2, ep.get(), /*defer_completion=*/false));
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(client2, 88u));

  client2 = {};
  ASSERT_OK(sync_completion_wait(&ep->unbound_, ZX_TIME_INFINITE));
  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, SubclassOnUnboundCanDestroyServerSafely) {
  class SelfDestructEndpoint final : public usb::EndpointServer {
   public:
    SelfDestructEndpoint(const zx::bti& bti, std::unique_ptr<SelfDestructEndpoint>* owner,
                         sync_completion_t* destroyed)
        : usb::EndpointServer(bti, 0, usb::ScatterGatherSupport::kSupported),
          owner_(owner),
          destroyed_(destroyed) {}

    void Bind(async_dispatcher_t* dispatcher,
              fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server) {
      Connect(dispatcher, std::move(server));
    }

    void DisconnectAndRebind(async_dispatcher_t* dispatcher,
                             fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server,
                             zx_status_t epitaph) {
      Disconnect(epitaph);
      ASSERT_OK(TryConnect(dispatcher, std::move(server)));
    }

    void GetInfo(GetInfoCompleter::Sync& completer) override {
      completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
    }
    void QueueRequests(QueueRequestsRequest& request,
                       QueueRequestsCompleter::Sync& completer) override {}
    void CancelAll(CancelAllCompleter::Sync& completer) override {
      completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
    }

   private:
    void OnUnbound(fidl::UnbindInfo info,
                   fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) override {
      usb::EndpointServer::OnUnbound(info, std::move(server_end));
      sync_completion_t* destroyed = destroyed_;
      owner_->reset();
      sync_completion_signal(destroyed);
    }

    std::unique_ptr<SelfDestructEndpoint>* owner_;
    sync_completion_t* destroyed_;
  };

  struct DeferPostTaskDispatcher final : public async::DispatcherStub {
    explicit DeferPostTaskDispatcher(async_dispatcher_t* inner_disp) : inner(inner_disp) {}

    zx::time Now() override { return zx::time(async_now(inner)); }
    zx_status_t BeginWait(async_wait_t* wait) override { return async_begin_wait(inner, wait); }
    zx_status_t CancelWait(async_wait_t* wait) override { return async_cancel_wait(inner, wait); }
    zx_status_t PostTask(async_task_t* task) override {
      if (hold_tasks.load(std::memory_order_acquire)) {
        std::lock_guard<std::mutex> lock(mu);
        held_tasks.push_back(task);
        sync_completion_signal(&task_held);
        return ZX_OK;
      }
      return async_post_task(inner, task);
    }
    zx_status_t CancelTask(async_task_t* task) override { return async_cancel_task(inner, task); }

    size_t held_count() {
      std::lock_guard<std::mutex> lock(mu);
      return held_tasks.size();
    }

    void FlushHeldTasks() {
      std::vector<async_task_t*> tasks;
      {
        std::lock_guard<std::mutex> lock(mu);
        tasks.swap(held_tasks);
      }
      for (async_task_t* task : tasks) {
        EXPECT_OK(async_post_task(inner, task));
      }
    }

    async_dispatcher_t* inner;
    std::atomic<bool> hold_tasks{false};
    std::mutex mu;
    std::vector<async_task_t*> held_tasks __TA_GUARDED(mu);
    sync_completion_t task_held;
  };

  async::Loop external_loop(&kAsyncLoopConfigNeverAttachToThread);
  external_loop.StartThread("self-destruct-ep-loop");
  DeferPostTaskDispatcher deferred_dispatcher(external_loop.dispatcher());
  std::unique_ptr<SelfDestructEndpoint> self_ep;

  auto endpoints_a = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto endpoints_b = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  sync_completion_t destroyed;
  self_ep = std::make_unique<SelfDestructEndpoint>(fake_bti_, &self_ep, &destroyed);
  self_ep->Bind(&deferred_dispatcher, std::move(endpoints_a.server));

  // Intercept and defer a's Close() teardown PostTask during Disconnect() so a's teardown
  // executes deterministically AFTER b closes and OnUnbound() destroys self_ep. Declare
  // finish_loop after replaced/destroyed/self_ep so external_loop.Shutdown() joins before they
  // go out of scope even on early return.
  sync_completion_t rebound;
  auto finish_loop = fit::defer([&] { external_loop.Shutdown(); });
  ASSERT_OK(async::PostTask(external_loop.dispatcher(), [&] {
    deferred_dispatcher.hold_tasks.store(true, std::memory_order_release);
    self_ep->DisconnectAndRebind(&deferred_dispatcher, std::move(endpoints_b.server),
                                 ZX_ERR_CANCELED);
    deferred_dispatcher.hold_tasks.store(false, std::memory_order_release);
    sync_completion_signal(&rebound);
  }));
  ASSERT_OK(sync_completion_wait(&rebound, ZX_TIME_INFINITE));
  ASSERT_OK(sync_completion_wait(&deferred_dispatcher.task_held, ZX_TIME_INFINITE));
  EXPECT_GE(deferred_dispatcher.held_count(), 1u);

  endpoints_b.client.reset();
  ASSERT_OK(sync_completion_wait(&destroyed, zx::sec(30).get()));

  // Dispatch a's held teardown task after ~SelfDestructEndpoint(); must be a safe no-op.
  deferred_dispatcher.FlushHeldTasks();
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher(external_loop.dispatcher()));
}

TEST_F(UsbEndpointServerTest, DestroyServerWhileBoundInvalidatesActiveProxy) {
  async::Loop server_loop(&kAsyncLoopConfigNeverAttachToThread);
  server_loop.StartThread("active-destroy-ep-loop");
  std::unique_ptr<TaggedEndpoint> active_ep = std::make_unique<TaggedEndpoint>(fake_bti_);
  sync_completion_t destroyed;
  auto finish_loop = fit::defer([&] { server_loop.Shutdown(); });

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  active_ep->Bind(server_loop.dispatcher(), std::move(endpoints.server));

  // Verify get_iter() stamps a non-zero generation on an untagged request for the initial binding.
  usb::FidlRequest tagged_req;
  usb::RequestVariant tagged_var(std::move(tagged_req));
  ASSERT_OK(active_ep->get_iter(tagged_var, zx_system_get_page_size()));
  EXPECT_NE(std::get<usb::FidlRequest>(tagged_var).origin_generation(), 0u);

  // Destroy active_ep on server_loop while its binding is still open; ~EndpointServer() must
  // invalidate active_proxy_ and unbind binding_ref_ without UAF on subsequent teardown/FIDL work.
  ASSERT_OK(async::PostTask(server_loop.dispatcher(), [&] {
    active_ep.reset();
    sync_completion_signal(&destroyed);
  }));
  ASSERT_OK(sync_completion_wait(&destroyed, ZX_TIME_INFINITE));
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher(server_loop.dispatcher()));

  zx_signals_t observed = 0;
  ASSERT_OK(
      endpoints.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_NE(observed & ZX_CHANNEL_PEER_CLOSED, 0u);
}

TEST_F(UsbEndpointServerTest, NeverBoundServerRejectsGetIterAndRequestComplete) {
  auto never_bound = std::make_unique<TaggedEndpoint>(fake_bti_);
  usb::FidlRequest req;
  req->defer_completion(false);
  req.add_vmo_id(10, 64, 0);
  ASSERT_NO_FATAL_FAILURE(ExpectRequestRejectedAndUnadopted(never_bound.get(), std::move(req), 42));
}

TEST_F(UsbEndpointServerTest, DeferredGetIterRejectedAfterDisconnectAndReconnect) {
  async::Loop server_loop(&kAsyncLoopConfigNeverAttachToThread);
  server_loop.StartThread("tagged-disconnect-ep-loop");
  auto tagged_ep = std::make_unique<TaggedEndpoint>(fake_bti_);
  sync_completion_t reconnected;
  zx_status_t reconnect_status = ZX_ERR_INTERNAL;
  auto finish_loop = fit::defer([&] {
    server_loop.Shutdown();
    tagged_ep.reset();
  });

  auto ep_a = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto ep_b = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  tagged_ep->Bind(server_loop.dispatcher(), std::move(ep_a.server));

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client_a(std::move(ep_a.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client_a, {10}));

  usb::FidlRequest deferred_req =
      SendAndPopRequest(client_a, tagged_ep.get(), /*defer_completion=*/false, 10, 64);
  const uint64_t gen_a = deferred_req.origin_generation();
  ASSERT_NE(gen_a, 0u);

  // Disconnect binding A and reconnect binding B via TryConnect() on the dispatcher thread, then
  // register colliding vmo_id 10 on binding B.
  ASSERT_OK(
      async::PostTask(server_loop.dispatcher(), [&, server_b = std::move(ep_b.server)]() mutable {
        tagged_ep->Disconnect(ZX_ERR_CANCELED);
        reconnect_status = tagged_ep->TryConnect(server_loop.dispatcher(), std::move(server_b));
        sync_completion_signal(&reconnected);
      }));
  ASSERT_OK(sync_completion_wait(&reconnected, ZX_TIME_INFINITE));
  ASSERT_OK(reconnect_status);

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client_b(std::move(ep_b.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client_b, {10}));

  // Deferred get_iter() must reject the disconnected tagged request with ZX_ERR_CANCELED rather
  // than overwriting origin_generation_ or resolving client B's colliding VMO 10.
  usb::RequestVariant deferred_var(std::move(deferred_req));
  EXPECT_STATUS(tagged_ep->get_iter(deferred_var, zx_system_get_page_size()), ZX_ERR_CANCELED);
  EXPECT_EQ(std::get<usb::FidlRequest>(deferred_var).origin_generation(), gen_a);

  // Completing the rejected request must not deliver a completion to client B.
  tagged_ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(deferred_var));
  tagged_ep->RequestComplete(
      ZX_OK, 91, SendAndPopRequest(client_b, tagged_ep.get(), /*defer_completion=*/false));
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(client_b, 91u));
}

TEST_F(UsbEndpointServerTest, FidlRequestSharedVmoContextFallbackAndTakeRequestClearsState) {
  std::vector<uint8_t> buf_a(32, 0x11);
  std::vector<uint8_t> buf_b(64, 0x22);
  std::vector<uint8_t> fallback_buf(64, 0x33);

  auto shared_a = std::make_shared<int>(1);
  auto shared_b = std::make_shared<int>(2);

  usb::FidlRequest req;
  req->defer_completion(false);
  req.add_vmo_id(1, 64, 0);
  req.add_vmo_id(2, 64, 0);
  req.set_origin_generation(7);
  // Pre-seed vmo_id 1 with a non-zero mapping, then overwrite with addr == 0 to verify stale
  // entries are erased so ResolveMapped() falls back to get_mapped.
  req.add_shared_vmo_context(
      1, shared_a, usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_a.data()), buf_a.size()});
  req.add_shared_vmo_context(1, shared_a, usb::MappedVmo{0, 64});
  // Duplicate vmo_id update replaces the previous cached mapping.
  req.add_shared_vmo_context(
      2, shared_a, usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_a.data()), buf_a.size()});
  req.add_shared_vmo_context(
      2, shared_b, usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_b.data()), buf_b.size()});

  size_t fallback_lookups = 0;
  auto get_mapped = [&](frequest::VmoId vmo_id) -> zx::result<usb::MappedVmo> {
    ++fallback_lookups;
    if (vmo_id == 1u) {
      return zx::ok(
          usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(fallback_buf.data()), fallback_buf.size()});
    }
    if (vmo_id == 2u) {
      return zx::ok(usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_a.data()), buf_a.size()});
    }
    return zx::error(ZX_ERR_NOT_FOUND);
  };

  // capacity(), CacheFlush(), and reset_buffers() must resolve vmo_id 2 via shared_mapped_vmos_
  // (buf_b, 64 bytes) without calling get_mapped (which returns smaller buf_a, 32 bytes).
  EXPECT_EQ(req.capacity(get_mapped), 128u);
  EXPECT_EQ(fallback_lookups, 1u);

  ASSERT_OK(req.CacheFlush(get_mapped, 96, 32));
  EXPECT_EQ(fallback_lookups, 1u);

  req.reset_buffers(get_mapped);
  ASSERT_TRUE(req->data().has_value());
  ASSERT_EQ(req->data()->size(), 2u);
  EXPECT_EQ((*req->data())[0].size().value(), 64u);
  EXPECT_EQ((*req->data())[1].size().value(), 64u);
  EXPECT_EQ(fallback_lookups, 2u);

  uint8_t out[128] = {};
  auto copied = req.CopyFrom(0, out, sizeof(out), get_mapped);
  ASSERT_EQ(copied.size(), 2u);
  EXPECT_EQ(copied[0], 64u);
  EXPECT_EQ(copied[1], 64u);
  EXPECT_EQ(out[0], 0x33);
  EXPECT_EQ(out[64], 0x22);
  EXPECT_EQ(fallback_lookups, 3u);

  // take_request() must release shared contexts, clear shared_mapped_vmos_, and reset
  // origin_generation_.
  auto taken = req.take_request();
  EXPECT_EQ(shared_a.use_count(), 1);
  EXPECT_EQ(shared_b.use_count(), 1);
  EXPECT_EQ(req.origin_generation(), 0u);

  *req.operator->() = std::move(taken);
  auto copied_after_take = req.CopyFrom(0, out, sizeof(out), get_mapped);
  ASSERT_EQ(copied_after_take.size(), 2u);
  EXPECT_EQ(copied_after_take[0], 64u);
  EXPECT_EQ(copied_after_take[1], 32u);
  EXPECT_EQ(out[0], 0x33);
  EXPECT_EQ(out[64], 0x11);
  EXPECT_EQ(fallback_lookups, 5u);
}

TEST_F(UsbEndpointServerTest, ProvenanceEnforcedAcrossBindingLifecycleAndDisconnect) {
  class HookFakeEndpoint final : public FakeEndpoint {
   public:
    HookFakeEndpoint(const zx::bti& bti, uint8_t ep_addr,
                     fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server)
        : FakeEndpoint(bti, ep_addr, {}) {
      TriggerConnectDirect(std::move(server));
    }

    ~HookFakeEndpoint() override { Shutdown(); }

    void QueueRequests(QueueRequestsRequest& request,
                       QueueRequestsCompleter::Sync& completer) override {
      fit::function<void()> hook;
      {
        std::lock_guard<std::mutex> lock(hook_lock_);
        hook = std::move(queue_hook_);
      }
      if (hook) {
        hook();
      }
      FakeEndpoint::QueueRequests(request, completer);
    }

    void SetQueueHook(fit::function<void()> hook) {
      std::lock_guard<std::mutex> lock(hook_lock_);
      queue_hook_ = std::move(hook);
    }

   private:
    std::mutex hook_lock_;
    fit::function<void()> queue_hook_;
  };

  ep_.reset();
  client_ = {};

  auto ep_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto ep = std::make_unique<HookFakeEndpoint>(fake_bti_, 0, std::move(ep_ends.server));
  auto eh1 = std::make_shared<EventHandler>();
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client1(
      std::move(ep_ends.client), client_loop_.dispatcher(), eh1.get(),
      fidl::ShareUntilTeardown(eh1));
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client1, {10}));

  // 1. Newly constructed FidlRequest in QueueRequests() is automatically stamped via ScopedOrigin.
  usb::FidlRequest deferred_a =
      SendAndPopRequest(client1, ep.get(), /*defer_completion=*/false, 10, 64);
  const uint64_t gen_a = deferred_a.origin_generation();
  ASSERT_NE(gen_a, 0u);

  auto ep2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(
      ep->TriggerDisconnectAndTryConnect(std::move(ep2.server), ZX_ERR_CANCELED));
  ASSERT_OK(sync_completion_wait(&eh1->fidl_error_, ZX_TIME_INFINITE));

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(ep2.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client2, {10}));

  usb::RequestVariant deferred_a_var(std::move(deferred_a));
  EXPECT_STATUS(ep->get_iter(deferred_a_var, zx_system_get_page_size()), ZX_ERR_CANCELED);
  EXPECT_EQ(std::get<usb::FidlRequest>(deferred_a_var).origin_generation(), gen_a);
  ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(deferred_a_var));

  // 2. Once binding_generation_ advances past 1, untagged off-RPC requests cannot be resolved by
  // get_iter() or completed onto the active replacement binding.
  ASSERT_NO_FATAL_FAILURE(ExpectOffRpcOrphanRejected(ep.get(), 10, 55));

  // 3. A previously tagged request from client1 cannot be resolved or adopted even synchronously
  // inside client2's QueueRequests().
  struct StaleHookState {
    sync_completion_t done;
    std::atomic<zx_status_t> iter_status{ZX_ERR_INTERNAL};
    std::atomic<uint64_t> post_gen{0};
    usb::FidlRequest stale_req;
  };
  auto stale_state = std::make_shared<StaleHookState>();
  stale_state->stale_req->defer_completion(false);
  stale_state->stale_req.add_vmo_id(10, 64, 0);
  stale_state->stale_req.set_origin_generation(gen_a);
  ep->SetQueueHook([ep_ptr = ep.get(), stale_state] {
    usb::RequestVariant stale_var(std::move(stale_state->stale_req));
    stale_state->iter_status.store(
        ep_ptr->get_iter(stale_var, zx_system_get_page_size()).status_value(),
        std::memory_order_release);
    stale_state->post_gen.store(std::get<usb::FidlRequest>(stale_var).origin_generation(),
                                std::memory_order_release);
    ep_ptr->RequestComplete(ZX_ERR_CANCELED, 0, std::move(stale_var));
    sync_completion_signal(&stale_state->done);
  });
  ASSERT_TRUE(client2->QueueRequests(fuchsia_hardware_usb_endpoint::EndpointQueueRequestsRequest{})
                  .is_ok());
  ASSERT_OK(sync_completion_wait(&stale_state->done, ZX_TIME_INFINITE));
  EXPECT_STATUS(stale_state->iter_status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  EXPECT_EQ(stale_state->post_gen.load(std::memory_order_acquire), gen_a);

  // 4. Reusing a pre-allocated untagged FidlRequest directly via get_iter() and RequestComplete()
  // inside client2's QueueRequests() succeeds because IsOriginActiveLocked() recognizes active
  // ScopedOrigin and stamps the replacement generation.
  struct DirectHookState {
    sync_completion_t done;
    std::atomic<zx_status_t> iter_status{ZX_ERR_INTERNAL};
    std::atomic<uint64_t> stamped_gen{0};
    usb::FidlRequest req;
  };
  auto direct_state = std::make_shared<DirectHookState>();
  direct_state->req->defer_completion(false);
  direct_state->req.add_vmo_id(10, 64, 0);
  EXPECT_EQ(direct_state->req.origin_generation(), 0u);
  ep->SetQueueHook([ep_ptr = ep.get(), direct_state] {
    usb::RequestVariant direct_var(std::move(direct_state->req));
    direct_state->iter_status.store(
        ep_ptr->get_iter(direct_var, zx_system_get_page_size()).status_value(),
        std::memory_order_release);
    direct_state->stamped_gen.store(std::get<usb::FidlRequest>(direct_var).origin_generation(),
                                    std::memory_order_release);
    ep_ptr->RequestComplete(ZX_OK, 89, std::move(direct_var));
    sync_completion_signal(&direct_state->done);
  });
  ASSERT_TRUE(client2->QueueRequests(fuchsia_hardware_usb_endpoint::EndpointQueueRequestsRequest{})
                  .is_ok());
  ASSERT_OK(sync_completion_wait(&direct_state->done, ZX_TIME_INFINITE));
  EXPECT_OK(direct_state->iter_status.load(std::memory_order_acquire));
  const uint64_t gen_b = direct_state->stamped_gen.load(std::memory_order_acquire);
  EXPECT_NE(gen_b, 0u);
  EXPECT_NE(gen_b, gen_a);

  SyncCompletionHandler handler2;
  zx_signals_t observed = 0;
  while (handler2.transfer_sizes.size() < 1u) {
    ASSERT_OK(client2.client_end().channel().wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                                      zx::time::infinite(), &observed));
    ASSERT_NE(observed & ZX_CHANNEL_READABLE, 0u);
    ASSERT_TRUE(client2.HandleOneEvent(handler2).ok());
  }
  ASSERT_EQ(handler2.transfer_sizes.size(), 1u);
  EXPECT_EQ(handler2.transfer_sizes[0], 89u);

  // 5. After QueueRequests() returns, ~ScopedOrigin() must clear thread_local storage so
  // subsequent dispatcher tasks construct untagged requests, and nested ScopedOrigin restores its
  // enclosing scope cleanly.
  struct PostTaskOriginState {
    sync_completion_t done;
    bool has_origin = true;
  };
  auto post_task_state = std::make_shared<PostTaskOriginState>();
  ASSERT_OK(async::PostTask(ep->dispatcher(), [post_task_state] {
    usb::FidlRequest after_rpc;
    post_task_state->has_origin = (after_rpc.origin_generation() != 0u);
    sync_completion_signal(&post_task_state->done);
  }));
  ASSERT_OK(sync_completion_wait(&post_task_state->done, ZX_TIME_INFINITE));
  EXPECT_FALSE(post_task_state->has_origin);
  {
    usb::internal::ScopedOrigin outer_scope(101u);
    EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 101u);
    {
      usb::internal::ScopedOrigin inner_scope(202u);
      EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 202u);
    }
    EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 101u);
  }
  EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 0u);

  // 6. A foreign EndpointServer's active ScopedOrigin must not authorize untagged requests on
  // another EndpointServer once binding_generation_ advances past initial_generation_ (even when
  // the foreign server has also rebound) -- both while bound and while unbound.
  auto foreign_ep_ends = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto foreign_ep =
      std::make_unique<HookFakeEndpoint>(fake_bti_, 1, std::move(foreign_ep_ends.server));
  auto foreign_ep_ends2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(foreign_ep->TriggerDisconnectAndTryConnect(
      std::move(foreign_ep_ends2.server), ZX_ERR_CANCELED));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> foreign_client(
      std::move(foreign_ep_ends2.client));

  auto check_foreign_mismatch = [&](bool check_constructed) {
    struct ForeignState {
      sync_completion_t done;
      usb::FidlRequest prebuilt_untagged;
    };
    auto foreign_state = std::make_shared<ForeignState>();
    foreign_state->prebuilt_untagged->defer_completion(false);
    foreign_state->prebuilt_untagged.add_vmo_id(10, 64, 0);
    ASSERT_EQ(foreign_state->prebuilt_untagged.origin_generation(), 0u);

    foreign_ep->SetQueueHook([target_ep = ep.get(), foreign_state, check_constructed] {
      auto signal_done =
          fit::defer([foreign_state] { sync_completion_signal(&foreign_state->done); });
      ASSERT_NO_FATAL_FAILURE(ExpectRequestRejectedAndUnadopted(
          target_ep, std::move(foreign_state->prebuilt_untagged), 61));
      if (check_constructed) {
        usb::FidlRequest constructed_foreign;
        constructed_foreign->defer_completion(false);
        constructed_foreign.add_vmo_id(10, 64, 0);
        EXPECT_NE(constructed_foreign.origin_generation(), 0u);
        usb::RequestVariant constructed_var(std::move(constructed_foreign));
        EXPECT_STATUS(target_ep->get_iter(constructed_var, zx_system_get_page_size()),
                      ZX_ERR_CANCELED);
      }
    });
    ASSERT_TRUE(
        foreign_client->QueueRequests(fuchsia_hardware_usb_endpoint::EndpointQueueRequestsRequest{})
            .is_ok());
    ASSERT_OK(sync_completion_wait(&foreign_state->done, ZX_TIME_INFINITE));
  };

  ASSERT_NO_FATAL_FAILURE(check_foreign_mismatch(/*check_constructed=*/true));

  sync_completion_reset(&ep->unbound_);
  client2 = {};
  ASSERT_OK(sync_completion_wait(&ep->unbound_, ZX_TIME_INFINITE));
  ASSERT_NO_FATAL_FAILURE(check_foreign_mismatch(/*check_constructed=*/false));
}

TEST_F(UsbEndpointServerTest, RegisterVmosValidationAndQuotaTest) {
  const size_t page_size = zx_system_get_page_size();

  // Invalid entries (missing id, missing size, zero size, oversized VMO) must be skipped safely.
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> invalid_infos;
  invalid_infos.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().size(page_size)));
  invalid_infos.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(1)));
  invalid_infos.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(2).size(0)));
  invalid_infos.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(3).size(
      usb::EndpointServer::kMaxRegisteredVmoSize + 1)));
  sync_completion_t wait;
  client_->RegisterVmos({std::move(invalid_infos)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        EXPECT_TRUE(result->vmos().empty());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  sync_completion_reset(&wait);
  VerifyRegisteredVmos(0);

  // Register 64 VMOs in call 1 (matching FIDL VMO_VECTOR_MAX = 64).
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> max_vmos;
  max_vmos.reserve(usb::EndpointServer::kMaxRegisteredVmos);
  for (uint64_t i = 0; i < usb::EndpointServer::kMaxRegisteredVmos; ++i) {
    max_vmos.emplace_back(
        std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(i).size(page_size)));
  }
  client_->RegisterVmos({std::move(max_vmos)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        EXPECT_EQ(result->vmos().size(), usb::EndpointServer::kMaxRegisteredVmos);
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  sync_completion_reset(&wait);
  VerifyRegisteredVmos(usb::EndpointServer::kMaxRegisteredVmos);

  // Call 2 with a 65th VMO must be rejected by the server quota.
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> extra_vmo;
  extra_vmo.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo()
                                       .id(usb::EndpointServer::kMaxRegisteredVmos)
                                       .size(page_size)));
  client_->RegisterVmos({std::move(extra_vmo)})
      .Then([&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        ASSERT_TRUE(result.is_ok());
        EXPECT_TRUE(result->vmos().empty());
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  VerifyRegisteredVmos(usb::EndpointServer::kMaxRegisteredVmos);
}

TEST_F(UsbEndpointServerTest, RegisterVmosTotalPinnedBytesQuotaTest) {
  zx::bti unlimited_bti;
  ASSERT_OK(fake_bti_create(unlimited_bti.reset_and_get_address()));
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto ep = std::make_unique<FakeEndpoint>(unlimited_bti, 2, std::move(endpoints.server));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client(std::move(endpoints.client));

  auto register_one = [&](uint64_t id, uint64_t size) {
    std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
    vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(id).size(size)));
    return client->RegisterVmos({std::move(vmo_info)});
  };

  {
    auto result = register_one(1, usb::EndpointServer::kMaxTotalPinnedBytes);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->vmos().size(), 1u);
  }
  EXPECT_EQ(ep->GetTotalPinnedBytes(), usb::EndpointServer::kMaxTotalPinnedBytes);

  {
    auto result = register_one(2, zx_system_get_page_size());
    ASSERT_TRUE(result.is_ok());
    EXPECT_TRUE(result->vmos().empty());
  }

  {
    auto result = client->UnregisterVmos(std::vector<uint64_t>{1});
    ASSERT_TRUE(result.is_ok());
    EXPECT_TRUE(result->failed_vmo_ids().empty());
  }
  EXPECT_EQ(ep->GetTotalPinnedBytes(), 0u);

  // Unregistering a full-quota VMO while an in-flight request still holds a reference keeps the
  // bytes counted against the quota until the request completes.
  {
    auto result = register_one(3, usb::EndpointServer::kMaxTotalPinnedBytes);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->vmos().size(), 1u);
  }
  EXPECT_EQ(ep->GetTotalPinnedBytes(), usb::EndpointServer::kMaxTotalPinnedBytes);

  frequest::Request in_flight_req;
  in_flight_req.defer_completion(false);
  in_flight_req.data().emplace().emplace_back().vmo_id(3).offset(0).size(64);
  auto req_var = usb::RequestVariant(usb::FidlRequest(std::move(in_flight_req)));
  ASSERT_OK(ep->get_iter(req_var, zx_system_get_page_size()));

  {
    auto result = client->UnregisterVmos(std::vector<uint64_t>{3});
    ASSERT_TRUE(result.is_ok());
    EXPECT_TRUE(result->failed_vmo_ids().empty());
  }
  EXPECT_EQ(ep->GetTotalPinnedBytes(), usb::EndpointServer::kMaxTotalPinnedBytes);

  {
    auto result = register_one(4, zx_system_get_page_size());
    ASSERT_TRUE(result.is_ok());
    EXPECT_TRUE(result->vmos().empty());
  }

  ep->RequestComplete(ZX_OK, 64, std::move(req_var));
  EXPECT_EQ(ep->GetTotalPinnedBytes(), 0u);

  {
    auto result = register_one(4, zx_system_get_page_size());
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->vmos().size(), 1u);
  }
  EXPECT_EQ(ep->GetTotalPinnedBytes(), zx_system_get_page_size());
}

TEST_F(UsbEndpointServerTest, AbsentSizeAndAbsentDeferCompletionTest) {
  usb::FidlRequest empty_req;
  EXPECT_EQ(empty_req.length(), 0u);

  fuchsia_hardware_usb_request::Request missing_size_fidl;
  missing_size_fidl.data().emplace().emplace_back().vmo_id(1).offset(0);
  usb::FidlRequest missing_size_req(std::move(missing_size_fidl));
  EXPECT_EQ(missing_size_req.length(), 0u);

  // Omitted defer_completion must default to false and dispatch OnCompletion immediately.
  ep_->RequestComplete(ZX_OK, 0, usb::FidlRequest(fuchsia_hardware_usb_request::Request()));
  ASSERT_OK(sync_completion_wait(&event_handler_.received_on_completion_, zx::sec(10).get()));
  EXPECT_EQ(event_handler_.completion_count_.load(), 1u);
}

TEST_F(UsbEndpointServerTest, UnregisterVmosDefersUnpinWhilePendingRequestsTest) {
  const size_t page_size = zx_system_get_page_size();
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client_, {8}));
  VerifyRegisteredVmos(1);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);

  ep_->SetHasPendingRequests(true);
  sync_completion_t wait;
  client_->UnregisterVmos(std::vector<uint64_t>{8})
      .Then(
          [&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::UnregisterVmos>& result) {
            ASSERT_TRUE(result.is_ok());
            EXPECT_TRUE(result->failed_vmo_ids().empty());
            EXPECT_TRUE(result->errors().empty());
            sync_completion_signal(&wait);
          });
  sync_completion_wait(&wait, zx::time::infinite().get());
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(1);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);

  // Re-registering the same VMO ID succeeds while the retired VMO stays pinned in quarantine.
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client_, {8}));
  VerifyRegisteredVmos(2);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 2 * page_size);

  ep_->SetHasPendingRequests(false);
  ep_->UnpinDeferredVmos();
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(1);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);
}

TEST_F(UsbEndpointServerTest, TryConnectRejectsAlreadyBoundWithoutDisconnectTest) {
  EXPECT_TRUE(ep_->IsBound());
  auto endpoints2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  EXPECT_STATUS(ep_->TryConnect(ep_->dispatcher(), std::move(endpoints2.server)),
                ZX_ERR_ALREADY_BOUND);
  EXPECT_TRUE(ep_->IsBound());
  EXPECT_EQ(ep_->unbound_count(), 0u);
}

TEST_F(UsbEndpointServerTest, TryConnectRejectsInvalidServerEndWithoutMutatingStateTest) {
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client_, {8}));
  VerifyRegisteredVmos(1);

  EXPECT_STATUS(ep_->TryConnect(ep_->dispatcher(),
                                fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>{}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(ep_->IsBound());
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  EXPECT_EQ(ep_->GetRegisteredVmosInfo().size(), 1u);

  ep_->Disconnect();
  EXPECT_FALSE(ep_->IsBound());
  EXPECT_STATUS(ep_->TryConnect(ep_->dispatcher(),
                                fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>{}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_FALSE(ep_->IsBound());
}

TEST_F(UsbEndpointServerTest, DisconnectBlocksQueuedMessages) {
  enum class DisconnectedMethod {
    kGetInfo,
    kGetAlignmentInfo,
    kRegisterVmos,
    kUnregisterVmos,
    kQueueRequests,
    kCancelAll,
  };
  constexpr zx_status_t kExpectedEpitaph = ZX_ERR_IO_NOT_PRESENT;

  struct MethodCase {
    DisconnectedMethod method;
    const char* name;
  };
  constexpr MethodCase kMethodCases[] = {
      {DisconnectedMethod::kGetInfo, "GetInfo"},
      {DisconnectedMethod::kGetAlignmentInfo, "GetAlignmentInfo"},
      {DisconnectedMethod::kRegisterVmos, "RegisterVmos"},
      {DisconnectedMethod::kUnregisterVmos, "UnregisterVmos"},
      {DisconnectedMethod::kQueueRequests, "QueueRequests"},
      {DisconnectedMethod::kCancelAll, "CancelAll"},
  };

  ep_.reset();
  client_ = {};

  for (const auto& [method, name] : kMethodCases) {
    SCOPED_TRACE(name);
    auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto ep = std::make_unique<FakeEndpoint>(fake_bti_, 0, std::move(endpoints.server),
                                             usb::ScatterGatherSupport::kSupported,
                                             /*wrap_cancel_wait=*/true);
    auto eh = std::make_shared<EventHandler>();
    fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client(
        std::move(endpoints.client), client_loop_.dispatcher(), eh.get(),
        fidl::ShareUntilTeardown(eh));

    // Block the server dispatcher while the client queues a request, then Disconnect() with
    // async_cancel_wait denied so MessageHandler runs after BindingProxy was invalidated.
    sync_completion_t dispatcher_blocked;
    sync_completion_t allow_disconnect;
    sync_completion_t disconnect_done;
    auto release_server = fit::defer([&] { sync_completion_signal(&allow_disconnect); });
    ASSERT_OK(async::PostTask(ep->dispatcher(), [&] {
      sync_completion_signal(&dispatcher_blocked);
      sync_completion_wait(&allow_disconnect, ZX_TIME_INFINITE);
      ep->DenyCancelWaitForTesting(true);
      ep->Disconnect(kExpectedEpitaph);
      ep->DenyCancelWaitForTesting(false);
      sync_completion_signal(&disconnect_done);
    }));
    ASSERT_OK(sync_completion_wait(&dispatcher_blocked, ZX_TIME_INFINITE));

    struct CallOutcome {
      sync_completion_t done;
      std::atomic<bool> is_error{false};
      std::atomic<zx_status_t> status{ZX_OK};
    };
    auto outcome = std::make_shared<CallOutcome>();
    auto record = [outcome](const auto& res) {
      outcome->is_error.store(res.is_error(), std::memory_order_release);
      if (res.is_error()) {
        if constexpr (requires { res.error_value().framework_error(); }) {
          if (res.error_value().is_framework_error()) {
            outcome->status.store(res.error_value().framework_error().status(),
                                  std::memory_order_release);
          }
        } else {
          outcome->status.store(res.error_value().status(), std::memory_order_release);
        }
      }
      sync_completion_signal(&outcome->done);
    };

    switch (method) {
      case DisconnectedMethod::kGetInfo:
        client->GetInfo().Then(record);
        break;
      case DisconnectedMethod::kGetAlignmentInfo:
        client->GetAlignmentInfo().Then(record);
        break;
      case DisconnectedMethod::kRegisterVmos: {
        std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmos;
        vmos.emplace_back(std::move(
            fuchsia_hardware_usb_endpoint::VmoInfo().id(99).size(zx_system_get_page_size())));
        client->RegisterVmos({std::move(vmos)}).Then(record);
        break;
      }
      case DisconnectedMethod::kUnregisterVmos:
        client->UnregisterVmos({{99}}).Then(record);
        break;
      case DisconnectedMethod::kQueueRequests:
        ASSERT_TRUE(client->QueueRequests({}).is_ok());
        break;
      case DisconnectedMethod::kCancelAll:
        client->CancelAll().Then(record);
        break;
    }

    sync_completion_signal(&allow_disconnect);
    ASSERT_OK(sync_completion_wait(&disconnect_done, ZX_TIME_INFINITE));
    ASSERT_OK(sync_completion_wait(&eh->fidl_error_, ZX_TIME_INFINITE));
    if (method != DisconnectedMethod::kQueueRequests) {
      ASSERT_OK(sync_completion_wait(&outcome->done, ZX_TIME_INFINITE));
      EXPECT_TRUE(outcome->is_error.load(std::memory_order_acquire));
      EXPECT_STATUS(outcome->status.load(std::memory_order_acquire), kExpectedEpitaph);
    }
    ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher(ep->dispatcher()));

    EXPECT_STATUS(eh->fidl_error_status_.load(), kExpectedEpitaph);
    EXPECT_GE(ep->cancel_wait_denied_count(), 1u);
    EXPECT_EQ(ep->get_info_count(), 0u);
    EXPECT_EQ(ep->get_alignment_info_count(), 0u);
    EXPECT_EQ(ep->queue_requests_count(), 0u);
    EXPECT_EQ(ep->cancel_all_count(), 0u);
    EXPECT_EQ(ep->unbound_count(), 0u);
    EXPECT_TRUE(ep->GetRegisteredVmosInfo().empty());
  }
}

TEST_F(UsbEndpointServerTest, DisconnectRetainsInFlightVmoAndQuarantinesIdleVmo) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(10).size(zx_system_get_page_size())));
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(12).size(zx_system_get_page_size())));

  struct RegisterState {
    sync_completion_t wait;
    std::atomic<bool> registered{false};
    zx::vmo in_flight_vmo;
  };
  auto state = std::make_shared<RegisterState>();
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([state](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        EXPECT_TRUE(result.is_ok());
        if (result.is_ok()) {
          EXPECT_EQ(result->vmos().size(), 2u);
          for (auto& handle : result->vmos()) {
            if (handle.id() == 12u && handle.vmo().has_value()) {
              state->in_flight_vmo = std::move(handle.vmo().value());
            }
          }
          state->registered.store(result->vmos().size() == 2u, std::memory_order_release);
        }
        sync_completion_signal(&state->wait);
      });
  ASSERT_OK(sync_completion_wait(&state->wait, ZX_TIME_INFINITE));
  ASSERT_TRUE(state->registered.load(std::memory_order_acquire));
  ASSERT_TRUE(state->in_flight_vmo.is_valid());
  VerifyRegisteredVmos(2);

  uint8_t pattern[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(state->in_flight_vmo.write(pattern, 0, sizeof(pattern)));

  usb::FidlRequest req;
  req->defer_completion(false);
  req.add_vmo_id(12, 1024, 0);
  usb::RequestVariant req_var(std::move(req));
  ASSERT_OK(ep_->get_iter(req_var, zx_system_get_page_size()));

  auto endpoints2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(
      ep_->TriggerDisconnectAndTryConnect(std::move(endpoints2.server), ZX_ERR_CANCELED));
  ASSERT_OK(sync_completion_wait(&event_handler_.fidl_error_, ZX_TIME_INFINITE));
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  EXPECT_EQ(ep_->unbound_count(), 0u);
  EXPECT_STATUS(event_handler_.fidl_error_status_.load(), ZX_ERR_CANCELED);

  // Disconnect() moves registered VMOs into deferred_unpin_vmos_ until UnpinDeferredVmos() runs.
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(2);
  EXPECT_OK(ep_->GetMapped(10));
  EXPECT_OK(ep_->GetMapped(12));

  // Register overlapping VMO IDs (including conflicting ID 12) on the new client and unpin
  // quarantined VMOs BEFORE inspecting client1's in-flight request, verifying idle VMO 10 unpins
  // while in-flight VMO 12 moves to unregistered_in_flight_vmos_ without aliasing client2.
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(endpoints2.client));
  std::vector<zx::vmo> client2_vmos;
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client2, {10, 12}, &client2_vmos));
  ASSERT_EQ(client2_vmos.size(), 2u);
  uint8_t replacement_pattern[] = {0x11, 0x22, 0x33, 0x44};
  ASSERT_OK(client2_vmos[1].write(replacement_pattern, 0, sizeof(replacement_pattern)));

  ep_->UnpinDeferredVmos();
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  EXPECT_EQ(ep_->GetRegisteredVmosInfo().size(), 2u);
  VerifyRegisteredVmos(3);
  EXPECT_OK(ep_->GetMapped(10));
  EXPECT_OK(ep_->GetMapped(12));

  auto& fidl_req = std::get<usb::FidlRequest>(req_var);
  ASSERT_OK(fidl_req.CacheFlushInvalidate(
      [this](frequest::VmoId vmo_id) { return ep_->GetMapped(vmo_id); }));
  uint8_t buf[4] = {};
  auto copy_res = fidl_req.CachedCopyFrom(
      0, buf, sizeof(buf), [this](frequest::VmoId vmo_id) { return ep_->GetMapped(vmo_id); });
  ASSERT_OK(copy_res);
  ASSERT_EQ(copy_res.value().size(), 1u);
  ASSERT_EQ(copy_res.value()[0], 4u);
  EXPECT_EQ(buf[0], 0xAA);
  EXPECT_EQ(buf[1], 0xBB);
  EXPECT_EQ(buf[2], 0xCC);
  EXPECT_EQ(buf[3], 0xDD);

  const uint8_t write_pattern[] = {0x5A, 0x6B, 0x7C, 0x8D};
  auto copy_to_res =
      fidl_req.CachedCopyTo(0, write_pattern, sizeof(write_pattern),
                            [this](frequest::VmoId vmo_id) { return ep_->GetMapped(vmo_id); });
  ASSERT_OK(copy_to_res);
  ASSERT_EQ(copy_to_res.value().size(), 1u);
  ASSERT_EQ(copy_to_res.value()[0], 4u);

  uint8_t client1_readback[4] = {};
  uint8_t client2_readback[4] = {};
  ASSERT_OK(state->in_flight_vmo.read(client1_readback, 0, sizeof(client1_readback)));
  ASSERT_OK(client2_vmos[1].read(client2_readback, 0, sizeof(client2_readback)));
  EXPECT_EQ(client1_readback[0], 0x5A);
  EXPECT_EQ(client1_readback[1], 0x6B);
  EXPECT_EQ(client1_readback[2], 0x7C);
  EXPECT_EQ(client1_readback[3], 0x8D);
  EXPECT_EQ(client2_readback[0], 0x11);
  EXPECT_EQ(client2_readback[1], 0x22);
  EXPECT_EQ(client2_readback[2], 0x33);
  EXPECT_EQ(client2_readback[3], 0x44);

  // Completing/aborting the prior client's canceled request via RequestComplete() must drop the
  // stale completion without sending spurious events onto client2 and release client1's in-flight
  // VMO 12 while preserving client2's VMOs 10 and 12.
  ep_->RequestComplete(ZX_ERR_CANCELED, 0, std::move(req_var));
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  EXPECT_OK(ep_->GetMapped(12));
  EXPECT_OK(ep_->GetMapped(10));
  VerifyRegisteredVmos(2);
  zx_signals_t spurious_signals = 0;
  EXPECT_STATUS(client2.client_end().channel().wait_one(
                    ZX_CHANNEL_READABLE, zx::time::infinite_past(), &spurious_signals),
                ZX_ERR_TIMED_OUT);
}

TEST_F(UsbEndpointServerTest, DisconnectAndReconnectQuarantinesVmosUntilIdleTest) {
  const size_t page_size = zx_system_get_page_size();
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client_, {8}));
  VerifyRegisteredVmos(1);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);

  // Disconnect() closes the previous binding with ZX_ERR_CANCELED, skips OnUnbound(), clears
  // buffered deferred completions, and quarantines registered VMOs until UnpinDeferredVmos().
  ep_->RequestComplete(
      ZX_OK, 123,
      usb::FidlRequest(std::move(fuchsia_hardware_usb_request::Request().defer_completion(true))));
  EXPECT_TRUE(ep_->IsBound());
  ep_->Disconnect();
  EXPECT_FALSE(ep_->IsBound());
  ASSERT_OK(sync_completion_wait(&event_handler_.fidl_error_, ZX_TIME_INFINITE));
  EXPECT_STATUS(event_handler_.fidl_error_status_.load(), ZX_ERR_CANCELED);
  EXPECT_EQ(event_handler_.completion_count_.load(), 0u);
  EXPECT_EQ(ep_->unbound_count(), 0u);
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(1);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);

  auto endpoints2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(endpoints2.client));

  ASSERT_OK(ep_->TryConnect(ep_->dispatcher(), std::move(endpoints2.server)));
  EXPECT_TRUE(ep_->IsBound());
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(1);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);

  // Re-registering the same VMO ID on the new session succeeds while the old VMO is quarantined.
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client2, {8}));
  VerifyRegisteredVmos(2);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 2 * page_size);
  EXPECT_EQ(ep_->unbound_count(), 0u);

  // Completing a request on client2 only delivers the new 456-byte completion, confirming the
  // stale 123-byte deferred completion from the disconnected session was dropped.
  ep_->RequestComplete(ZX_OK, 456,
                       SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/false));
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(client2, 456u));

  ep_->UnpinDeferredVmos();
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(1);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);
}

TEST_F(UsbEndpointServerTest, DisconnectAndDestroyUnpinsDeferredVmosTest) {
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client_, {8}));
  VerifyRegisteredVmos(1);

  ep_->Disconnect();
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  VerifyRegisteredVmos(1);

  ep_.reset();
  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, TakePinnedVmosForQuarantineTransfersAllContainersAndUnbindsTest) {
  const size_t page_size = zx_system_get_page_size();
  // Defer VMOs 8 and 10 across Disconnect() + TryConnect() on the server
  // dispatcher.
  ASSERT_NO_FATAL_FAILURE(RegisterSharedClientVmos(client_, {8, 10}));
  auto endpoints2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(
      ep_->TriggerDisconnectAndTryConnect(std::move(endpoints2.server), ZX_ERR_CANCELED));
  ASSERT_OK(sync_completion_wait(&event_handler_.fidl_error_, ZX_TIME_INFINITE));
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());

  // Register active VMO 9 plus in-flight unregistered VMOs 12 (kept live) and
  // 14 (expired before quarantine) so all three containers and weak-ptr
  // pruning are exercised.
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(endpoints2.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client2, {9, 12, 14}));
  std::optional<usb::RequestVariant> req_live(
      SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/false, 12, 1024));
  ASSERT_OK(ep_->get_iter(*req_live, page_size));
  std::optional<usb::RequestVariant> req_expired(
      SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/false, 14, 1024));
  ASSERT_OK(ep_->get_iter(*req_expired, page_size));
  auto unreg_res = client2->UnregisterVmos({{12, 14}});
  ASSERT_TRUE(unreg_res.is_ok());
  ASSERT_TRUE(unreg_res->failed_vmo_ids().empty());
  VerifyRegisteredVmos(5);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 5 * page_size);

  // Drop req_expired after GetTotalPinnedBytes() so an expired weak_ptr remains
  // in unregistered_in_flight_vmos_ when TakePinnedVmosForQuarantine() runs.
  req_expired.reset();
  VerifyRegisteredVmos(4);

  // Buffer a deferred completion carrying a wake lease to verify queued
  // completions are discarded on quarantine transfer.
  zx::eventpair wake_local, wake_remote;
  ASSERT_OK(zx::eventpair::create(0, &wake_local, &wake_remote));
  ep_->RequestComplete(ZX_OK, 64, SendAndPopRequest(client2, ep_.get(), /*defer_completion=*/true),
                       std::move(wake_local));
  zx_signals_t wake_signals = 0;
  EXPECT_STATUS(
      wake_remote.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &wake_signals),
      ZX_ERR_TIMED_OUT);

  auto quarantined = TakePinnedVmosOnDispatcher();
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());

  EXPECT_EQ(quarantined.size(), 4u);
  for (const auto& token : quarantined) {
    EXPECT_NE(token, nullptr);
  }
  EXPECT_FALSE(ep_->IsBound());
  EXPECT_EQ(ep_->unbound_count(), 0u);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 0u);
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  EXPECT_OK(
      wake_remote.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &wake_signals));
  EXPECT_NE(wake_signals & ZX_EVENTPAIR_PEER_CLOSED, 0u);

  // Verify Unbind() closed client2's channel unsolicited before issuing an RPC,
  // and that subsequent RegisterVmos() and UnpinDeferredVmos() behave safely.
  zx_signals_t client2_signals = 0;
  ASSERT_OK(client2.client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                    &client2_signals));
  EXPECT_NE(client2_signals & ZX_CHANNEL_PEER_CLOSED, 0u);

  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> extra_vmos;
  extra_vmos.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(13).size(page_size)));
  auto post_reg = client2->RegisterVmos({std::move(extra_vmos)});
  ASSERT_TRUE(post_reg.is_error());
  EXPECT_STATUS(post_reg.error_value().status(), ZX_ERR_PEER_CLOSED);

  EXPECT_TRUE(TakePinnedVmosOnDispatcher().empty());

  ep_->UnpinDeferredVmos();
  VerifyRegisteredVmos(4);

  // Destroying both the in-flight request and EndpointServer must keep all
  // transferred VMOs pinned until quarantine releases.
  req_live.reset();
  VerifyRegisteredVmos(4);
  ep_.reset();
  VerifyRegisteredVmos(4);

  quarantined.clear();
  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, TakePinnedVmosForQuarantineSingleContainerAndEmptyStatesTest) {
  const size_t page_size = zx_system_get_page_size();
  auto disconnect_on_dispatcher = [this]() {
    auto done = std::make_shared<sync_completion_t>();
    ASSERT_OK(async::PostTask(ep_->dispatcher(), [ep = ep_.get(), done] {
      ep->Disconnect();
      sync_completion_signal(done.get());
    }));
    ASSERT_OK(sync_completion_wait(done.get(), ZX_TIME_INFINITE));
  };

  // Fresh endpoint with no VMOs returns empty and closes the active binding.
  EXPECT_TRUE(TakePinnedVmosOnDispatcher().empty());
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher());
  EXPECT_FALSE(ep_->IsBound());
  ASSERT_OK(sync_completion_wait(&event_handler_.fidl_error_, ZX_TIME_INFINITE));
  EXPECT_STATUS(event_handler_.fidl_error_status_.load(), ZX_ERR_PEER_CLOSED);

  // Registered-only state.
  auto endpoints2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(ep_->TriggerConnectDirect(std::move(endpoints2.server)));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(endpoints2.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client2, {20}));
  auto q_registered = TakePinnedVmosOnDispatcher();
  EXPECT_EQ(q_registered.size(), 1u);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 0u);
  VerifyRegisteredVmos(1);
  q_registered.clear();
  VerifyRegisteredVmos(0);

  // Deferred-only state (Disconnect() without reconnect).
  auto endpoints3 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(ep_->TriggerConnectDirect(std::move(endpoints3.server)));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client3(std::move(endpoints3.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client3, {21}));
  ASSERT_NO_FATAL_FAILURE(disconnect_on_dispatcher());
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  auto q_deferred = TakePinnedVmosOnDispatcher();
  EXPECT_EQ(q_deferred.size(), 1u);
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 0u);
  VerifyRegisteredVmos(1);
  q_deferred.clear();
  VerifyRegisteredVmos(0);

  // Unregistered-in-flight-only state.
  auto endpoints4 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(ep_->TriggerConnectDirect(std::move(endpoints4.server)));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client4(std::move(endpoints4.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client4, {22}));
  std::optional<usb::RequestVariant> req_in_flight(
      SendAndPopRequest(client4, ep_.get(), /*defer_completion=*/false, 22, 1024));
  ASSERT_OK(ep_->get_iter(*req_in_flight, page_size));
  auto unreg4 = client4->UnregisterVmos({{22}});
  ASSERT_TRUE(unreg4.is_ok());
  ASSERT_TRUE(unreg4->failed_vmo_ids().empty());
  EXPECT_TRUE(ep_->GetRegisteredVmosInfo().empty());
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), page_size);
  auto q_in_flight = TakePinnedVmosOnDispatcher();
  EXPECT_EQ(q_in_flight.size(), 1u);
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 0u);
  req_in_flight.reset();
  VerifyRegisteredVmos(1);
  q_in_flight.clear();
  VerifyRegisteredVmos(0);

  // Post-dispatcher-shutdown transfer: Disconnect() retires the binding first so
  // Shutdown() leaves deferred VMOs intact for TakePinnedVmosForQuarantine(),
  // followed by an empty second call.
  auto endpoints5 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(ep_->TriggerConnectDirect(std::move(endpoints5.server)));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client5(std::move(endpoints5.client));
  ASSERT_NO_FATAL_FAILURE(RegisterClientVmos(client5, {23}));
  ASSERT_NO_FATAL_FAILURE(disconnect_on_dispatcher());
  EXPECT_TRUE(ep_->HasDeferredUnpinVmos());
  ep_->Shutdown();
  auto q_post_shutdown = ep_->TakePinnedVmosForQuarantine();
  EXPECT_EQ(q_post_shutdown.size(), 1u);
  EXPECT_FALSE(ep_->HasDeferredUnpinVmos());
  EXPECT_EQ(ep_->GetTotalPinnedBytes(), 0u);
  EXPECT_TRUE(ep_->TakePinnedVmosForQuarantine().empty());

  ep_.reset();
  VerifyRegisteredVmos(1);
  q_post_shutdown.clear();
  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, TakePinnedVmosForQuarantineBlocksQueuedMessages) {
  ep_.reset();
  client_ = {};

  sync_completion_t dispatcher_blocked;
  sync_completion_t allow_quarantine;
  sync_completion_t quarantine_done;
  std::vector<std::shared_ptr<const void>> quarantined;

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto ep = std::make_unique<FakeEndpoint>(fake_bti_, 0, std::move(endpoints.server),
                                           usb::ScatterGatherSupport::kSupported,
                                           /*wrap_cancel_wait=*/true);
  auto release_server = fit::defer([&] { sync_completion_signal(&allow_quarantine); });
  auto eh = std::make_shared<EventHandler>();
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client(
      std::move(endpoints.client), client_loop_.dispatcher(), eh.get(),
      fidl::ShareUntilTeardown(eh));

  // Block the server dispatcher while the client queues RegisterVmos, then run
  // TakePinnedVmosForQuarantine() with async_cancel_wait denied so MessageHandler
  // runs after BindingProxy was invalidated.
  ASSERT_OK(async::PostTask(ep->dispatcher(), [&] {
    sync_completion_signal(&dispatcher_blocked);
    sync_completion_wait(&allow_quarantine, ZX_TIME_INFINITE);
    ep->DenyCancelWaitForTesting(true);
    quarantined = ep->TakePinnedVmosForQuarantine();
    ep->DenyCancelWaitForTesting(false);
    sync_completion_signal(&quarantine_done);
  }));
  ASSERT_OK(sync_completion_wait(&dispatcher_blocked, ZX_TIME_INFINITE));

  struct CallOutcome {
    sync_completion_t done;
    std::atomic<bool> is_error{false};
    std::atomic<zx_status_t> status{ZX_OK};
  };
  auto outcome = std::make_shared<CallOutcome>();
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmos;
  vmos.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(99).size(zx_system_get_page_size())));
  client->RegisterVmos({std::move(vmos)}).Then([outcome](const auto& res) {
    outcome->is_error.store(res.is_error(), std::memory_order_release);
    if (res.is_error()) {
      outcome->status.store(res.error_value().status(), std::memory_order_release);
    }
    sync_completion_signal(&outcome->done);
  });

  sync_completion_signal(&allow_quarantine);
  ASSERT_OK(sync_completion_wait(&quarantine_done, ZX_TIME_INFINITE));
  ASSERT_OK(sync_completion_wait(&eh->fidl_error_, ZX_TIME_INFINITE));
  ASSERT_OK(sync_completion_wait(&outcome->done, ZX_TIME_INFINITE));
  ASSERT_NO_FATAL_FAILURE(DrainServerDispatcher(ep->dispatcher()));

  EXPECT_TRUE(quarantined.empty());
  EXPECT_TRUE(outcome->is_error.load(std::memory_order_acquire));
  EXPECT_STATUS(outcome->status.load(std::memory_order_acquire), ZX_ERR_PEER_CLOSED);
  EXPECT_STATUS(eh->fidl_error_status_.load(), ZX_ERR_PEER_CLOSED);
  EXPECT_GE(ep->cancel_wait_denied_count(), 1u);
  EXPECT_EQ(ep->unbound_count(), 0u);
  EXPECT_TRUE(ep->GetRegisteredVmosInfo().empty());
  EXPECT_EQ(ep->GetTotalPinnedBytes(), 0u);
  VerifyRegisteredVmos(0);
}

TEST_F(UsbEndpointServerTest, RegisterClientProvidedVmoSharesPhysicalMemoryTest) {
  const size_t page_size = zx_system_get_page_size();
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

  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
  // Valid client-supplied VMO (`size` omitted).
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(42).vmo(std::move(dup_for_ep))));
  // Invalid: missing `id`.
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().size(page_size)));
  // Invalid: duplicate `id`.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(42).vmo(std::move(dup_duplicate_id))));
  // Invalid: `size == 0`.
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(43).size(0)));
  // Invalid: both `size` and `vmo` provided.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(44).size(page_size).vmo(
          std::move(dup_invalid_both))));
  // Invalid: neither `size` nor `vmo` provided.
  vmo_info.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(45)));
  // Invalid: resizable VMO.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(46).vmo(std::move(resizable_vmo))));
  // Invalid: pager-backed VMO.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(47).vmo(std::move(pager_vmo))));
  // Invalid: missing `ZX_RIGHT_DUPLICATE`.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(48).vmo(std::move(no_dup_vmo))));
  // Invalid: oversized `ZX_VMO_UNBOUNDED` VMO exceeds `zx_bti_pin` address limit.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(49).vmo(std::move(unbounded_vmo))));
  // Invalid: oversized `size` exceeds `zx_bti_pin` address limit.
  vmo_info.emplace_back(std::move(
      fuchsia_hardware_usb_endpoint::VmoInfo().id(50).size(std::numeric_limits<uint64_t>::max())));
  // Invalid: 0-byte client VMO.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(51).vmo(std::move(zero_vmo))));
  // Invalid: missing `ZX_RIGHT_MAP`.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(52).vmo(std::move(no_map_vmo))));
  // Invalid: missing `ZX_RIGHT_READ`.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(53).vmo(std::move(no_read_vmo))));
  // Invalid: missing `ZX_RIGHT_WRITE`.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(54).vmo(std::move(no_write_vmo))));
  // Invalid: discardable VMO.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(55).vmo(std::move(discardable_vmo))));
  // Invalid: non-cached VMO.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(56).vmo(std::move(uncached_vmo))));

  sync_completion_t wait;
  zx::vmo returned_vmo;
  client_->RegisterVmos({std::move(vmo_info)})
      .Then([&](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
        EXPECT_TRUE(result.is_ok());
        if (result.is_ok()) {
          EXPECT_EQ(result->vmos().size(), 1u);
          if (result->vmos().size() == 1u) {
            EXPECT_EQ(result->vmos().at(0).id(), 42u);
            EXPECT_TRUE(result->vmos().at(0).vmo().has_value());
            if (result->vmos().at(0).vmo().has_value()) {
              returned_vmo = std::move(*result->vmos().at(0).vmo());
            }
          }
        }
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  ASSERT_TRUE(returned_vmo.is_valid());

  zx_info_handle_basic_t ret_info{};
  ASSERT_OK(
      returned_vmo.get_info(ZX_INFO_HANDLE_BASIC, &ret_info, sizeof(ret_info), nullptr, nullptr));
  EXPECT_EQ(ret_info.koid, orig_info.koid);

  VerifyRegisteredVmos(1);

  auto verify_read = [&](FakeEndpoint* endpoint, const uint8_t* expected, size_t len) {
    usb::FidlRequest req;
    req.add_vmo_id(42, len, 0);
    usb::RequestVariant req_var(std::move(req));
    auto iters = endpoint->get_iter(req_var, page_size);
    ASSERT_OK(iters);
    ASSERT_EQ(iters->size(), 1u);
    EXPECT_EQ((*iters->at(0).begin()).second, len);

    auto& fidl_req = std::get<usb::FidlRequest>(req_var);
    std::vector<uint8_t> read_back(len, 0);
    auto copy_res = fidl_req.CachedCopyFrom(0, read_back.data(), read_back.size(),
                                            [endpoint](fuchsia_hardware_usb_request::VmoId vmo_id) {
                                              return endpoint->GetMapped(vmo_id);
                                            });
    ASSERT_OK(copy_res);
    EXPECT_BYTES_EQ(read_back.data(), expected, len);
  };

  ASSERT_NO_FATAL_FAILURE(verify_read(ep_.get(), pattern, sizeof(pattern)));

  // Register the same shared_vmo under the same VmoId (42) on a second endpoint sharing the BTI.
  auto endpoints2 = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto ep2 = std::make_unique<FakeEndpoint>(fake_bti_, 3, std::move(endpoints2.server));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client2(std::move(endpoints2.client));

  zx::vmo dup_for_ep2;
  ASSERT_OK(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_for_ep2));
  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info2;
  vmo_info2.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(42).vmo(std::move(dup_for_ep2))));
  auto reg2 = client2->RegisterVmos({std::move(vmo_info2)});
  ASSERT_TRUE(reg2.is_ok(), "%s", reg2.error_value().FormatDescription().c_str());
  ASSERT_EQ(reg2->vmos().size(), 1u);
  EXPECT_EQ(reg2->vmos().at(0).id(), 42u);
  const auto& opt_vmo2 = reg2->vmos().at(0).vmo();
  ASSERT_TRUE(opt_vmo2.has_value());
  zx_info_handle_basic_t ret2_info{};
  ASSERT_OK(
      opt_vmo2->get_info(ZX_INFO_HANDLE_BASIC, &ret2_info, sizeof(ret2_info), nullptr, nullptr));
  EXPECT_EQ(ret2_info.koid, orig_info.koid);
  VerifyRegisteredVmos(2);

  // Writes to shared_vmo after registration must be visible to both endpoints.
  const uint8_t updated_pattern[] = {0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC};
  ASSERT_OK(shared_vmo.write(updated_pattern, 0, sizeof(updated_pattern)));
  ASSERT_NO_FATAL_FAILURE(verify_read(ep_.get(), updated_pattern, sizeof(updated_pattern)));
  ASSERT_NO_FATAL_FAILURE(verify_read(ep2.get(), updated_pattern, sizeof(updated_pattern)));

  // Unregistering VmoId 42 on ep_ must unpin only ep_'s PMT while keeping ep2 pinned and usable.
  sync_completion_reset(&wait);
  client_->UnregisterVmos({{42}}).Then(
      [&](const fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::UnregisterVmos>& result) {
        EXPECT_TRUE(result.is_ok());
        if (result.is_ok()) {
          EXPECT_TRUE(result->failed_vmo_ids().empty());
          EXPECT_TRUE(result->errors().empty());
        }
        sync_completion_signal(&wait);
      });
  sync_completion_wait(&wait, zx::time::infinite().get());
  VerifyRegisteredVmos(1);

  const uint8_t post_unreg_pattern[] = {0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54};
  ASSERT_OK(shared_vmo.write(post_unreg_pattern, 0, sizeof(post_unreg_pattern)));
  ASSERT_NO_FATAL_FAILURE(verify_read(ep2.get(), post_unreg_pattern, sizeof(post_unreg_pattern)));

  auto unreg2 = client2->UnregisterVmos({{42}});
  ASSERT_TRUE(unreg2.is_ok(), "%s", unreg2.error_value().FormatDescription().c_str());
  EXPECT_TRUE(unreg2->failed_vmo_ids().empty());
  EXPECT_TRUE(unreg2->errors().empty());
  VerifyRegisteredVmos(0);
}

}  // namespace
