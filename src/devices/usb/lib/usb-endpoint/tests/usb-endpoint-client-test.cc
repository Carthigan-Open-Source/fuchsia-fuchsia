// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/lib/usb-endpoint/include/usb-endpoint/usb-endpoint-client.h"

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/async/cpp/task.h>
#include <lib/fit/defer.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/pager.h>
#include <lib/zx/port.h>

#include <limits>

#include <zxtest/zxtest.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"

namespace {

using UsbProtocolType = fuchsia_hardware_usb::Usb;
constexpr uint8_t kEpAddr = 1;

class FakeUsbEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  ~FakeUsbEndpoint() {
    EXPECT_EQ(expected_register_vmos_.load(), 0);
    EXPECT_EQ(expected_unregister_vmos_.load(), 0);
  }

  void ExpectRegisterVmos(uint32_t count) { expected_register_vmos_ += count; }
  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    ASSERT_TRUE(expected_register_vmos_ > 0);
    expected_register_vmos_ -= static_cast<uint32_t>(request.vmo_ids().size());
    fake_usb_endpoint::FakeEndpoint::RegisterVmos(request, completer);
  }

  void ExpectUnregisterVmos(uint32_t count) { expected_unregister_vmos_ += count; }
  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    ASSERT_TRUE(expected_unregister_vmos_ > 0);
    expected_unregister_vmos_ -= static_cast<uint32_t>(request.vmo_ids().size());
    fake_usb_endpoint::FakeEndpoint::UnregisterVmos(request, completer);
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    fake_usb_endpoint::FakeEndpoint::QueueRequests(request, completer);
    if (on_queue_requests_) {
      on_queue_requests_(*this);
    }
  }

  void set_on_queue_requests(std::function<void(FakeUsbEndpoint&)> cb) {
    on_queue_requests_ = std::move(cb);
  }

 private:
  std::atomic_uint32_t expected_register_vmos_ = 0;
  std::atomic_uint32_t expected_unregister_vmos_ = 0;
  std::function<void(FakeUsbEndpoint&)> on_queue_requests_ = nullptr;
};

class FakeUsbServer
    : public fake_usb_endpoint::FakeUsbFidlProvider<UsbProtocolType, FakeUsbEndpoint> {
 public:
  FakeUsbServer(async_dispatcher_t* dispatcher, fidl::ServerEnd<UsbProtocolType> server)
      : fake_usb_endpoint::FakeUsbFidlProvider<UsbProtocolType, FakeUsbEndpoint>(dispatcher),
        binding_ref_(fidl::BindServer(dispatcher, std::move(server), this)) {}

 private:
  const std::optional<fidl::ServerBindingRef<UsbProtocolType>> binding_ref_;
};

class UsbEndpointClientTest : public zxtest::Test {
 public:
  void SetUp() override {
    server_loop_.StartThread("usb-endpoint-client-test-server-thread");
    client_loop_.StartThread("usb-endpoint-client-test-client-thread");
    client_ = std::make_unique<usb::EndpointClient<UsbEndpointClientTest>>(
        usb::EndpointType::BULK, this, std::mem_fn(&UsbEndpointClientTest::Complete));

    auto endpoints = fidl::Endpoints<UsbProtocolType>::Create();
    server_ =
        std::make_unique<FakeUsbServer>(server_loop_.dispatcher(), std::move(endpoints.server));
    ASSERT_NOT_NULL(server_);

    server_->ExpectConnectToEndpoint(kEpAddr);
    EXPECT_OK(client_->Init(kEpAddr, endpoints.client, client_loop_.dispatcher()));
  }

  void TearDown() override {
    client_.reset();
    client_loop_.Shutdown();
    server_loop_.Shutdown();
  }

 protected:
  void RequestTest(fuchsia_hardware_usb_request::Buffer::Tag type, size_t req_count);

  std::unique_ptr<usb::EndpointClient<UsbEndpointClientTest>> client_;
  std::unique_ptr<FakeUsbServer> server_;

 private:
  void Complete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completion) {
    if (on_completion_) {
      on_completion_(std::move(completion));
    }
  }

  std::function<void(std::vector<fuchsia_hardware_usb_endpoint::Completion>)> on_completion_ =
      nullptr;

 protected:
  void set_on_completion(
      std::function<void(std::vector<fuchsia_hardware_usb_endpoint::Completion>)> on_completion) {
    on_completion_ = std::move(on_completion);
  }
  async_dispatcher_t* client_dispatcher() { return client_loop_.dispatcher(); }

 private:
  async::Loop client_loop_{&kAsyncLoopConfigNeverAttachToThread};
  async::Loop server_loop_{&kAsyncLoopConfigNeverAttachToThread};
};

void UsbEndpointClientTest::RequestTest(fuchsia_hardware_usb_request::Buffer::Tag type,
                                        size_t req_count) {
  const size_t kVmoSize = 32;

  auto actual = client_->AddRequests(req_count, kVmoSize, type);
  EXPECT_EQ(actual, req_count);
  EXPECT_TRUE(client_->RequestsFull());

  std::vector<usb::FidlRequest> requests;
  size_t count = 0;
  while (auto req = client_->GetRequest()) {
    EXPECT_EQ(req->request().information()->Which(),
              fuchsia_hardware_usb_request::RequestInfo::Tag::kBulk);
    EXPECT_EQ(req->request().data()->size(), 1);
    EXPECT_EQ(req->request().data()->at(0).buffer()->Which(), type);

    count++;

    requests.emplace_back(std::move(*req));
  }
  EXPECT_TRUE(client_->RequestsEmpty());

  EXPECT_EQ(count, req_count);

  // Put requests back in queue for teardown
  for (auto& req : requests) {
    client_->PutRequest(std::move(req));
  }
  EXPECT_TRUE(client_->RequestsFull());
}

TEST_F(UsbEndpointClientTest, VmoIdRequests) {
  const size_t kRequestCount = 3;
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(kRequestCount);
  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(kRequestCount);
  RequestTest(fuchsia_hardware_usb_request::Buffer::Tag::kVmoId, kRequestCount);
}

TEST_F(UsbEndpointClientTest, DataRequests) {
  const size_t kRequestCount = 3;
  RequestTest(fuchsia_hardware_usb_request::Buffer::Tag::kData, kRequestCount);
}

TEST_F(UsbEndpointClientTest, Copy) {
  const size_t kVmoSize = 32;

  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  auto actual =
      client_->AddRequests(1, kVmoSize, fuchsia_hardware_usb_request::Buffer::Tag::kVmoId);
  EXPECT_EQ(actual, 1);
  EXPECT_TRUE(client_->RequestsFull());
  actual = client_->AddRequests(1, kVmoSize, fuchsia_hardware_usb_request::Buffer::Tag::kData);
  EXPECT_EQ(actual, 1);
  EXPECT_TRUE(client_->RequestsFull());

  std::vector<usb::FidlRequest> requests;
  uint8_t in_buffer[] = {0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7};
  while (auto req = client_->GetRequest()) {
    req->clear_buffers();
    ASSERT_TRUE(req.has_value());
    {
      auto actual = req->CopyTo(0, in_buffer, sizeof(in_buffer), client_->GetMapped());
      EXPECT_EQ(actual.size(), 1);
      EXPECT_EQ(actual[0], sizeof(in_buffer));
      (*req)->data()->at(0).size(actual[0]);
    }

    uint8_t out_buffer[sizeof(in_buffer) + 4] = {0};
    {
      auto actual = req->CopyFrom(0, out_buffer, sizeof(out_buffer), client_->GetMapped());
      EXPECT_EQ(actual.size(), 1);
      EXPECT_EQ(actual[0], sizeof(in_buffer));
      EXPECT_BYTES_EQ(out_buffer, in_buffer, actual[0]);
    }

    requests.emplace_back(std::move(*req));
  }

  for (auto& req : requests) {
    client_->PutRequest(std::move(req));
  }
  EXPECT_TRUE(client_->RequestsFull());

  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
}

TEST_F(UsbEndpointClientTest, RxRequests) {
  const size_t kVmoSize = 32;

  // Add a data request.
  size_t actual_data =
      client_->AddRequests(1, kVmoSize, fuchsia_hardware_usb_request::Buffer::Tag::kData);
  ASSERT_EQ(actual_data, 1);

  // Add a VMO request.
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  size_t actual_vmo =
      client_->AddRequests(1, kVmoSize, fuchsia_hardware_usb_request::Buffer::Tag::kVmoId);
  ASSERT_EQ(actual_vmo, 1);

  std::optional<usb::FidlRequest> req_data = client_->GetRequest();
  ASSERT_TRUE(req_data.has_value());

  std::optional<usb::FidlRequest> req_vmo = client_->GetRequest();
  ASSERT_TRUE(req_vmo.has_value());

  std::vector<usb::FidlRequest> f_reqs;
  f_reqs.push_back(std::move(*req_data));
  f_reqs.push_back(std::move(*req_vmo));

  fidl::OneWayStatus res = client_->QueueRequests(std::move(f_reqs));
  ASSERT_TRUE(res.ok(), "%s", res.FormatDescription().c_str());

  libsync::Completion completion;
  std::vector<fuchsia_hardware_usb_endpoint::Completion> completed_reqs;

  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    for (auto& comp : completions) {
      completed_reqs.push_back(std::move(comp));
      completion.Signal();
    }
  });

  std::vector<uint8_t> test_data1 = {0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f};
  std::vector<uint8_t> test_data2 = {0x10, 0x11, 0x12, 0x13, 0x14, 0x15};

  // Complete data request.
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, test_data1);
  completion.Wait();
  completion.Reset();

  ASSERT_EQ(completed_reqs.size(), 1);
  {
    EXPECT_EQ(completed_reqs[0].transfer_size(), test_data1.size());
    usb::FidlRequest ret_req{std::move(completed_reqs[0].request().value())};
    std::vector<uint8_t> read_buf(test_data1.size());
    ret_req.CopyFrom(0, read_buf.data(), read_buf.size(), client_->GetMapped());
    EXPECT_BYTES_EQ(read_buf.data(), test_data1.data(), test_data1.size());
    client_->PutRequest(std::move(ret_req));
  }
  completed_reqs.clear();

  // Complete VMO request.
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, test_data2);
  completion.Wait();

  ASSERT_EQ(completed_reqs.size(), 1);
  {
    EXPECT_EQ(completed_reqs[0].transfer_size(), test_data2.size());
    usb::FidlRequest ret_req{std::move(completed_reqs[0].request().value())};
    std::vector<uint8_t> read_buf(test_data2.size());
    ret_req.CopyFrom(0, read_buf.data(), read_buf.size(), client_->GetMapped());
    EXPECT_BYTES_EQ(read_buf.data(), test_data2.data(), test_data2.size());
    client_->PutRequest(std::move(ret_req));
  }

  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
}

TEST_F(UsbEndpointClientTest, TxRequests) {
  const size_t kVmoSize = 32;

  libsync::Completion read_completion;
  libsync::Completion event_completion;
  std::vector<fuchsia_hardware_usb_endpoint::Completion> completed_reqs;

  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    for (auto& comp : completions) {
      completed_reqs.push_back(std::move(comp));
      event_completion.Signal();
    }
  });

  // 1. Data Request
  {
    size_t actual =
        client_->AddRequests(1, kVmoSize, fuchsia_hardware_usb_request::Buffer::Tag::kData);
    ASSERT_EQ(actual, 1);

    std::optional<usb::FidlRequest> req = client_->GetRequest();
    ASSERT_TRUE(req.has_value());

    std::vector<uint8_t> test_data = {0x1, 0x2, 0x3, 0x4};
    req->CopyTo(0, test_data.data(), test_data.size(), client_->GetMapped());

    server_->fake_endpoint(kEpAddr).set_on_queue_requests([&](FakeUsbEndpoint& ep) {
      auto complete = fit::defer([&]() { read_completion.Signal(); });
      zx::result read_res = ep.ReadPendingRequestData();
      ASSERT_OK(read_res.status_value());
      EXPECT_BYTES_EQ(read_res.value().data(), test_data.data(), test_data.size());
    });

    fidl::OneWayStatus res = client_->QueueRequest(std::move(*req));
    ASSERT_TRUE(res.ok(), "%s", res.FormatDescription().c_str());

    read_completion.Wait();
    read_completion.Reset();

    // Complete to clear it from server
    server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, 0);
    event_completion.Wait();
    event_completion.Reset();

    ASSERT_EQ(completed_reqs.size(), 1);
    usb::FidlRequest ret_req{std::move(completed_reqs[0].request().value())};
    client_->PutRequest(std::move(ret_req));
    completed_reqs.clear();
  }

  // 2. VMO Request
  {
    server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
    size_t actual =
        client_->AddRequests(1, kVmoSize, fuchsia_hardware_usb_request::Buffer::Tag::kVmoId);
    ASSERT_EQ(actual, 1);

    std::optional<usb::FidlRequest> req = client_->GetRequest();
    ASSERT_TRUE(req.has_value());

    std::vector<uint8_t> test_data = {0x5, 0x6, 0x7, 0x8};
    req->CopyTo(0, test_data.data(), test_data.size(), client_->GetMapped());

    server_->fake_endpoint(kEpAddr).set_on_queue_requests([&](FakeUsbEndpoint& ep) {
      auto read_res = ep.ReadPendingRequestData();
      ASSERT_OK(read_res.status_value());
      EXPECT_BYTES_EQ(read_res.value().data(), test_data.data(), test_data.size());
      read_completion.Signal();
    });

    fidl::OneWayStatus res = client_->QueueRequest(std::move(*req));
    ASSERT_TRUE(res.ok(), "%s", res.FormatDescription().c_str());

    read_completion.Wait();
    read_completion.Reset();

    // Complete to clear it from server.
    server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, 0);
    event_completion.Wait();

    ASSERT_EQ(completed_reqs.size(), 1);
    usb::FidlRequest ret_req{std::move(completed_reqs[0].request().value())};
    client_->PutRequest(std::move(ret_req));
    server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
  }
}

TEST_F(UsbEndpointClientTest, FakeEndpointRegisterClientProvidedVmo) {
  const size_t page_size = zx_system_get_page_size();
  zx::vmo shared_vmo;
  ASSERT_OK(zx::vmo::create(page_size, 0, &shared_vmo));

  zx_info_handle_basic_t orig_info{};
  ASSERT_OK(
      shared_vmo.get_info(ZX_INFO_HANDLE_BASIC, &orig_info, sizeof(orig_info), nullptr, nullptr));

  const uint8_t pattern[] = {0x99, 0x88, 0x77, 0x66, 0x55};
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
  // Invalid: oversized `ZX_VMO_UNBOUNDED` VMO.
  vmo_info.emplace_back(
      std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(49).vmo(std::move(unbounded_vmo))));
  // Invalid: oversized `size`.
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

  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(static_cast<uint32_t>(vmo_info.size()));

  libsync::Completion reg_wait;
  zx::vmo returned_vmo;
  (*client_)
      ->RegisterVmos({std::move(vmo_info)})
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
        reg_wait.Signal();
      });
  reg_wait.Wait();
  ASSERT_TRUE(returned_vmo.is_valid());

  zx_info_handle_basic_t ret_info{};
  ASSERT_OK(
      returned_vmo.get_info(ZX_INFO_HANDLE_BASIC, &ret_info, sizeof(ret_info), nullptr, nullptr));
  EXPECT_EQ(ret_info.koid, orig_info.koid);

  libsync::Completion read_completion;
  libsync::Completion event_completion;
  set_on_completion([&](const std::vector<fuchsia_hardware_usb_endpoint::Completion>&) {
    event_completion.Signal();
  });

  server_->fake_endpoint(kEpAddr).set_on_queue_requests([&](FakeUsbEndpoint& ep) {
    auto complete = fit::defer([&] { read_completion.Signal(); });
    zx::result read_res = ep.ReadPendingRequestData();
    EXPECT_OK(read_res.status_value());
    if (read_res.is_ok()) {
      EXPECT_EQ(read_res->size(), sizeof(pattern));
      if (read_res->size() == sizeof(pattern)) {
        EXPECT_BYTES_EQ(read_res->data(), pattern, sizeof(pattern));
      }
    }
  });

  usb::FidlRequest req(usb::EndpointType::BULK);
  req.add_vmo_id(42, sizeof(pattern), 0);
  std::vector<fuchsia_hardware_usb_request::Request> f_reqs;
  f_reqs.push_back(req.take_request());
  fit::result<fidl::OneWayError> queue_res = (*client_)->QueueRequests({std::move(f_reqs)});
  ASSERT_TRUE(queue_res.is_ok(), "%s", queue_res.error_value().FormatDescription().c_str());

  read_completion.Wait();
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, 0);
  event_completion.Wait();

  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
  libsync::Completion unreg_wait;
  (*client_)->UnregisterVmos({{42}}).Then(
      [&](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::UnregisterVmos>& result) {
        EXPECT_TRUE(result.is_ok());
        if (result.is_ok()) {
          EXPECT_TRUE(result->failed_vmo_ids().empty());
        }
        unreg_wait.Signal();
      });
  unreg_wait.Wait();
}

TEST_F(UsbEndpointClientTest, QueueRequestsEmptyReturnsOk) {
  std::vector<usb::FidlRequest> empty_reqs;
  EXPECT_TRUE(client_->QueueRequests(std::move(empty_reqs)).ok());
  EXPECT_TRUE(
      client_->QueueRequests(fidl::VectorView<fuchsia_hardware_usb_request::wire::Request>{}).ok());
}

TEST_F(UsbEndpointClientTest, QueueRequestsUnboundRecyclesToPool) {
  struct StubDevice {
    void Complete(std::vector<fuchsia_hardware_usb_endpoint::Completion>) {}
  } stub;
  usb::EndpointClient<StubDevice> unbound(usb::EndpointType::BULK, &stub,
                                          std::mem_fn(&StubDevice::Complete));
  ASSERT_EQ(unbound.AddRequests(2, 16, fuchsia_hardware_usb_request::Buffer::Tag::kData), 2u);

  std::optional<usb::FidlRequest> req1 = unbound.GetRequest();
  ASSERT_TRUE(req1.has_value());
  EXPECT_FALSE(unbound.QueueRequest(std::move(*req1)).ok());
  EXPECT_TRUE(unbound.RequestsFull());

  std::vector<usb::FidlRequest> batch;
  batch.push_back(std::move(*unbound.GetRequest()));
  batch.push_back(std::move(*unbound.GetRequest()));
  EXPECT_TRUE(unbound.RequestsEmpty());
  EXPECT_FALSE(unbound.QueueRequests(std::move(batch)).ok());
  EXPECT_TRUE(unbound.RequestsFull());

  fidl::Arena arena;
  fidl::VectorView<fuchsia_hardware_usb_request::wire::Request> wire_reqs(arena, 1);
  wire_reqs[0] = fidl::ToWire(arena, unbound.GetRequest()->take_request());
  EXPECT_FALSE(unbound.QueueRequests(wire_reqs).ok());
  EXPECT_TRUE(unbound.RequestsFull());
}

TEST_F(UsbEndpointClientTest, QueueRequestsExceedingMaxRecyclesAll) {
  constexpr size_t kOverMax = fuchsia_hardware_usb_endpoint::kRequestMax + 1;
  ASSERT_EQ(client_->AddRequests(kOverMax, 16, fuchsia_hardware_usb_request::Buffer::Tag::kData),
            kOverMax);

  std::vector<usb::FidlRequest> batch;
  batch.reserve(kOverMax);
  for (size_t i = 0; i < kOverMax; ++i) {
    std::optional<usb::FidlRequest> req = client_->GetRequest();
    ASSERT_TRUE(req.has_value());
    batch.push_back(std::move(*req));
  }
  EXPECT_TRUE(client_->RequestsEmpty());

  fidl::OneWayStatus status = client_->QueueRequests(std::move(batch));
  EXPECT_FALSE(status.ok());
  EXPECT_TRUE(client_->RequestsFull());
  EXPECT_EQ(client_->GetInFlightCount(), 0u);
}

TEST_F(UsbEndpointClientTest, QueueRequestsAfterTeardownRecyclesVmoId) {
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32, fuchsia_hardware_usb_request::Buffer::Tag::kVmoId), 1u);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());
  const uint64_t expected_vmo_id = (*req)->data()->at(0).buffer()->vmo_id().value();

  client_->client().AsyncTeardown();
  libsync::Completion teardown_done;
  ASSERT_OK(async::PostTask(client_dispatcher(), [&]() { teardown_done.Signal(); }));
  teardown_done.Wait();

  fidl::OneWayStatus status = client_->QueueRequest(std::move(*req));
  EXPECT_FALSE(status.ok());
  EXPECT_STATUS(status.status(), ZX_ERR_CANCELED);
  EXPECT_TRUE(client_->RequestsFull());

  std::optional<usb::FidlRequest> recycled = client_->GetRequest();
  ASSERT_TRUE(recycled.has_value());
  EXPECT_EQ((*recycled)->data()->at(0).buffer()->vmo_id().value(), expected_vmo_id);
  client_->PutRequest(std::move(*recycled));
}

TEST_F(UsbEndpointClientTest, QueueFreeRequest) {
  // Empty pool returns ZX_ERR_SHOULD_WAIT without invoking callback.
  bool called = false;
  zx::result<> empty_res = client_->QueueFreeRequest([&](usb::FidlRequest&) {
    called = true;
    return zx::ok();
  });
  EXPECT_STATUS(empty_res.status_value(), ZX_ERR_SHOULD_WAIT);
  EXPECT_FALSE(called);
  EXPECT_STATUS(client_->QueueFreeRequest().status_value(), ZX_ERR_SHOULD_WAIT);

  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32, fuchsia_hardware_usb_request::Buffer::Tag::kVmoId), 1u);

  // Prepare error recycles the request back into the pool.
  zx::result<> prep_err = client_->QueueFreeRequest(
      [](usb::FidlRequest&) -> zx::result<> { return zx::error(ZX_ERR_BUFFER_TOO_SMALL); });
  EXPECT_STATUS(prep_err.status_value(), ZX_ERR_BUFFER_TOO_SMALL);
  EXPECT_TRUE(client_->RequestsFull());

  // Successful prepared send delivers payload and completes cleanly.
  libsync::Completion read_completion;
  libsync::Completion event_completion;
  const std::vector<uint8_t> payload = {0xaa, 0xbb, 0xcc, 0xdd};
  server_->fake_endpoint(kEpAddr).set_on_queue_requests([&](FakeUsbEndpoint& ep) {
    zx::result read_res = ep.ReadPendingRequestData();
    ASSERT_OK(read_res.status_value());
    EXPECT_BYTES_EQ(read_res->data(), payload.data(), payload.size());
    read_completion.Signal();
  });
  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    ASSERT_EQ(completions.size(), 1u);
    client_->PutRequest(usb::FidlRequest(std::move(*completions[0].request())));
    event_completion.Signal();
  });

  zx::result<> ok_res = client_->QueueFreeRequest([&](usb::FidlRequest& req) {
    req.clear_buffers();
    std::vector<size_t> copied =
        req.CopyTo(0, payload.data(), payload.size(), client_->GetMapped());
    EXPECT_EQ(copied.size(), 1u);
    req->data()->at(0).size(copied[0]);
    return zx::ok();
  });
  ASSERT_OK(ok_res.status_value());
  read_completion.Wait();
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, 0);
  event_completion.Wait();
  EXPECT_TRUE(client_->RequestsFull());

  // No-callback overload queues directly.
  read_completion.Reset();
  event_completion.Reset();
  server_->fake_endpoint(kEpAddr).set_on_queue_requests(
      [&](FakeUsbEndpoint&) { read_completion.Signal(); });
  ASSERT_OK(client_->QueueFreeRequest().status_value());
  read_completion.Wait();
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, 0);
  event_completion.Wait();
  EXPECT_TRUE(client_->RequestsFull());

  // Send failure after teardown recycles the request.
  client_->client().AsyncTeardown();
  libsync::Completion teardown_done;
  ASSERT_OK(async::PostTask(client_dispatcher(), [&]() { teardown_done.Signal(); }));
  teardown_done.Wait();

  zx::result<> send_err = client_->QueueFreeRequest();
  EXPECT_STATUS(send_err.status_value(), ZX_ERR_CANCELED);
  EXPECT_TRUE(client_->RequestsFull());
}

}  // namespace
