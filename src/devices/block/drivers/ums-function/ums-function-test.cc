// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/drivers/ums-function/ums-function.h"

#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/sync/cpp/completion.h>

#include <atomic>
#include <thread>
#include <vector>

#include <gtest/gtest.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"
#include "src/lib/testing/predicates/status.h"

namespace ums {
namespace {

namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace ffunction = fuchsia_hardware_usb_function;

constexpr uint8_t kBulkInAddr = 0x81;
constexpr uint8_t kBulkOutAddr = 0x02;

class TestEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  void SetDeferCancelCompletions(bool defer) {
    std::scoped_lock lock(lock_);
    defer_cancel_ = defer;
  }

  libsync::Completion& request_queued() { return request_queued_; }
  libsync::Completion& cancel_called() { return cancel_called_; }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    fake_usb_endpoint::FakeEndpoint::QueueRequests(request, completer);
    request_queued_.Signal();
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    bool defer = false;
    {
      std::scoped_lock lock(lock_);
      defer = defer_cancel_;
      if (defer) {
        deferred_completions_ = CancelAllLocked(/*is_disable=*/false);
      }
    }
    cancel_called_.Signal();
    if (defer) {
      completer.Reply(fit::ok());
      return;
    }
    fake_usb_endpoint::FakeEndpoint::CancelAll(completer);
  }

  void FlushDeferredCompletions() {
    std::vector<fendpoint::Completion> completions;
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::scoped_lock lock(lock_);
      completions = std::move(deferred_completions_);
      local_binding = binding_ref_;
    }
    if (!completions.empty() && local_binding.has_value()) {
      auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    }
  }

  void CloseChannel() {
    std::scoped_lock lock(lock_);
    requests_.clear();
    deferred_completions_.clear();
    if (binding_ref_.has_value()) {
      binding_ref_->Close(ZX_ERR_PEER_CLOSED);
      binding_ref_.reset();
    }
  }

 private:
  bool defer_cancel_ __TA_GUARDED(lock_) = false;
  std::vector<fendpoint::Completion> deferred_completions_ __TA_GUARDED(lock_);
  libsync::Completion request_queued_;
  libsync::Completion cancel_called_;
};

class FakeUsbFunction
    : public fake_usb_endpoint::FakeUsbFidlProvider<ffunction::UsbFunction, TestEndpoint> {
 public:
  using Base = fake_usb_endpoint::FakeUsbFidlProvider<ffunction::UsbFunction, TestEndpoint>;
  using Base::Base;

  void AllocResources(AllocResourcesRequest& request,
                      AllocResourcesCompleter::Sync& completer) override {
    ASSERT_EQ(request.interface_count(), 1u);
    ASSERT_EQ(request.endpoints().size(), 2u);
    fake_endpoint(kBulkInAddr).Connect(dispatcher(), std::move(request.endpoints()[0].endpoint()));
    fake_endpoint(kBulkOutAddr).Connect(dispatcher(), std::move(request.endpoints()[1].endpoint()));

    ffunction::UsbFunctionAllocResourcesResponse response;
    response.interface_nums() = {0};
    response.endpoint_addrs() = {kBulkInAddr, kBulkOutAddr};
    response.string_indices() = {};
    completer.Reply(fit::ok(std::move(response)));
  }

  void Configure(ConfigureRequest& request, ConfigureCompleter::Sync& completer) override {
    iface_client_end_ = std::move(request.iface());
    completer.Reply(fit::ok());
  }

  fidl::ClientEnd<ffunction::UsbFunctionInterface> TakeInterface() {
    return std::move(iface_client_end_);
  }

 private:
  fidl::ClientEnd<ffunction::UsbFunctionInterface> iface_client_end_;
};

class UmsFunctionTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    fake_function_.emplace(dispatcher);
    return to_driver_vfs.AddService<ffunction::UsbFunctionService>(
        ffunction::UsbFunctionService::InstanceHandler({
            .device = fake_function_->bind_handler(dispatcher),
        }));
  }

  FakeUsbFunction& fake_function() { return fake_function_.value(); }

 private:
  std::optional<FakeUsbFunction> fake_function_;
};

struct UmsFunctionTestConfig final {
  using DriverType = UmsFunction;
  using EnvironmentType = UmsFunctionTestEnvironment;
};

class UmsFunctionTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_OK(driver_test_.StartDriver());
    fidl::ClientEnd<ffunction::UsbFunctionInterface> iface_end;
    driver_test_.RunInEnvironmentTypeContext(
        [&](UmsFunctionTestEnvironment& env) { iface_end = env.fake_function().TakeInterface(); });
    ASSERT_TRUE(iface_end.is_valid());
    iface_.Bind(std::move(iface_end));
  }

  void TearDown() override {
    if (!driver_stopped_) {
      driver_stopped_ = true;
      ASSERT_OK(driver_test_.StopDriver());
    }
  }

  void ConfigureDevice() {
    libsync::Completion* out_queued = nullptr;
    driver_test_.RunInEnvironmentTypeContext([&](UmsFunctionTestEnvironment& env) {
      out_queued = &env.fake_function().fake_endpoint(kBulkOutAddr).request_queued();
    });
    ASSERT_NE(out_queued, nullptr);

    // Invoke SetConfigured on the test thread so the environment dispatcher stays free to reply
    // to UmsFunction's ConfigureEndpoint() sync calls and process QueueRequests().
    fidl::Result result = iface_->SetConfigured(
        {{.configured = true, .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh}});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    out_queued->Wait();
  }

  fdf_testing::BackgroundDriverTest<UmsFunctionTestConfig> driver_test_;
  fidl::SyncClient<ffunction::UsbFunctionInterface> iface_;
  bool driver_stopped_ = false;
};

TEST_F(UmsFunctionTest, StopWaitsForPendingRequestAndUnbindsInterface) {
  ASSERT_NO_FATAL_FAILURE(ConfigureDevice());

  TestEndpoint* out_ep = nullptr;
  driver_test_.RunInEnvironmentTypeContext([&](UmsFunctionTestEnvironment& env) {
    out_ep = &env.fake_function().fake_endpoint(kBulkOutAddr);
    out_ep->SetDeferCancelCompletions(true);
  });
  ASSERT_NE(out_ep, nullptr);

  std::atomic_bool stop_completed = false;
  std::atomic_bool saw_stop_pending = false;
  zx_status_t configure_status = ZX_OK;

  // BackgroundDriverTest::StopDriver() must run on the main test thread; use a helper thread to
  // verify Stop() waits on the deferred completion and unbinds UsbFunctionInterface before
  // flushing the completion.
  std::thread helper([&] {
    out_ep->cancel_called().Wait();
    fidl::Result result = iface_->SetConfigured(
        {{.configured = true, .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh}});
    if (result.is_error()) {
      configure_status = result.error_value().is_framework_error()
                             ? result.error_value().framework_error().status()
                             : result.error_value().domain_error();
    }
    saw_stop_pending.store(!stop_completed.load());
    out_ep->FlushDeferredCompletions();
  });

  driver_stopped_ = true;
  zx::result<> stop_result = driver_test_.StopDriver();
  stop_completed.store(true);

  helper.join();
  ASSERT_OK(stop_result);
  EXPECT_EQ(configure_status, ZX_ERR_PEER_CLOSED);
  EXPECT_TRUE(saw_stop_pending.load());
}

TEST_F(UmsFunctionTest, StopCompletesWhenEndpointUnbindsWithPendingRequest) {
  ASSERT_NO_FATAL_FAILURE(ConfigureDevice());

  TestEndpoint* out_ep = nullptr;
  driver_test_.RunInEnvironmentTypeContext([&](UmsFunctionTestEnvironment& env) {
    out_ep = &env.fake_function().fake_endpoint(kBulkOutAddr);
    out_ep->SetDeferCancelCompletions(true);
  });
  ASSERT_NE(out_ep, nullptr);

  std::thread helper([&] {
    out_ep->cancel_called().Wait();
    out_ep->CloseChannel();
  });

  driver_stopped_ = true;
  zx::result<> stop_result = driver_test_.StopDriver();
  helper.join();
  ASSERT_OK(stop_result);
}

}  // namespace
}  // namespace ums
