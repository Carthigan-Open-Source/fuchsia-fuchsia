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
#include <lib/zx/thread.h>
#include <lib/zx/vmo.h>

#include <atomic>
#include <cstring>
#include <limits>
#include <optional>
#include <thread>
#include <vector>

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
    std::function<void(FakeUsbEndpoint&, RegisterVmosRequest&, RegisterVmosCompleter::Sync&)> cb;
    {
      std::lock_guard<std::mutex> _(lock_);
      cb = on_register_vmos_;
    }
    if (cb) {
      cb(*this, request, completer);
      return;
    }
    ASSERT_TRUE(expected_register_vmos_ > 0);
    expected_register_vmos_ -= static_cast<uint32_t>(request.vmo_ids().size());
    fake_usb_endpoint::FakeEndpoint::RegisterVmos(request, completer);
  }

  void ExpectUnregisterVmos(uint32_t count) { expected_unregister_vmos_ += count; }
  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    std::function<void(FakeUsbEndpoint&, UnregisterVmosRequest&, UnregisterVmosCompleter::Sync&)>
        cb;
    {
      std::lock_guard<std::mutex> _(lock_);
      cb = on_unregister_vmos_;
    }
    if (cb) {
      cb(*this, request, completer);
      return;
    }
    ASSERT_TRUE(expected_unregister_vmos_ > 0);
    expected_unregister_vmos_ -= static_cast<uint32_t>(request.vmo_ids().size());
    fake_usb_endpoint::FakeEndpoint::UnregisterVmos(request, completer);
  }

  void DefaultRegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) {
    fake_usb_endpoint::FakeEndpoint::RegisterVmos(request, completer);
  }

  void DefaultUnregisterVmos(UnregisterVmosRequest& request,
                             UnregisterVmosCompleter::Sync& completer) {
    fake_usb_endpoint::FakeEndpoint::UnregisterVmos(request, completer);
  }

  bool EraseVmo(uint64_t vmo_id) {
    std::lock_guard<std::mutex> _(lock_);
    return vmos_.erase(vmo_id) > 0;
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    fake_usb_endpoint::FakeEndpoint::QueueRequests(request, completer);
    std::function<void(FakeUsbEndpoint&)> cb;
    {
      std::lock_guard<std::mutex> _(lock_);
      cb = on_queue_requests_;
    }
    if (cb) {
      cb(*this);
    }
  }

  void set_on_queue_requests(std::function<void(FakeUsbEndpoint&)> cb) {
    std::lock_guard<std::mutex> _(lock_);
    on_queue_requests_.swap(cb);
  }

  void set_on_register_vmos(
      std::function<void(FakeUsbEndpoint&, RegisterVmosRequest&, RegisterVmosCompleter::Sync&)>
          cb) {
    std::lock_guard<std::mutex> _(lock_);
    on_register_vmos_.swap(cb);
  }

  void set_on_unregister_vmos(
      std::function<void(FakeUsbEndpoint&, UnregisterVmosRequest&, UnregisterVmosCompleter::Sync&)>
          cb) {
    std::lock_guard<std::mutex> _(lock_);
    on_unregister_vmos_.swap(cb);
  }

 private:
  std::atomic_uint32_t expected_register_vmos_ = 0;
  std::atomic_uint32_t expected_unregister_vmos_ = 0;
  std::function<void(FakeUsbEndpoint&)> on_queue_requests_ __TA_GUARDED(lock_) = nullptr;
  std::function<void(FakeUsbEndpoint&, RegisterVmosRequest&, RegisterVmosCompleter::Sync&)>
      on_register_vmos_ __TA_GUARDED(lock_) = nullptr;
  std::function<void(FakeUsbEndpoint&, UnregisterVmosRequest&, UnregisterVmosCompleter::Sync&)>
      on_unregister_vmos_ __TA_GUARDED(lock_) = nullptr;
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
  // A request taken from the pool after AddRequests() registered and mapped its VMO.
  struct RegisteredRequest {
    usb::FidlRequest req;
    uint64_t vmo_id = 0;
    // The fake server's handle to the request's VMO.
    zx::vmo vmo;
  };

  // Registers one |vmo_size|-byte VMO through AddRequests() and takes its request from the pool.
  // |out| is a std::optional because usb::FidlRequest is not move-assignable.
  void AddRegisteredRequest(size_t vmo_size, std::optional<RegisteredRequest>* out);
  void RequestTest(size_t req_count);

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
  void ShutdownClient() { client_loop_.Shutdown(); }
  void ShutdownServer() { server_loop_.Shutdown(); }

 private:
  async::Loop client_loop_{&kAsyncLoopConfigNeverAttachToThread};
  async::Loop server_loop_{&kAsyncLoopConfigNeverAttachToThread};
};

void UsbEndpointClientTest::RequestTest(size_t req_count) {
  const size_t kVmoSize = 32;

  auto actual = client_->AddRequests(req_count, kVmoSize);
  EXPECT_EQ(actual, req_count);
  EXPECT_TRUE(client_->RequestsFull());

  std::vector<usb::FidlRequest> requests;
  size_t count = 0;
  while (auto req = client_->GetRequest()) {
    EXPECT_EQ(req->request().information()->Which(),
              fuchsia_hardware_usb_request::RequestInfo::Tag::kBulk);
    EXPECT_EQ(req->request().data()->size(), 1);
    EXPECT_TRUE(req->request().data()->at(0).vmo_id().has_value());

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
  RequestTest(kRequestCount);
}

TEST_F(UsbEndpointClientTest, DeleteFreeRequestsEmptyPoolSucceeds) {
  EXPECT_OK(client_->DeleteFreeRequests());
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_EQ(client_->GetInFlightCount(), 0u);
  EXPECT_TRUE(client_->RequestsFull());
  EXPECT_TRUE(client_->RequestsEmpty());
}

TEST_F(UsbEndpointClientTest, DeleteFreeRequestsDeletesAllFreeAndUpdatesTotalCount) {
  const size_t kVmoSize = 32;
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(3);
  ASSERT_EQ(client_->AddRequests(3, kVmoSize), 3u);
  EXPECT_EQ(client_->GetTotalCount(), 3u);
  EXPECT_TRUE(client_->RequestsFull());

  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(3);
  EXPECT_OK(client_->DeleteFreeRequests());
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_EQ(client_->GetInFlightCount(), 0u);
  EXPECT_TRUE(client_->RequestsFull());
  EXPECT_TRUE(client_->RequestsEmpty());

  // Verify the pool remains reusable after deleting all free requests.
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(2);
  ASSERT_EQ(client_->AddRequests(2, kVmoSize), 2u);
  EXPECT_EQ(client_->GetTotalCount(), 2u);
  EXPECT_TRUE(client_->RequestsFull());
  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(2);
}

TEST_F(UsbEndpointClientTest, DeleteFreeRequestsPreservesInFlightRequests) {
  const size_t kVmoSize = 32;
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(3);
  ASSERT_EQ(client_->AddRequests(3, kVmoSize), 3u);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());
  ASSERT_TRUE(client_->QueueRequest(std::move(*req)).ok());
  EXPECT_EQ(client_->GetInFlightCount(), 1u);

  // Only the 2 free requests should be deleted; the 1 in-flight stays intact.
  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(2);
  EXPECT_OK(client_->DeleteFreeRequests());
  EXPECT_EQ(client_->GetTotalCount(), 1u);
  EXPECT_EQ(client_->GetInFlightCount(), 1u);
  EXPECT_TRUE(client_->RequestsEmpty());
  EXPECT_FALSE(client_->GetRequest().has_value());
  EXPECT_FALSE(client_->RequestsFull());

  libsync::Completion completed;
  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    ASSERT_EQ(completions.size(), 1u);
    client_->PutRequest(usb::FidlRequest(std::move(*completions[0].request())));
    completed.Signal();
  });
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, 0);
  completed.Wait();

  EXPECT_EQ(client_->GetTotalCount(), 1u);
  EXPECT_EQ(client_->GetInFlightCount(), 0u);
  EXPECT_TRUE(client_->RequestsFull());
  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
}

TEST_F(UsbEndpointClientTest, Copy) {
  const size_t kVmoSize = 32;

  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  auto actual = client_->AddRequests(1, kVmoSize);
  EXPECT_EQ(actual, 1);
  EXPECT_TRUE(client_->RequestsFull());

  std::vector<usb::FidlRequest> requests;
  uint8_t in_buffer[] = {0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7};
  while (auto req = client_->GetRequest()) {
    auto res = req->CachedCopyTo(0, in_buffer, sizeof(in_buffer), client_->GetMapped());
    ASSERT_OK(res.status_value());
    EXPECT_EQ(res.value().size(), 1);
    EXPECT_EQ(res.value()[0], sizeof(in_buffer));
    requests.emplace_back(std::move(*req));
  }

  for (auto& req : requests) {
    uint8_t out_buffer[sizeof(in_buffer)] = {};
    auto res = req.CachedCopyFrom(0, out_buffer, sizeof(out_buffer), client_->GetMapped());
    ASSERT_OK(res.status_value());
    EXPECT_EQ(res.value().size(), 1);
    EXPECT_EQ(res.value()[0], sizeof(out_buffer));
    EXPECT_BYTES_EQ(out_buffer, in_buffer, sizeof(out_buffer));
  }

  // Put requests back in queue for teardown
  for (auto& req : requests) {
    client_->PutRequest(std::move(req));
  }
  EXPECT_TRUE(client_->RequestsFull());

  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
}

// Returns how many times |vmo| is currently mapped into any VMAR.
size_t NumMappings(const zx::vmo& vmo) {
  zx_info_vmo_t info = {};
  EXPECT_OK(vmo.get_info(ZX_INFO_VMO, &info, sizeof(info), nullptr, nullptr));
  return info.num_mappings;
}

// Writes |payload| through |mapped| and verifies that it lands in |vmo|, i.e. that the client's
// mapping of |vmo| is still live.
void ExpectWritableThroughMapping(const usb::MappedVmo& mapped, const zx::vmo& vmo,
                                  const std::vector<uint8_t>& payload) {
  ASSERT_GE(mapped.size, payload.size());
  memcpy(reinterpret_cast<void*>(mapped.addr), payload.data(), payload.size());
  std::vector<uint8_t> readback(payload.size());
  ASSERT_OK(vmo.read(readback.data(), 0, readback.size()));
  EXPECT_BYTES_EQ(readback.data(), payload.data(), payload.size());
}

// Resolves |vmo_id| through |client|.GetMapped(), as the usb::FidlRequest copy helpers do. The
// returned usb::MappedVmo must keep the VMO mapped until it is released.
std::optional<usb::MappedVmo> ResolveMapping(usb::internal::EndpointClientBase& client,
                                             uint64_t vmo_id) {
  zx::result<usb::MappedVmo> mapped = client.GetMapped()(vmo_id);
  if (mapped.is_error()) {
    return std::nullopt;
  }
  return std::move(mapped.value());
}

void UsbEndpointClientTest::AddRegisteredRequest(size_t vmo_size,
                                                 std::optional<RegisteredRequest>* out) {
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, vmo_size), 1u);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());
  const uint64_t vmo_id = (*req)->data()->at(0).vmo_id().value();
  zx::result<zx::vmo> vmo = server_->fake_endpoint(kEpAddr).GetVmo(vmo_id);
  ASSERT_OK(vmo.status_value());

  out->emplace(RegisteredRequest{
      .req = std::move(*req),
      .vmo_id = vmo_id,
      .vmo = std::move(*vmo),
  });
}

// A usb::MappedVmo from GetMapped() keeps its VMO mapped after Close() drops the client's own
// reference to the mapping, and releasing it unmaps the VMO.
TEST_F(UsbEndpointClientTest, MappedVmoOwnerOutlivesClose) {
  constexpr size_t kVmoSize = 32;
  std::optional<RegisteredRequest> reg;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &reg));

  std::optional<usb::MappedVmo> mapped = ResolveMapping(*client_, reg->vmo_id);
  ASSERT_TRUE(mapped.has_value());
  EXPECT_EQ(mapped->size, kVmoSize);
  EXPECT_EQ(NumMappings(reg->vmo), 1u);

  // Close() unmaps free requests, dropping the client's own reference to the mapping.
  client_->PutRequest(std::move(reg->req));
  EXPECT_OK(client_->Close());
  EXPECT_STATUS(client_->GetMapped()(reg->vmo_id).status_value(), ZX_ERR_NOT_FOUND);

  // |mapped| still holds the mapping, so it remains accessible.
  EXPECT_EQ(NumMappings(reg->vmo), 1u);
  ASSERT_NO_FATAL_FAILURE(
      ExpectWritableThroughMapping(*mapped, reg->vmo, {0xde, 0xad, 0xbe, 0xef}));

  // Releasing the last reference unmaps the VMO.
  mapped.reset();
  EXPECT_EQ(NumMappings(reg->vmo), 0u);
}

// usb::MappedVmos from GetMapped() keep their VMOs mapped after the EndpointClient that returned
// them is destroyed, for both pooled and in-flight requests, and releasing them unmaps the VMOs.
TEST_F(UsbEndpointClientTest, MappedVmoOwnerOutlivesClientDestruction) {
  constexpr size_t kVmoSize = 32;
  std::optional<RegisteredRequest> pooled;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &pooled));
  std::optional<RegisteredRequest> in_flight;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &in_flight));

  std::optional<usb::MappedVmo> pooled_mapped = ResolveMapping(*client_, pooled->vmo_id);
  std::optional<usb::MappedVmo> in_flight_mapped = ResolveMapping(*client_, in_flight->vmo_id);
  ASSERT_TRUE(pooled_mapped.has_value());
  ASSERT_TRUE(in_flight_mapped.has_value());

  // Destroying the client deletes (and unregisters) the pooled request and drops the client's
  // references to both mappings, including the one still used by the in-flight request.
  client_->PutRequest(std::move(pooled->req));
  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
  client_.reset();

  EXPECT_EQ(NumMappings(pooled->vmo), 1u);
  EXPECT_EQ(NumMappings(in_flight->vmo), 1u);
  ASSERT_NO_FATAL_FAILURE(
      ExpectWritableThroughMapping(*pooled_mapped, pooled->vmo, {0x01, 0x23, 0x45, 0x67}));
  ASSERT_NO_FATAL_FAILURE(
      ExpectWritableThroughMapping(*in_flight_mapped, in_flight->vmo, {0x76, 0x54, 0x32, 0x10}));

  pooled_mapped.reset();
  in_flight_mapped.reset();
  EXPECT_EQ(NumMappings(pooled->vmo), 0u);
  EXPECT_EQ(NumMappings(in_flight->vmo), 0u);
}

// Re-Init() without Close() drops the client's reference to the prior binding's mappings, but a
// usb::MappedVmo from GetMapped() keeps its VMO mapped until it is released.
TEST_F(UsbEndpointClientTest, MappedVmoOwnerOutlivesReinit) {
  constexpr size_t kVmoSize = 32;
  std::optional<RegisteredRequest> reg;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &reg));

  std::optional<usb::MappedVmo> mapped = ResolveMapping(*client_, reg->vmo_id);
  ASSERT_TRUE(mapped.has_value());
  client_->PutRequest(std::move(reg->req));

  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  // Re-Init() unmaps the free requests of the prior binding.
  ASSERT_OK(client_->Init(std::move(endpoints.client), client_dispatcher()));
  EXPECT_STATUS(client_->GetMapped()(reg->vmo_id).status_value(), ZX_ERR_NOT_FOUND);

  EXPECT_EQ(NumMappings(reg->vmo), 1u);
  ASSERT_NO_FATAL_FAILURE(
      ExpectWritableThroughMapping(*mapped, reg->vmo, {0x24, 0x68, 0xac, 0xe0}));

  mapped.reset();
  EXPECT_EQ(NumMappings(reg->vmo), 0u);

  EXPECT_OK(client_->Close());
  second_server_loop.Shutdown();
}

// DeleteRequest() defers unmapping a VMO until outstanding usb::MappedVmo owners are released.
TEST_F(UsbEndpointClientTest, MappedVmoOwnerOutlivesDeleteRequest) {
  constexpr size_t kVmoSize = 32;
  std::optional<RegisteredRequest> reg;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &reg));

  std::optional<usb::MappedVmo> mapped = ResolveMapping(*client_, reg->vmo_id);
  ASSERT_TRUE(mapped.has_value());

  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
  usb::EndpointClient<UsbEndpointClientTest>* ep = client_.get();
  {
    std::scoped_lock lock(ep->mutex());
    EXPECT_OK(ep->DeleteRequest(std::move(reg->req)));
  }
  EXPECT_STATUS(ep->GetMapped()(reg->vmo_id).status_value(), ZX_ERR_NOT_FOUND);

  EXPECT_EQ(NumMappings(reg->vmo), 1u);
  ASSERT_NO_FATAL_FAILURE(
      ExpectWritableThroughMapping(*mapped, reg->vmo, {0x89, 0xab, 0xcd, 0xef}));

  mapped.reset();
  EXPECT_EQ(NumMappings(reg->vmo), 0u);
}

// GetMappedRegion() returns an owning mapping of a request region, shifted by the region's offset,
// or std::nullopt for regions it cannot resolve. The returned mapping outlives Close() until it is
// released, while lookups after Close() fail.
TEST_F(UsbEndpointClientTest, GetMappedRegion) {
  constexpr size_t kVmoSize = 32;
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, kVmoSize), 1u);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());
  const uint64_t vmo_id = (*req)->data()->at(0).vmo_id().value();
  zx::result<zx::vmo> vmo = server_->fake_endpoint(kEpAddr).GetVmo(vmo_id);
  ASSERT_OK(vmo.status_value());

  // Builds a single-region request for |vmo_id| at |offset|.
  auto region_at = [vmo_id](uint64_t offset) {
    fuchsia_hardware_usb_request::Request request;
    request.data().emplace().emplace_back().vmo_id(vmo_id).offset(offset);
    return request;
  };

  // Out-of-range indices, missing data or vmo_id, and unknown VMO IDs are not resolved.
  EXPECT_FALSE(client_->GetMappedRegion(req->request(), 1).has_value());
  EXPECT_FALSE(client_->GetMappedRegion(fuchsia_hardware_usb_request::Request{}, 0).has_value());
  fuchsia_hardware_usb_request::Request no_vmo_id;
  no_vmo_id.data().emplace().emplace_back();
  EXPECT_FALSE(client_->GetMappedRegion(no_vmo_id, 0).has_value());
  fuchsia_hardware_usb_request::Request unknown_vmo;
  unknown_vmo.data().emplace().emplace_back().vmo_id(vmo_id + 1000);
  EXPECT_FALSE(client_->GetMappedRegion(unknown_vmo, 0).has_value());

  // Offsets at or beyond the end of the VMO are not resolved.
  EXPECT_FALSE(client_->GetMappedRegion(region_at(kVmoSize), 0).has_value());
  EXPECT_FALSE(client_->GetMappedRegion(region_at(UINT64_MAX), 0).has_value());

  std::optional<usb::MappedVmo> mapped = client_->GetMappedRegion(req->request(), 0);
  ASSERT_TRUE(mapped.has_value());
  EXPECT_EQ(mapped->size, kVmoSize);
  ASSERT_TRUE(mapped->owner != nullptr);

  // A non-zero offset shifts the address and shrinks the size by the offset.
  {
    constexpr size_t kOffset = 8;
    std::optional<usb::MappedVmo> region = client_->GetMappedRegion(region_at(kOffset), 0);
    ASSERT_TRUE(region.has_value());
    EXPECT_EQ(region->addr, mapped->addr + kOffset);
    EXPECT_EQ(region->size, kVmoSize - kOffset);
    EXPECT_TRUE(region->owner != nullptr);

    const std::vector<uint8_t> payload = {0x02, 0x46, 0x8a, 0xce};
    memcpy(reinterpret_cast<void*>(region->addr), payload.data(), payload.size());
    std::vector<uint8_t> readback(payload.size());
    ASSERT_OK(vmo->read(readback.data(), kOffset, readback.size()));
    EXPECT_BYTES_EQ(readback.data(), payload.data(), payload.size());

    std::optional<usb::MappedVmo> last_byte = client_->GetMappedRegion(region_at(kVmoSize - 1), 0);
    ASSERT_TRUE(last_byte.has_value());
    EXPECT_EQ(last_byte->addr, mapped->addr + kVmoSize - 1);
    EXPECT_EQ(last_byte->size, 1u);
  }

  client_->PutRequest(std::move(*req));
  EXPECT_OK(client_->Close());
  EXPECT_FALSE(client_->GetMappedRegion(region_at(0), 0).has_value());
  EXPECT_EQ(NumMappings(*vmo), 1u);
  ASSERT_NO_FATAL_FAILURE(ExpectWritableThroughMapping(*mapped, *vmo, {0x13, 0x57, 0x9b, 0xdf}));

  mapped.reset();
  EXPECT_EQ(NumMappings(*vmo), 0u);
}

// Races FidlRequest copies against Close() unmapping the same VMO. A wrapper around a copy of a
// pooled request keeps copying through GetMapped() while Close() drops the pooled request's
// mapping. Each copy must either complete against a still-mapped VMO or fail cleanly once the
// mapping is gone; it must never fault on a VMO that was unmapped mid-copy.
TEST_F(UsbEndpointClientTest, ConcurrentCopyDuringCloseDoesNotFault) {
  // Large enough that each copy spends a while inside memcpy, widening the race window.
  constexpr size_t kVmoSize = 256 * 1024;
  std::optional<RegisteredRequest> reg;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &reg));

  // |shadow| refers to the same VMO as the pooled request, as a completed or stale request
  // wrapper would.
  usb::FidlRequest shadow(reg->req.request());
  client_->PutRequest(std::move(reg->req));

  const usb::FidlRequest::get_mapped_func_t get_mapped = client_->GetMapped();
  libsync::Completion first_copy_done;
  std::atomic_bool stop = false;
  std::atomic_bool data_mismatch = false;
  std::atomic<size_t> completed_copies = 0;
  std::thread copier([&] {
    std::vector<uint8_t> src(kVmoSize, 0x5a);
    std::vector<uint8_t> dst(kVmoSize);
    while (!stop.load()) {
      std::vector<size_t> written = shadow.CopyTo(0, src.data(), src.size(), get_mapped);
      std::vector<size_t> read = shadow.CopyFrom(0, dst.data(), dst.size(), get_mapped);
      if (written.size() == 1 && written[0] == kVmoSize && read.size() == 1 &&
          read[0] == kVmoSize) {
        if (dst != src) {
          data_mismatch.store(true);
        }
        completed_copies++;
      }
      first_copy_done.Signal();
      if (written.size() != 1 || written[0] == 0) {
        // Close() removed the mapping.
        break;
      }
    }
  });
  auto join_copier = fit::defer([&] {
    stop.store(true);
    if (copier.joinable()) {
      copier.join();
    }
  });

  first_copy_done.Wait();
  EXPECT_OK(client_->Close());
  stop.store(true);
  copier.join();

  EXPECT_GT(completed_copies.load(), 0u);
  EXPECT_FALSE(data_mismatch.load());
  EXPECT_STATUS(client_->GetMapped()(reg->vmo_id).status_value(), ZX_ERR_NOT_FOUND);
  // The copier released its last usb::MappedVmo before exiting, so the VMO is now unmapped.
  EXPECT_EQ(NumMappings(reg->vmo), 0u);
}

// Makes the race above deterministic: Close() unmaps the pooled request's VMO after
// FidlRequest::CachedCopyTo() has resolved the mapping through GetMapped() but before it copies
// into it and flushes the cache. Both the copy and the cache flush must still access a live
// mapping, which the cached usb::MappedVmo keeps alive until CachedCopyTo() returns.
TEST_F(UsbEndpointClientTest, CloseBetweenGetMappedAndCopyDoesNotFault) {
  constexpr size_t kVmoSize = 32;
  std::optional<RegisteredRequest> reg;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &reg));

  // |shadow| refers to the same VMO as the pooled request, as a completed or stale request
  // wrapper would.
  usb::FidlRequest shadow(reg->req.request());
  client_->PutRequest(std::move(reg->req));

  const usb::FidlRequest::get_mapped_func_t get_mapped = client_->GetMapped();
  bool closed = false;
  const usb::FidlRequest::get_mapped_func_t get_mapped_then_close =
      [&](fuchsia_hardware_usb_request::VmoId id) {
        zx::result<usb::MappedVmo> mapped = get_mapped(id);
        if (!closed) {
          EXPECT_OK(client_->Close());
          closed = true;
        }
        return mapped;
      };

  const std::vector<uint8_t> payload = {0xfe, 0xed, 0xfa, 0xce};
  zx::result<std::vector<size_t>> copied =
      shadow.CachedCopyTo(0, payload.data(), payload.size(), get_mapped_then_close);
  EXPECT_TRUE(closed);
  ASSERT_OK(copied.status_value());
  ASSERT_EQ(copied->size(), 1u);
  EXPECT_EQ((*copied)[0], payload.size());

  std::vector<uint8_t> readback(payload.size());
  ASSERT_OK(reg->vmo.read(readback.data(), 0, readback.size()));
  EXPECT_BYTES_EQ(readback.data(), payload.data(), payload.size());
  // CachedCopyTo() released the last reference to the mapping before returning.
  EXPECT_EQ(NumMappings(reg->vmo), 0u);
}

TEST_F(UsbEndpointClientTest, RxRequests) {
  const size_t kVmoSize = 32;

  // Add a VMO request.
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  size_t actual_vmo = client_->AddRequests(1, kVmoSize);
  ASSERT_EQ(actual_vmo, 1);

  std::optional<usb::FidlRequest> req_vmo = client_->GetRequest();
  ASSERT_TRUE(req_vmo.has_value());

  std::vector<usb::FidlRequest> f_reqs;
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

  std::vector<uint8_t> test_data2 = {0x10, 0x11, 0x12, 0x13, 0x14, 0x15};

  // Complete VMO request.
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, test_data2);
  completion.Wait();

  ASSERT_EQ(completed_reqs.size(), 1);
  {
    EXPECT_EQ(completed_reqs[0].transfer_size(), test_data2.size());
    usb::FidlRequest ret_req{std::move(completed_reqs[0].request().value())};
    std::vector<uint8_t> read_buf(test_data2.size());
    auto res = ret_req.CachedCopyFrom(0, read_buf.data(), read_buf.size(), client_->GetMapped());
    ASSERT_OK(res.status_value());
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

  // VMO Request
  {
    server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
    size_t actual = client_->AddRequests(1, kVmoSize);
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
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(2);
  ASSERT_EQ(client_->AddRequests(2, 16), 2u);

  std::optional<usb::FidlRequest> req1 = client_->GetRequest();
  std::optional<usb::FidlRequest> req2 = client_->GetRequest();
  ASSERT_TRUE(req1.has_value());
  ASSERT_TRUE(req2.has_value());
  const uint64_t id1 = (*req1)->data()->at(0).vmo_id().value();
  EXPECT_TRUE(client_->RequestsEmpty());

  client_->client().AsyncTeardown();
  libsync::Completion teardown_done;
  ASSERT_OK(async::PostTask(client_dispatcher(), [&]() { teardown_done.Signal(); }));
  teardown_done.Wait();

  EXPECT_FALSE(client_->QueueRequest(std::move(*req1)).ok());
  std::optional<usb::FidlRequest> recycled1 = client_->GetRequest();
  ASSERT_TRUE(recycled1.has_value());
  EXPECT_EQ((*recycled1)->data()->at(0).vmo_id().value(), id1);
  EXPECT_TRUE(client_->RequestsEmpty());

  std::vector<usb::FidlRequest> batch;
  batch.push_back(std::move(*recycled1));
  batch.push_back(std::move(*req2));
  EXPECT_FALSE(client_->QueueRequests(std::move(batch)).ok());
  std::optional<usb::FidlRequest> wire_src = client_->GetRequest();
  ASSERT_TRUE(wire_src.has_value());
  std::optional<usb::FidlRequest> keep = client_->GetRequest();
  ASSERT_TRUE(keep.has_value());
  EXPECT_TRUE(client_->RequestsEmpty());

  fidl::Arena arena;
  fidl::VectorView<fuchsia_hardware_usb_request::wire::Request> wire_reqs(arena, 1);
  wire_reqs[0] = fidl::ToWire(arena, wire_src->take_request());
  EXPECT_FALSE(client_->QueueRequests(wire_reqs).ok());
  client_->PutRequest(std::move(*keep));
  EXPECT_TRUE(client_->RequestsFull());
}

TEST_F(UsbEndpointClientTest, QueueRequestsExceedingMaxRecyclesAll) {
  constexpr size_t kOverMax = fuchsia_hardware_usb_endpoint::kRequestMax + 1;
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(kOverMax);
  ASSERT_EQ(client_->AddRequests(fuchsia_hardware_usb_endpoint::kRequestMax, 16),
            fuchsia_hardware_usb_endpoint::kRequestMax);
  ASSERT_EQ(client_->AddRequests(1, 16), 1u);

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
  // QueueRequests() exceeding kRequestMax triggers an asynchronous FIDL encode-error unbind.
  // Close() deterministically drains and unmaps free requests so TearDown() does not race
  // UnregisterVmos() against that unbind.
  EXPECT_OK(client_->Close());
}

TEST_F(UsbEndpointClientTest, QueueRequestsAfterTeardownRecyclesVmoId) {
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32), 1u);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());
  const uint64_t expected_vmo_id = (*req)->data()->at(0).vmo_id().value();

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
  EXPECT_EQ((*recycled)->data()->at(0).vmo_id().value(), expected_vmo_id);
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
  ASSERT_EQ(client_->AddRequests(1, 32), 1u);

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

// Polls until `thread` enters `ZX_THREAD_STATE_BLOCKED_FUTEX` (waiting in
// `WaitForInFlightCallbacks`), or fails immediately if `unexpected_progress` becomes true or the
// thread exits.
void WaitForThreadBlockedOnFutex(const zx::thread& thread,
                                 const std::atomic_bool& unexpected_progress) {
  ASSERT_TRUE(thread.is_valid());
  while (true) {
    ASSERT_FALSE(unexpected_progress.load());
    zx_info_thread_t info = {};
    ASSERT_OK(thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr));
    if (info.state == ZX_THREAD_STATE_BLOCKED_FUTEX) {
      return;
    }
    ASSERT_NE(info.state, ZX_THREAD_STATE_DEAD);
    std::this_thread::yield();
  }
}

TEST_F(UsbEndpointClientTest, ConcurrentDestructionDuringOnCompletion) {
  constexpr size_t kVmoSize = 32;
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, kVmoSize), 1u);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());

  std::vector<fuchsia_hardware_usb_request::Request> f_reqs;
  f_reqs.push_back(req.value().take_request());
  fit::result<fidl::OneWayError> res = (*client_)->QueueRequests(
      fuchsia_hardware_usb_endpoint::EndpointQueueRequestsRequest{std::move(f_reqs)});
  ASSERT_TRUE(res.is_ok(), "%s", res.error_value().FormatDescription().c_str());

  const std::vector<uint8_t> kPayload = {0x0a, 0x0b, 0x0c, 0x0d};
  libsync::Completion completion_started;
  libsync::Completion allow_finish;
  std::atomic_bool destroy_completed = false;
  std::atomic_bool copy_ok = false;

  // Capture raw pointer so the callback doesn't race on std::unique_ptr::reset() nulling |client_|
  // prior to invoking ~EndpointClient().
  usb::EndpointClient<UsbEndpointClientTest>* ep = client_.get();
  set_on_completion([&, ep](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    completion_started.Signal();
    allow_finish.Wait();
    EXPECT_FALSE(destroy_completed.load());
    ASSERT_EQ(completions.size(), 1u);
    ASSERT_TRUE(completions[0].request().has_value());
    usb::FidlRequest completed_req(std::move(completions[0].request().value()));
    std::vector<uint8_t> read_buf(kPayload.size());
    std::vector<size_t> actual =
        completed_req.CopyFrom(0, read_buf.data(), read_buf.size(), ep->GetMapped());
    copy_ok.store(actual.size() == 1u && actual[0] == kPayload.size() && read_buf == kPayload);
    ep->PutRequest(std::move(completed_req));
  });

  server_->fake_endpoint(kEpAddr).ExpectUnregisterVmos(1);
  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, kPayload);
  completion_started.Wait();

  libsync::Completion destroy_started;
  zx::thread destroy_thread_handle;
  std::thread destroy_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &destroy_thread_handle));
    destroy_started.Signal();
    client_.reset();
    destroy_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_finish.Signal();
    if (destroy_thread.joinable()) {
      destroy_thread.join();
    }
  });
  destroy_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(destroy_thread_handle, destroy_completed));
  EXPECT_FALSE(destroy_completed.load());

  allow_finish.Signal();
  destroy_thread.join();
  EXPECT_TRUE(destroy_completed.load());
  EXPECT_TRUE(copy_ok.load());
}

TEST_F(UsbEndpointClientTest, ConcurrentCloseDuringOnCompletion) {
  constexpr size_t kVmoSize = 32;
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, kVmoSize), 1u);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());

  fidl::OneWayStatus res = client_->QueueRequest(std::move(*req));
  ASSERT_TRUE(res.ok(), "%s", res.FormatDescription().c_str());

  const std::vector<uint8_t> kPayload = {0x11, 0x22, 0x33, 0x44};
  libsync::Completion completion_started;
  libsync::Completion allow_finish;
  std::atomic_bool close_completed = false;
  std::atomic_bool copy_ok = false;

  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    completion_started.Signal();
    allow_finish.Wait();
    EXPECT_FALSE(close_completed.load());
    ASSERT_EQ(completions.size(), 1u);
    ASSERT_TRUE(completions[0].request().has_value());
    usb::FidlRequest completed_req(std::move(completions[0].request().value()));
    std::vector<uint8_t> read_buf(kPayload.size());
    std::vector<size_t> actual =
        completed_req.CopyFrom(0, read_buf.data(), read_buf.size(), client_->GetMapped());
    copy_ok.store(actual.size() == 1u && actual[0] == kPayload.size() && read_buf == kPayload);
    client_->PutRequest(std::move(completed_req));
  });

  server_->fake_endpoint(kEpAddr).RequestComplete(ZX_OK, kPayload);
  completion_started.Wait();

  libsync::Completion close_started;
  zx::thread close_thread_handle;
  std::atomic<zx_status_t> close_status = ZX_ERR_INTERNAL;
  std::thread close_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &close_thread_handle));
    close_started.Signal();
    close_status.store(client_->Close());
    close_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_finish.Signal();
    if (close_thread.joinable()) {
      close_thread.join();
    }
  });
  close_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(close_thread_handle, close_completed));
  EXPECT_FALSE(close_completed.load());

  allow_finish.Signal();
  close_thread.join();
  EXPECT_TRUE(close_completed.load());
  EXPECT_OK(close_status.load());
  EXPECT_TRUE(copy_ok.load());
}

TEST_F(UsbEndpointClientTest, ConcurrentCloseDuringOnUnbind) {
  libsync::Completion unbind_started;
  libsync::Completion allow_finish;
  std::atomic_bool close_completed = false;

  client_->SetOnUnbind([&] {
    unbind_started.Signal();
    allow_finish.Wait();
    EXPECT_FALSE(close_completed.load());
  });

  ShutdownServer();
  unbind_started.Wait();

  libsync::Completion close_started;
  zx::thread close_thread_handle;
  std::atomic<zx_status_t> close_status = ZX_ERR_INTERNAL;
  std::thread close_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &close_thread_handle));
    close_started.Signal();
    close_status.store(client_->Close());
    close_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_finish.Signal();
    if (close_thread.joinable()) {
      close_thread.join();
    }
  });
  close_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(close_thread_handle, close_completed));
  EXPECT_FALSE(close_completed.load());

  allow_finish.Signal();
  close_thread.join();
  EXPECT_TRUE(close_completed.load());
  EXPECT_OK(close_status.load());
}

TEST_F(UsbEndpointClientTest, ConcurrentDestructionDuringOnUnbind) {
  libsync::Completion unbind_started;
  libsync::Completion allow_finish;
  std::atomic_bool destroy_completed = false;

  client_->SetOnUnbind([&] {
    unbind_started.Signal();
    allow_finish.Wait();
    EXPECT_FALSE(destroy_completed.load());
  });

  ShutdownServer();
  unbind_started.Wait();

  libsync::Completion destroy_started;
  zx::thread destroy_thread_handle;
  std::thread destroy_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &destroy_thread_handle));
    destroy_started.Signal();
    client_.reset();
    destroy_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_finish.Signal();
    if (destroy_thread.joinable()) {
      destroy_thread.join();
    }
  });
  destroy_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(destroy_thread_handle, destroy_completed));
  EXPECT_FALSE(destroy_completed.load());

  allow_finish.Signal();
  destroy_thread.join();
  EXPECT_TRUE(destroy_completed.load());
}

TEST_F(UsbEndpointClientTest, ReentrantSetOnUnbindAndCloseInOnUnbind) {
  libsync::Completion unbound;
  client_->SetOnUnbind([&] {
    client_->SetOnUnbind(nullptr);
    EXPECT_OK(client_->Close());
    unbound.Signal();
  });

  ShutdownServer();
  unbound.Wait();
}

TEST_F(UsbEndpointClientTest, DestroyBeforePeerCloseDoesNotInvokeOnUnbind) {
  std::atomic_bool unbind_called = false;
  client_->SetOnUnbind([&] { unbind_called.store(true); });

  client_.reset();
  ShutdownServer();
  ShutdownClient();
  EXPECT_FALSE(unbind_called.load());
}

TEST_F(UsbEndpointClientTest, CloseBeforeInitSucceeds) {
  struct DummyDevice {
    void Complete(std::vector<fuchsia_hardware_usb_endpoint::Completion>) {}
  } dummy;

  usb::EndpointClient<DummyDevice> uninitialized_client(usb::EndpointType::BULK, &dummy,
                                                        std::mem_fn(&DummyDevice::Complete));
  EXPECT_STATUS(
      uninitialized_client.Init(fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint>{},
                                client_dispatcher()),
      ZX_ERR_INVALID_ARGS);
  EXPECT_OK(uninitialized_client.Close());
  EXPECT_OK(uninitialized_client.Close());
}

TEST_F(UsbEndpointClientTest, ConcurrentCloseCalls) {
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32), 1u);

  libsync::Completion start;
  std::atomic<zx_status_t> status1 = ZX_ERR_INTERNAL;
  std::atomic<zx_status_t> status2 = ZX_ERR_INTERNAL;

  std::thread t1([&] {
    start.Wait();
    status1.store(client_->Close());
  });
  std::thread t2([&] {
    start.Wait();
    status2.store(client_->Close());
  });

  start.Signal();
  t1.join();
  t2.join();

  EXPECT_OK(status1.load());
  EXPECT_OK(status2.load());
}

TEST_F(UsbEndpointClientTest, ReinitAfterCloseDeliversCallbacksAndUnbindInfo) {
  // Close the initial binding; Init() clears the prior FIDL client automatically.
  EXPECT_OK(client_->Close());

  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  ASSERT_OK(client_->Init(std::move(endpoints.client), client_dispatcher()));

  // Verify OnCompletion callbacks work on the new binding.
  second_ep.ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32), 1u);
  libsync::Completion request_completed;
  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    ASSERT_EQ(completions.size(), 1u);
    client_->PutRequest(usb::FidlRequest(std::move(*completions[0].request())));
    request_completed.Signal();
  });
  ASSERT_OK(client_->QueueFreeRequest().status_value());
  second_ep.RequestComplete(ZX_OK, 0);
  request_completed.Wait();

  // Register an UnbindInfo callback on the new binding.
  libsync::Completion unbound;
  std::atomic<zx_status_t> unbind_status = ZX_OK;
  auto close_client = fit::defer([&] { client_->Close(); });
  client_->SetOnUnbind([&](fidl::UnbindInfo info) {
    unbind_status.store(info.status());
    unbound.Signal();
  });

  // Closing the old server must not trigger the new binding's unbind callback.
  ShutdownServer();
  libsync::Completion client_drained;
  ASSERT_OK(async::PostTask(client_dispatcher(), [&]() { client_drained.Signal(); }));
  client_drained.Wait();
  EXPECT_FALSE(unbound.signaled());

  // Disconnecting the new server delivers ZX_ERR_CANCELED to the UnbindInfo callback.
  second_ep.Disconnect();
  unbound.Wait();
  EXPECT_STATUS(unbind_status.load(), ZX_ERR_CANCELED);

  // Close() on the second binding succeeds cleanly and tears down the rebound client.
  EXPECT_OK(client_->Close());
  second_server_loop.Shutdown();
}

TEST_F(UsbEndpointClientTest, SetOnUnbindBetweenCloseAndReinitIsPreserved) {
  EXPECT_OK(client_->Close());

  libsync::Completion unbound;
  std::atomic<zx_status_t> unbind_status = ZX_OK;
  auto close_client = fit::defer([&] { client_->Close(); });
  client_->SetOnUnbind([&](fidl::UnbindInfo info) {
    unbind_status.store(info.status());
    unbound.Signal();
  });

  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  ASSERT_OK(client_->Init(std::move(endpoints.client), client_dispatcher()));

  second_ep.Disconnect();
  unbound.Wait();
  EXPECT_STATUS(unbind_status.load(), ZX_ERR_CANCELED);
  EXPECT_OK(client_->Close());
  second_server_loop.Shutdown();
}

TEST_F(UsbEndpointClientTest, ReinitWithoutCloseDrainsStaleRequests) {
  server_->fake_endpoint(kEpAddr).ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32), 1u);
  EXPECT_EQ(client_->GetTotalCount(), 1u);

  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  // Re-Init without calling Close() drains and unmaps stale free requests from the prior binding.
  ASSERT_OK(client_->Init(std::move(endpoints.client), client_dispatcher()));
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_TRUE(client_->RequestsEmpty());

  // Fresh VMO requests work on the rebound endpoint.
  second_ep.ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32), 1u);
  libsync::Completion completed;
  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    ASSERT_EQ(completions.size(), 1u);
    client_->PutRequest(usb::FidlRequest(std::move(*completions[0].request())));
    completed.Signal();
  });
  ASSERT_OK(client_->QueueFreeRequest().status_value());
  second_ep.RequestComplete(ZX_OK, 0);
  completed.Wait();

  EXPECT_OK(client_->Close());
  second_server_loop.Shutdown();
}

TEST_F(UsbEndpointClientTest, DestroyDuringReentrantInitInOnUnbindBlocksUntilCallbackReturns) {
  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  libsync::Completion reinit_done;
  libsync::Completion allow_finish;
  std::atomic_bool destroy_completed = false;

  usb::EndpointClient<UsbEndpointClientTest>* ep = client_.get();
  client_->SetOnUnbind([&, ep, client_end = std::move(endpoints.client)] mutable {
    EXPECT_OK(ep->Init(std::move(client_end), client_dispatcher()));
    reinit_done.Signal();
    allow_finish.Wait();
    EXPECT_FALSE(destroy_completed.load());
  });

  ShutdownServer();
  reinit_done.Wait();

  libsync::Completion destroy_started;
  zx::thread destroy_thread_handle;
  std::thread destroy_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &destroy_thread_handle));
    destroy_started.Signal();
    client_.reset();
    destroy_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_finish.Signal();
    if (destroy_thread.joinable()) {
      destroy_thread.join();
    }
  });
  destroy_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(destroy_thread_handle, destroy_completed));
  EXPECT_FALSE(destroy_completed.load());

  allow_finish.Signal();
  destroy_thread.join();
  EXPECT_TRUE(destroy_completed.load());
  second_server_loop.Shutdown();
}

TEST_F(UsbEndpointClientTest, ReentrantInitDuringDestructorWaitFails) {
  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  auto shutdown_second_server = fit::defer([&] { second_server_loop.Shutdown(); });
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  libsync::Completion unbind_started;
  libsync::Completion allow_reinit;
  std::atomic_bool destroy_completed = false;
  std::atomic<zx_status_t> reinit_status = ZX_OK;

  usb::EndpointClient<UsbEndpointClientTest>* ep = client_.get();
  client_->SetOnUnbind([&, ep, client_end = std::move(endpoints.client)] mutable {
    unbind_started.Signal();
    allow_reinit.Wait();
    reinit_status.store(ep->Init(std::move(client_end), client_dispatcher()));
    EXPECT_FALSE(destroy_completed.load());
  });

  ShutdownServer();
  unbind_started.Wait();

  libsync::Completion destroy_started;
  zx::thread destroy_thread_handle;
  std::thread destroy_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &destroy_thread_handle));
    destroy_started.Signal();
    client_.reset();
    destroy_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_reinit.Signal();
    if (destroy_thread.joinable()) {
      destroy_thread.join();
    }
  });
  destroy_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(destroy_thread_handle, destroy_completed));
  EXPECT_FALSE(destroy_completed.load());

  allow_reinit.Signal();
  destroy_thread.join();
  EXPECT_TRUE(destroy_completed.load());
  EXPECT_STATUS(reinit_status.load(), ZX_ERR_BAD_STATE);
}

TEST_F(UsbEndpointClientTest, ReentrantInitDuringCloseWaitIsDrainedBeforeCloseReturns) {
  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  async::Loop second_client_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_client_loop.StartThread("usb-endpoint-client-test-second-client"));

  libsync::Completion unbind_started;
  libsync::Completion allow_reinit;
  libsync::Completion second_unbind_started;
  libsync::Completion allow_second_finish;
  std::atomic_bool close_completed = false;
  auto shutdown_loops = fit::defer([&] {
    allow_reinit.Signal();
    allow_second_finish.Signal();
    client_.reset();
    second_client_loop.Shutdown();
    second_server_loop.Shutdown();
  });

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  client_->SetOnUnbind([&, client_end = std::move(endpoints.client)] mutable {
    unbind_started.Signal();
    allow_reinit.Wait();
    EXPECT_OK(client_->Init(std::move(client_end), second_client_loop.dispatcher()));
    client_->SetOnUnbind([&] {
      second_unbind_started.Signal();
      allow_second_finish.Wait();
      EXPECT_FALSE(close_completed.load());
    });
    second_ep.Disconnect();
    second_unbind_started.Wait();
    EXPECT_FALSE(close_completed.load());
  });

  ShutdownServer();
  unbind_started.Wait();

  libsync::Completion close_started;
  zx::thread close_thread_handle;
  std::atomic<zx_status_t> close_status = ZX_ERR_INTERNAL;
  std::thread close_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &close_thread_handle));
    close_started.Signal();
    close_status.store(client_->Close());
    close_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_reinit.Signal();
    allow_second_finish.Signal();
    if (close_thread.joinable()) {
      close_thread.join();
    }
  });
  close_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(close_thread_handle, close_completed));
  EXPECT_FALSE(close_completed.load());

  allow_reinit.Signal();
  second_unbind_started.Wait();

  // Wait until the first unbind callback (and its CallbackGuard) has completely returned so the
  // next futex check observes Close() waiting specifically on the rebound handler.
  libsync::Completion first_callback_exited;
  ASSERT_OK(async::PostTask(client_dispatcher(), [&] { first_callback_exited.Signal(); }));
  first_callback_exited.Wait();

  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(close_thread_handle, close_completed));
  EXPECT_FALSE(close_completed.load());

  allow_second_finish.Signal();
  close_thread.join();
  EXPECT_TRUE(close_completed.load());
  EXPECT_OK(close_status.load());
}

TEST_F(UsbEndpointClientTest,
       ReentrantInitAndReentrantCloseDuringCloseWaitIsDrainedBeforeCloseReturns) {
  FakeUsbEndpoint second_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  async::Loop second_client_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_client_loop.StartThread("usb-endpoint-client-test-second-client"));

  libsync::Completion unbind_started;
  libsync::Completion allow_reinit;
  libsync::Completion second_unbind_started;
  libsync::Completion second_reentrant_close_done;
  libsync::Completion allow_second_finish;
  std::atomic_bool close_completed = false;
  auto shutdown_loops = fit::defer([&] {
    allow_reinit.Signal();
    allow_second_finish.Signal();
    client_.reset();
    second_client_loop.Shutdown();
    second_server_loop.Shutdown();
  });

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  client_->SetOnUnbind([&, client_end = std::move(endpoints.client)] mutable {
    unbind_started.Signal();
    allow_reinit.Wait();
    EXPECT_OK(client_->Init(std::move(client_end), second_client_loop.dispatcher()));
    client_->SetOnUnbind([&] {
      second_unbind_started.Signal();
      // Re-entrantly closing moves the rebound handler into draining_handlers_ and installs a
      // fresh unbound handler while this callback remains in flight on second_client_loop.
      EXPECT_OK(client_->Close());
      second_reentrant_close_done.Signal();
      allow_second_finish.Wait();
      EXPECT_FALSE(close_completed.load());
    });
    second_ep.Disconnect();
    second_unbind_started.Wait();
    EXPECT_FALSE(close_completed.load());
  });

  ShutdownServer();
  unbind_started.Wait();

  libsync::Completion close_started;
  zx::thread close_thread_handle;
  std::atomic<zx_status_t> close_status = ZX_ERR_INTERNAL;
  std::thread close_thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &close_thread_handle));
    close_started.Signal();
    close_status.store(client_->Close());
    close_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_reinit.Signal();
    allow_second_finish.Signal();
    if (close_thread.joinable()) {
      close_thread.join();
    }
  });
  close_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(close_thread_handle, close_completed));
  EXPECT_FALSE(close_completed.load());

  allow_reinit.Signal();
  second_reentrant_close_done.Wait();

  // Wait until the first unbind callback has exited; the current handler is now unbound while the
  // rebound handler is still executing in draining_handlers_.
  libsync::Completion first_callback_exited;
  ASSERT_OK(async::PostTask(client_dispatcher(), [&] { first_callback_exited.Signal(); }));
  first_callback_exited.Wait();

  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(close_thread_handle, close_completed));
  EXPECT_FALSE(close_completed.load());

  allow_second_finish.Signal();
  close_thread.join();
  EXPECT_TRUE(close_completed.load());
  EXPECT_OK(close_status.load());
}

TEST_F(UsbEndpointClientTest, ReentrantCloseDuringInitDrainCancelsInit) {
  FakeUsbEndpoint second_ep;
  FakeUsbEndpoint third_ep;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));

  libsync::Completion unbind_started;
  libsync::Completion allow_reentrant_close;
  std::atomic_bool init_completed = false;
  auto shutdown_loops = fit::defer([&] {
    allow_reentrant_close.Signal();
    client_.reset();
    second_server_loop.Shutdown();
  });

  client_->SetOnUnbind([&] {
    unbind_started.Signal();
    allow_reentrant_close.Wait();
    EXPECT_OK(client_->Close());
    EXPECT_FALSE(init_completed.load());
  });

  ShutdownServer();
  unbind_started.Wait();

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  second_ep.Connect(second_server_loop.dispatcher(), std::move(endpoints.server));

  libsync::Completion init_started;
  zx::thread init_thread_handle;
  std::atomic<zx_status_t> init_status = ZX_OK;
  std::thread init_thread([&, client_end = std::move(endpoints.client)] mutable {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &init_thread_handle));
    init_started.Signal();
    init_status.store(client_->Init(std::move(client_end), client_dispatcher()));
    init_completed.store(true);
  });
  auto cleanup_thread = fit::defer([&] {
    allow_reentrant_close.Signal();
    if (init_thread.joinable()) {
      init_thread.join();
    }
  });
  init_started.Wait();
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlockedOnFutex(init_thread_handle, init_completed));
  EXPECT_FALSE(init_completed.load());

  allow_reentrant_close.Signal();
  init_thread.join();
  EXPECT_TRUE(init_completed.load());
  EXPECT_STATUS(init_status.load(), ZX_ERR_CANCELED);

  // Confirm the superseded Init() did not bind |client_| to |second_ep| (a two-way call on the
  // torn-down client fails at the transport layer instead of reaching |second_ep|).
  libsync::Completion client_drained;
  ASSERT_OK(async::PostTask(client_dispatcher(), [&] { client_drained.Signal(); }));
  client_drained.Wait();
  EXPECT_FALSE(client_->client().wire_sync()->GetInfo().ok());

  // Confirm a subsequent Init() binds cleanly and delivers completions.
  auto third_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  third_ep.Connect(second_server_loop.dispatcher(), std::move(third_endpoints.server));
  ASSERT_OK(client_->Init(std::move(third_endpoints.client), client_dispatcher()));
  third_ep.ExpectRegisterVmos(1);
  ASSERT_EQ(client_->AddRequests(1, 32), 1u);
  libsync::Completion completed;
  auto close_before_locals = fit::defer([&] { client_->Close(); });
  set_on_completion([&](std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
    ASSERT_EQ(completions.size(), 1u);
    client_->PutRequest(usb::FidlRequest(std::move(*completions[0].request())));
    completed.Signal();
  });
  ASSERT_OK(client_->QueueFreeRequest().status_value());
  third_ep.RequestComplete(ZX_OK, 0);
  completed.Wait();
}

TEST_F(UsbEndpointClientTest, DeleteFreeRequestsUnmapsUnregistersAndReadds) {
  constexpr size_t kCount = 4;
  constexpr size_t kVmoSize = 4096;
  auto& ep = server_->fake_endpoint(kEpAddr);

  ep.ExpectRegisterVmos(kCount);
  ASSERT_EQ(client_->AddRequests(kCount, kVmoSize), kCount);
  EXPECT_EQ(client_->GetTotalCount(), kCount);
  EXPECT_EQ(ep.registered_vmo_count(), kCount);

  std::optional<usb::FidlRequest> req = client_->GetRequest();
  ASSERT_TRUE(req.has_value());
  const uint64_t vmo_id = (*req)->data()->at(0).vmo_id().value();
  zx::result<zx::vmo> vmo = ep.GetVmo(vmo_id);
  ASSERT_OK(vmo.status_value());
  EXPECT_EQ(NumMappings(*vmo), 1u);
  client_->PutRequest(std::move(*req));

  ep.ExpectUnregisterVmos(kCount);
  EXPECT_OK(client_->DeleteFreeRequests());
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_EQ(client_->GetInFlightCount(), 0u);
  EXPECT_TRUE(client_->RequestsFull());
  EXPECT_TRUE(client_->RequestsEmpty());
  EXPECT_EQ(ep.registered_vmo_count(), 0u);
  EXPECT_EQ(NumMappings(*vmo), 0u);
  EXPECT_STATUS(client_->GetMapped()(vmo_id).status_value(), ZX_ERR_NOT_FOUND);

  // Re-adding requests after DeleteFreeRequests() succeeds with fresh VMOs.
  ep.ExpectRegisterVmos(kCount);
  ASSERT_EQ(client_->AddRequests(kCount, kVmoSize), kCount);
  EXPECT_EQ(client_->GetTotalCount(), kCount);
  EXPECT_EQ(ep.registered_vmo_count(), kCount);

  ep.ExpectUnregisterVmos(kCount);
}

TEST_F(UsbEndpointClientTest, DeleteFreeRequestsPreservesInFlightAndMappedVmoOwner) {
  constexpr size_t kVmoSize = 4096;
  std::optional<RegisteredRequest> pooled;
  std::optional<RegisteredRequest> in_flight;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &pooled));
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(kVmoSize, &in_flight));

  std::optional<usb::MappedVmo> held_mapping = ResolveMapping(*client_, pooled->vmo_id);
  ASSERT_TRUE(held_mapping.has_value());
  client_->PutRequest(std::move(pooled->req));

  auto& ep = server_->fake_endpoint(kEpAddr);
  ep.ExpectUnregisterVmos(1);
  EXPECT_OK(client_->DeleteFreeRequests());

  EXPECT_EQ(client_->GetTotalCount(), 1u);
  EXPECT_EQ(client_->GetInFlightCount(), 1u);
  EXPECT_EQ(ep.registered_vmo_count(), 1u);
  // Pooled VMO was unregistered from the server, but stays mapped locally until |held_mapping|
  // drops.
  EXPECT_STATUS(client_->GetMapped()(pooled->vmo_id).status_value(), ZX_ERR_NOT_FOUND);
  EXPECT_EQ(NumMappings(pooled->vmo), 1u);
  ASSERT_NO_FATAL_FAILURE(
      ExpectWritableThroughMapping(*held_mapping, pooled->vmo, {0x12, 0x34, 0x56, 0x78}));
  held_mapping.reset();
  EXPECT_EQ(NumMappings(pooled->vmo), 0u);

  // In-flight VMO remains mapped and registered until returned and removed.
  EXPECT_OK(client_->GetMapped()(in_flight->vmo_id).status_value());
  EXPECT_EQ(NumMappings(in_flight->vmo), 1u);
  client_->PutRequest(std::move(in_flight->req));
  ep.ExpectUnregisterVmos(1);
  EXPECT_OK(client_->DeleteFreeRequests());
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_EQ(ep.registered_vmo_count(), 0u);
  EXPECT_EQ(NumMappings(in_flight->vmo), 0u);
}

TEST_F(UsbEndpointClientTest, AddAndDeleteFreeRequestsChunksExceedingVmoVectorMax) {
  constexpr size_t kOverMax = fuchsia_hardware_usb_endpoint::kVmoVectorMax + 5;
  auto& ep = server_->fake_endpoint(kEpAddr);

  ep.ExpectRegisterVmos(kOverMax);
  ASSERT_EQ(client_->AddRequests(kOverMax, 4096), kOverMax);
  EXPECT_EQ(client_->GetTotalCount(), kOverMax);
  EXPECT_EQ(ep.registered_vmo_count(), kOverMax);

  ep.ExpectUnregisterVmos(kOverMax);
  EXPECT_OK(client_->DeleteFreeRequests());
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_EQ(ep.registered_vmo_count(), 0u);
}

TEST_F(UsbEndpointClientTest, DeleteFreeRequestsAfterPeerClosed) {
  auto& ep = server_->fake_endpoint(kEpAddr);
  ep.ExpectRegisterVmos(2);
  ASSERT_EQ(client_->AddRequests(2, 4096), 2u);

  ShutdownServer();
  zx_status_t status = client_->DeleteFreeRequests();
  EXPECT_TRUE(status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_CANCELED, "unexpected status: %s",
              zx_status_get_string(status));
  EXPECT_EQ(client_->GetTotalCount(), 0u);
}

TEST_F(UsbEndpointClientTest, DeleteFreeRequestsMultiBatchContinuesAfterFailedVmoId) {
  constexpr size_t kMaxBatch = fuchsia_hardware_usb_endpoint::kVmoVectorMax;
  constexpr size_t kOverMax = kMaxBatch + 5;
  auto& ep = server_->fake_endpoint(kEpAddr);

  ep.ExpectRegisterVmos(kOverMax);
  ASSERT_EQ(client_->AddRequests(kOverMax, 4096), kOverMax);
  EXPECT_EQ(ep.registered_vmo_count(), kOverMax);

  std::atomic<size_t> batch_calls = 0;
  std::vector<size_t> batch_sizes;
  std::mutex batch_mutex;
  ep.set_on_unregister_vmos([&](FakeUsbEndpoint& fake_ep,
                                FakeUsbEndpoint::UnregisterVmosRequest& request,
                                FakeUsbEndpoint::UnregisterVmosCompleter::Sync& completer) {
    const size_t batch_idx = batch_calls.fetch_add(1);
    {
      std::scoped_lock lock(batch_mutex);
      batch_sizes.push_back(request.vmo_ids().size());
    }
    fuchsia_hardware_usb_endpoint::EndpointUnregisterVmosResponse response;
    // Fail the first VMO ID in each batch with a distinct status while erasing the remaining IDs.
    for (size_t i = 0; i < request.vmo_ids().size(); ++i) {
      const uint64_t vmo_id = request.vmo_ids()[i];
      if (i == 0) {
        response.failed_vmo_ids().push_back(vmo_id);
        response.errors().push_back(batch_idx == 0 ? ZX_ERR_BAD_STATE : ZX_ERR_IO);
      } else {
        EXPECT_TRUE(fake_ep.EraseVmo(vmo_id));
      }
    }
    completer.Reply(std::move(response));
  });
  auto clear_hook = fit::defer([&] {
    ShutdownServer();
    ep.set_on_unregister_vmos(nullptr);
  });

  EXPECT_STATUS(client_->DeleteFreeRequests(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(batch_calls.load(), 2u);
  {
    std::scoped_lock lock(batch_mutex);
    ASSERT_EQ(batch_sizes.size(), 2u);
    EXPECT_EQ(batch_sizes[0], kMaxBatch);
    EXPECT_EQ(batch_sizes[1], kOverMax - kMaxBatch);
  }
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_TRUE(client_->RequestsEmpty());
  EXPECT_EQ(ep.registered_vmo_count(), 2u);
}

TEST_F(UsbEndpointClientTest, ConcurrentCloseDuringAddRequestsLeavesNoStaleEntries) {
  constexpr size_t kMaxBatch = fuchsia_hardware_usb_endpoint::kVmoVectorMax;
  constexpr size_t kOverMax = kMaxBatch + 5;
  auto& ep = server_->fake_endpoint(kEpAddr);

  libsync::Completion in_register;
  libsync::Completion allow_reply;
  libsync::Completion client_loop_parked;
  libsync::Completion unblock_client_loop;
  std::atomic<size_t> register_calls = 0;
  std::mutex ids_mutex;
  std::vector<uint64_t> requested_ids;

  ep.set_on_register_vmos([&](FakeUsbEndpoint& fake_ep,
                              FakeUsbEndpoint::RegisterVmosRequest& request,
                              FakeUsbEndpoint::RegisterVmosCompleter::Sync& completer) {
    register_calls.fetch_add(1);
    in_register.Signal();
    allow_reply.Wait();
    {
      std::scoped_lock lock(ids_mutex);
      for (const auto& info : request.vmo_ids()) {
        if (info.id().has_value()) {
          requested_ids.push_back(*info.id());
        }
      }
    }
    fake_ep.DefaultRegisterVmos(request, completer);
  });

  std::atomic<size_t> added_count = std::numeric_limits<size_t>::max();
  std::thread add_thread([&] { added_count.store(client_->AddRequests(kOverMax, 4096)); });
  auto cleanup = fit::defer([&] {
    allow_reply.Signal();
    unblock_client_loop.Signal();
    if (add_thread.joinable()) {
      add_thread.join();
    }
    ShutdownClient();
    ShutdownServer();
    ep.set_on_register_vmos(nullptr);
  });

  in_register.Wait();

  // Park client_loop_ so AsyncTeardown()'s TeardownTask cannot run yet and client_.is_valid()
  // remains true while Close() marks teardown_initiated_ and increments binding_generation_.
  ASSERT_OK(async::PostTask(client_dispatcher(), [&] {
    client_loop_parked.Signal();
    unblock_client_loop.Wait();
  }));
  client_loop_parked.Wait();

  ASSERT_OK(client_->Close());
  EXPECT_TRUE(client_->client().is_valid());

  allow_reply.Signal();
  add_thread.join();

  EXPECT_EQ(added_count.load(), 0u);
  EXPECT_EQ(register_calls.load(), 1u);
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_TRUE(client_->RequestsEmpty());
  {
    std::scoped_lock lock(ids_mutex);
    EXPECT_EQ(requested_ids.size(), kMaxBatch);
    for (uint64_t vmo_id : requested_ids) {
      zx::result<zx::vmo> vmo = ep.GetVmo(vmo_id);
      ASSERT_OK(vmo.status_value());
      EXPECT_STATUS(client_->GetMapped()(vmo_id).status_value(), ZX_ERR_NOT_FOUND);
      EXPECT_EQ(NumMappings(*vmo), 0u);
    }
  }

  // Subsequent AddRequests() after Close() (even before TeardownTask completes) returns 0 without
  // issuing another FIDL RegisterVmos call.
  EXPECT_EQ(client_->AddRequests(1, 4096), 0u);
  EXPECT_EQ(register_calls.load(), 1u);
}

TEST_F(UsbEndpointClientTest, ConcurrentInitRebindDuringAddRequestsLeavesNoStaleEntries) {
  constexpr size_t kMaxBatch = fuchsia_hardware_usb_endpoint::kVmoVectorMax;
  constexpr size_t kOverMax = kMaxBatch + 5;
  auto& ep1 = server_->fake_endpoint(kEpAddr);

  FakeUsbEndpoint ep2;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  async::Loop second_client_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_client_loop.StartThread("usb-endpoint-client-test-second-client"));

  libsync::Completion in_register;
  libsync::Completion allow_reply;
  libsync::Completion client_loop_parked;
  libsync::Completion unblock_client_loop;
  std::atomic<size_t> register_calls = 0;
  std::mutex ids_mutex;
  std::vector<uint64_t> requested_ids;

  ep1.set_on_register_vmos([&](FakeUsbEndpoint& fake_ep,
                               FakeUsbEndpoint::RegisterVmosRequest& request,
                               FakeUsbEndpoint::RegisterVmosCompleter::Sync& completer) {
    register_calls.fetch_add(1);
    in_register.Signal();
    allow_reply.Wait();
    {
      std::scoped_lock lock(ids_mutex);
      for (const auto& info : request.vmo_ids()) {
        if (info.id().has_value()) {
          requested_ids.push_back(*info.id());
        }
      }
    }
    fake_ep.DefaultRegisterVmos(request, completer);
  });

  std::atomic<size_t> added_count = std::numeric_limits<size_t>::max();
  std::thread add_thread([&] { added_count.store(client_->AddRequests(kOverMax, 4096)); });
  auto cleanup = fit::defer([&] {
    allow_reply.Signal();
    unblock_client_loop.Signal();
    if (add_thread.joinable()) {
      add_thread.join();
    }
    ShutdownClient();
    ShutdownServer();
    ep1.set_on_register_vmos(nullptr);
    if (client_) {
      (void)client_->Close();
      client_.reset();
    }
    second_client_loop.Shutdown();
    second_server_loop.Shutdown();
  });

  in_register.Wait();

  // Park binding 1's dispatcher so binding 1 stays open while server 1 replies, exercising the
  // generation check when publishing VMOs after Init() rebinds to binding 2.
  ASSERT_OK(async::PostTask(client_dispatcher(), [&] {
    client_loop_parked.Signal();
    unblock_client_loop.Wait();
  }));
  client_loop_parked.Wait();

  auto second_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ep2.Connect(second_server_loop.dispatcher(), std::move(second_endpoints.server));
  ASSERT_OK(client_->Init(std::move(second_endpoints.client), second_client_loop.dispatcher()));

  allow_reply.Signal();
  add_thread.join();

  EXPECT_EQ(added_count.load(), 0u);
  EXPECT_EQ(register_calls.load(), 1u);
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_TRUE(client_->RequestsEmpty());
  {
    std::scoped_lock lock(ids_mutex);
    EXPECT_EQ(requested_ids.size(), kMaxBatch);
    for (uint64_t vmo_id : requested_ids) {
      zx::result<zx::vmo> vmo = ep1.GetVmo(vmo_id);
      ASSERT_OK(vmo.status_value());
      EXPECT_STATUS(client_->GetMapped()(vmo_id).status_value(), ZX_ERR_NOT_FOUND);
      EXPECT_EQ(NumMappings(*vmo), 0u);
    }
  }

  // Binding 2 operates cleanly with fresh VMOs.
  ep2.ExpectRegisterVmos(2);
  ASSERT_EQ(client_->AddRequests(2, 4096), 2u);
  EXPECT_EQ(client_->GetTotalCount(), 2u);
  EXPECT_EQ(ep2.registered_vmo_count(), 2u);

  unblock_client_loop.Signal();
  EXPECT_OK(client_->Close());
}

TEST_F(UsbEndpointClientTest, ConcurrentCloseAndInitRebindDuringDeleteFreeRequests) {
  auto& ep1 = server_->fake_endpoint(kEpAddr);
  std::optional<RegisteredRequest> reg1;
  std::optional<RegisteredRequest> reg2;
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(4096, &reg1));
  ASSERT_NO_FATAL_FAILURE(AddRegisteredRequest(4096, &reg2));
  client_->PutRequest(std::move(reg1->req));
  client_->PutRequest(std::move(reg2->req));

  libsync::Completion in_unregister1;
  libsync::Completion allow_reply1;
  ep1.set_on_unregister_vmos([&](FakeUsbEndpoint& fake_ep,
                                 FakeUsbEndpoint::UnregisterVmosRequest& request,
                                 FakeUsbEndpoint::UnregisterVmosCompleter::Sync& completer) {
    in_unregister1.Signal();
    allow_reply1.Wait();
    fake_ep.DefaultUnregisterVmos(request, completer);
  });

  std::atomic<zx_status_t> remove_status1 = ZX_ERR_INTERNAL;
  std::thread remove_thread1([&] { remove_status1.store(client_->DeleteFreeRequests()); });
  auto cleanup1 = fit::defer([&] {
    allow_reply1.Signal();
    if (remove_thread1.joinable()) {
      remove_thread1.join();
    }
    ShutdownServer();
    ep1.set_on_unregister_vmos(nullptr);
  });

  in_unregister1.Wait();
  ASSERT_OK(client_->Close());
  EXPECT_EQ(client_->GetTotalCount(), 0u);
  EXPECT_STATUS(client_->GetMapped()(reg1->vmo_id).status_value(), ZX_ERR_NOT_FOUND);
  EXPECT_STATUS(client_->GetMapped()(reg2->vmo_id).status_value(), ZX_ERR_NOT_FOUND);
  EXPECT_EQ(NumMappings(reg1->vmo), 0u);
  EXPECT_EQ(NumMappings(reg2->vmo), 0u);

  allow_reply1.Signal();
  remove_thread1.join();
  EXPECT_TRUE(remove_status1.load() == ZX_OK || remove_status1.load() == ZX_ERR_CANCELED ||
              remove_status1.load() == ZX_ERR_PEER_CLOSED);
  EXPECT_EQ(client_->GetTotalCount(), 0u);

  // Now verify concurrent Init() rebind during DeleteFreeRequests().
  FakeUsbEndpoint ep2;
  FakeUsbEndpoint ep3;
  async::Loop second_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_server_loop.StartThread("usb-endpoint-client-test-second-server"));
  async::Loop third_server_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(third_server_loop.StartThread("usb-endpoint-client-test-third-server"));
  async::Loop second_client_loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(second_client_loop.StartThread("usb-endpoint-client-test-second-client"));

  libsync::Completion in_unregister2;
  libsync::Completion allow_reply2;
  std::thread remove_thread2;
  auto cleanup2 = fit::defer([&] {
    allow_reply2.Signal();
    if (remove_thread2.joinable()) {
      remove_thread2.join();
    }
    if (client_) {
      (void)client_->Close();
      client_.reset();
    }
    second_client_loop.Shutdown();
    third_server_loop.Shutdown();
    second_server_loop.Shutdown();
    ep2.set_on_unregister_vmos(nullptr);
  });

  auto ep2_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ep2.Connect(second_server_loop.dispatcher(), std::move(ep2_endpoints.server));
  ASSERT_OK(client_->Init(std::move(ep2_endpoints.client), second_client_loop.dispatcher()));
  ep2.ExpectRegisterVmos(2);
  ASSERT_EQ(client_->AddRequests(2, 4096), 2u);
  std::optional<usb::FidlRequest> ep2_req = client_->GetRequest();
  ASSERT_TRUE(ep2_req.has_value());
  const uint64_t ep2_vmo_id = (*ep2_req)->data()->at(0).vmo_id().value();
  client_->PutRequest(std::move(*ep2_req));

  ep2.set_on_unregister_vmos([&](FakeUsbEndpoint& fake_ep,
                                 FakeUsbEndpoint::UnregisterVmosRequest& request,
                                 FakeUsbEndpoint::UnregisterVmosCompleter::Sync& completer) {
    in_unregister2.Signal();
    allow_reply2.Wait();
    fake_ep.DefaultUnregisterVmos(request, completer);
  });

  std::atomic<zx_status_t> remove_status2 = ZX_ERR_INTERNAL;
  remove_thread2 = std::thread([&] { remove_status2.store(client_->DeleteFreeRequests()); });
  in_unregister2.Wait();

  auto ep3_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  ep3.Connect(third_server_loop.dispatcher(), std::move(ep3_endpoints.server));
  ASSERT_OK(client_->Init(std::move(ep3_endpoints.client), second_client_loop.dispatcher()));
  ep3.ExpectRegisterVmos(3);
  ASSERT_EQ(client_->AddRequests(3, 4096), 3u);

  allow_reply2.Signal();
  remove_thread2.join();
  EXPECT_TRUE(remove_status2.load() == ZX_OK || remove_status2.load() == ZX_ERR_CANCELED ||
              remove_status2.load() == ZX_ERR_PEER_CLOSED);

  // Binding 3's pool and mappings remain intact and binding 2's VMO is absent.
  EXPECT_EQ(client_->GetTotalCount(), 3u);
  EXPECT_EQ(ep3.registered_vmo_count(), 3u);
  EXPECT_STATUS(client_->GetMapped()(ep2_vmo_id).status_value(), ZX_ERR_NOT_FOUND);
  EXPECT_OK(client_->Close());
}

}  // namespace
