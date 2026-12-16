// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.fastboot/cpp/wire_test_base.h>
#include <lib/driver/compat/cpp/compat.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>

#include <gtest/gtest.h>
#include <usb-inspect/usb-inspect-test-helper.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"
#include "src/firmware/drivers/usb-fastboot-function/usb_fastboot_function.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_fastboot_function {
namespace {

constexpr uint32_t kBulkOutEp = 1;
constexpr uint32_t kBulkInEp = 2;

class TestEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  void GetInfo(GetInfoCompleter::Sync& completer) override {
    bool use_base = false;
    bool supports_sg = false;
    {
      std::scoped_lock _(lock_);
      use_base = !expected_get_info_.empty();
      supports_sg = supports_scatter_gather_;
    }
    if (use_base) {
      FakeEndpoint::GetInfo(completer);
      return;
    }
    if (!supports_sg) {
      completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
      return;
    }
    completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk(
        fuchsia_hardware_usb_endpoint::BulkEndpointInfo().supports_scatter_gather(true))));
  }

  void set_supports_scatter_gather(bool supports_sg) {
    std::scoped_lock _(lock_);
    supports_scatter_gather_ = supports_sg;
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    {
      std::scoped_lock _(lock_);
      for (const auto& req : request.req()) {
        size_t total_size = 0;
        if (req.data().has_value()) {
          for (const auto& region : *req.data()) {
            total_size += region.size().value_or(0);
          }
        }
        queued_request_sizes_.push_back(total_size);
      }
    }
    fake_usb_endpoint::FakeEndpoint::QueueRequests(request, completer);
    if (on_queue_requests_) {
      on_queue_requests_();
    }
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    cancel_all_called_ = true;
    if (on_cancel_all_) {
      on_cancel_all_();
    }
    fake_usb_endpoint::FakeEndpoint::CancelAll(completer);
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    if (register_vmo_limit_.has_value() && request.vmo_ids().size() > *register_vmo_limit_) {
      request.vmo_ids().resize(*register_vmo_limit_);
    }
    fake_usb_endpoint::FakeEndpoint::RegisterVmos(request, completer);
  }

  void SetOnQueueRequests(fit::closure callback) { on_queue_requests_ = std::move(callback); }
  void SetOnCancelAll(fit::closure callback) { on_cancel_all_ = std::move(callback); }
  void set_register_vmo_limit(std::optional<size_t> limit) { register_vmo_limit_ = limit; }
  bool cancel_all_called() const { return cancel_all_called_; }
  std::vector<size_t> queued_request_sizes() {
    std::scoped_lock _(lock_);
    return queued_request_sizes_;
  }

 private:
  fit::closure on_queue_requests_;
  fit::closure on_cancel_all_;
  std::optional<size_t> register_vmo_limit_;
  bool cancel_all_called_ = false;
  bool supports_scatter_gather_ __TA_GUARDED(lock_) = false;
  std::vector<size_t> queued_request_sizes_ __TA_GUARDED(lock_);
};

class FakeUsbFunction
    : public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                    TestEndpoint> {
 public:
  using Base = fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                      TestEndpoint>;
  using Base::Base;

  void Configure(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::Configure>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb_function::UsbFunction::Configure>::Sync&
          completer) override {
    interface_ = std::move(request.iface());
    completer.Reply(fit::ok());
  }

  void AllocResources(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::AllocResources>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::AllocResources>::Sync& completer) override {
    fuchsia_hardware_usb_function::UsbFunctionAllocResourcesResponse response;
    ASSERT_EQ(request.endpoints().size(), 2u);
    ASSERT_EQ(request.interface_count(), 2u);
    response.interface_nums() = {0, 1};
    response.endpoint_addrs() = {kBulkOutEp, kBulkInEp};
    response.string_indices() = {};
    for (size_t i = 0; i < 2; i++) {
      fidl::ServerEnd ep = std::move(request.endpoints()[i].endpoint());
      fake_endpoint(response.endpoint_addrs()[i]).Connect(dispatcher(), std::move(ep));
    }
    completer.Reply(fit::ok(std::move(response)));
  }

  void DisableEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Sync& completer) override {
    disabled_endpoints_.push_back(request.endpoint_address());
    if (verify_lifecycle_order_) {
      auto& ep = fake_endpoint(request.endpoint_address());
      EXPECT_TRUE(ep.cancel_all_called()) << "DisableEndpoint called before CancelAll on endpoint "
                                          << static_cast<int>(request.endpoint_address());
      EXPECT_EQ(ep.pending_request_count(), 0u)
          << "DisableEndpoint called while requests still pending on endpoint "
          << static_cast<int>(request.endpoint_address());
    }
    Base::DisableEndpoint(request, completer);
  }

  const std::vector<uint8_t>& disabled_endpoints() const { return disabled_endpoints_; }
  void set_verify_lifecycle_order(bool verify) { verify_lifecycle_order_ = verify; }

  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> TakeInterface() {
    return std::move(interface_);
  }

 private:
  bool verify_lifecycle_order_ = false;
  std::vector<uint8_t> disabled_endpoints_;
  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> interface_;
};

class UsbFastbootEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    device_server_.Initialize("default", std::nullopt);
    EXPECT_EQ(ZX_OK, device_server_.Serve(dispatcher, &to_driver_vfs));
    fuchsia_hardware_usb_function::UsbFunctionService::InstanceHandler handler({
        .device = usb_function_bindings_.CreateHandler(&fake_dev_, dispatcher,
                                                       fidl::kIgnoreBindingClosure),
    });
    EXPECT_TRUE(
        to_driver_vfs
            .AddService<fuchsia_hardware_usb_function::UsbFunctionService>(std::move(handler))
            .is_ok());

    return zx::ok();
  }

  compat::DeviceServer device_server_;
  FakeUsbFunction fake_dev_ = FakeUsbFunction(fdf::Dispatcher::GetCurrent()->async_dispatcher());
  fidl::ServerBindingGroup<fuchsia_hardware_usb_function::UsbFunction> usb_function_bindings_;
};

class UsbFastbootTestConfig final {
 public:
  using DriverType = UsbFastbootFunction;
  using EnvironmentType = UsbFastbootEnvironment;
};

class UsbFastbootFunctionTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_EQ(ZX_OK, driver_test_.StartDriver().status_value());
    auto device = driver_test_.Connect<fuchsia_hardware_fastboot::Service::Fastboot>();
    EXPECT_EQ(ZX_OK, device.status_value());
    client_.Bind(std::move(device.value()));

    driver_test_.RunInEnvironmentTypeContext([this](UsbFastbootEnvironment& env) {
      function_client_.Bind(env.fake_dev_.TakeInterface());
    });

    driver_test_.RunInDriverContext([](UsbFastbootFunction& driver) {
      EXPECT_EQ(driver.bulk_in_addr(), kBulkInEp);
      EXPECT_EQ(driver.bulk_out_addr(), kBulkOutEp);
    });
  }

  void TearDown() override {}

  void EnableUsb() {
    ASSERT_TRUE(function_client_.is_valid());
    {
      fidl::Result result = function_client_->SetConfigured({{
          .configured = true,
          .speed = fdescriptor::UsbSpeed::kHigh,
      }});
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    }
    {
      fidl::Result result = function_client_->SetInterface({{
          .interface = 0,
          .alt_setting = 0,
      }});
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    }
  }

  fidl::WireSyncClient<fuchsia_hardware_fastboot::FastbootImpl>& client() { return client_; }

 protected:
  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunctionInterface> function_client_;
  fidl::WireSyncClient<fuchsia_hardware_fastboot::FastbootImpl> client_;
  fdf_testing::BackgroundDriverTest<UsbFastbootTestConfig> driver_test_;
};

void ValidateVmo(const zx::vmo& vmo, std::string_view payload) {
  fzl::VmoMapper mapper;
  ASSERT_EQ(ZX_OK, mapper.Map(vmo));
  size_t content_size = 0;
  ASSERT_EQ(ZX_OK, vmo.get_prop_content_size(&content_size));
  ASSERT_EQ(content_size, payload.size());
}

TEST_F(UsbFastbootFunctionTest, ReceiveTestSinglePacket) {
  const std::string_view test_data = "getvar:all";
  EnableUsb();

  std::thread t([&] {
    auto res = client()->Receive(0);
    ValidateVmo(res.value()->data, test_data);
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, test_data.size());
  });

  t.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, ReceiveStateReset) {
  EnableUsb();

  {
    const std::string_view test_data = "getvar:all";
    std::thread t1([&] {
      auto res = client()->Receive(0);
      ValidateVmo(res.value()->data, test_data);
    });
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, test_data.size());
    });
    t1.join();
  }

  {
    const std::string_view test_data = "getvar:max-download-size";
    std::thread t1([&] {
      auto res = client()->Receive(0);
      ValidateVmo(res.value()->data, test_data);
    });
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, test_data.size());
    });
    t1.join();
  }
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, ReceiveFailsOnError) {
  const std::string_view test_data = "getvar:all";
  EnableUsb();

  std::thread t([&]() { ASSERT_FALSE(client()->Receive(0)->is_ok()); });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp)
        .RequestComplete(ZX_ERR_IO_NOT_PRESENT, test_data.size());
  });

  t.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

void InitializeSendVmo(fzl::OwnedVmoMapper& vmo, std::string_view data) {
  ASSERT_EQ(ZX_OK, vmo.CreateAndMap(data.size(), "test"));
  ASSERT_EQ(ZX_OK, vmo.vmo().set_prop_content_size(data.size()));
  memcpy(vmo.start(), data.data(), data.size());
}

TEST_F(UsbFastbootFunctionTest, ReceiveFailsOnNonConfiguredInterface) {
  ASSERT_FALSE(client()->Receive(0)->is_ok());
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, Send) {
  const std::string_view send_data = "OKAY0.4";
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, send_data);

  EnableUsb();

  std::thread t([&]() {
    auto result = client()->Send(send_vmo.Release());
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, send_data.size());
  });

  t.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, SendStatesReset) {
  EnableUsb();

  {
    const std::string_view send_data = "OKAY0.4";
    fzl::OwnedVmoMapper send_vmo;
    InitializeSendVmo(send_vmo, send_data);
    std::thread t([&]() {
      auto result = client()->Send(send_vmo.Release());
      ASSERT_TRUE(result.ok());
      ASSERT_TRUE(result->is_ok());
    });
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      env.fake_dev_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, send_data.size());
    });
    t.join();
  }

  {
    const std::string_view send_data = "OKAY0.6";
    fzl::OwnedVmoMapper send_vmo;
    InitializeSendVmo(send_vmo, send_data);
    std::thread t([&]() {
      auto result = client()->Send(send_vmo.Release());
      ASSERT_TRUE(result.ok());
      ASSERT_TRUE(result->is_ok());
    });
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      env.fake_dev_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, send_data.size());
    });
    t.join();
  }
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, SendFailsOnNonConfiguredInterface) {
  const std::string_view send_data = "OKAY0.4";
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, send_data);
  ASSERT_FALSE(client()->Send(send_vmo.Release())->is_ok());
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, SendFailOnError) {
  EnableUsb();

  const std::string_view send_data = "OKAY0.6";
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, send_data);

  std::thread t([&]() { ASSERT_FALSE(client()->Send(send_vmo.Release())->is_ok()); });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_IO_NOT_PRESENT, send_data.size());
  });

  t.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, SendFailsOnZeroContentSize) {
  EnableUsb();
  const std::string_view send_data = "OKAY0.4";
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, send_data);
  ASSERT_EQ(ZX_OK, send_vmo.vmo().set_prop_content_size(0));
  ASSERT_FALSE(client()->Send(send_vmo.Release())->is_ok());
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, Inspect) {
  EnableUsb();

  const std::string_view send_data = "OKAY0.4";
  const std::string_view recv_data = "getvar:all";

  // 1. Send (TX)
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, send_data);
  std::thread t_send([&]() {
    auto result = client()->Send(send_vmo.Release());
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
  });
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, send_data.size());
  });
  t_send.join();

  // 2. Receive (RX)
  std::thread t_recv([&] {
    auto res = client()->Receive(0);
    ValidateVmo(res.value()->data, recv_data);
  });
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, recv_data.size());
  });
  t_recv.join();

  // 3. Trigger throughput and verify
  driver_test_.RunInDriverContext(
      [tx_size = send_data.size(), rx_size = recv_data.size()](UsbFastbootFunction& driver) {
        driver.GetThroughputTrackerForTesting().MeasureForTesting(zx::sec(1));

        auto hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector().inspector());

        auto* fastboot_node = hierarchy.GetByPath({"usb-fastboot"});
        ASSERT_TRUE(fastboot_node != nullptr);

        auto* bulk_in = hierarchy.GetByPath({"usb-fastboot", "bulk_in"});
        ASSERT_TRUE(bulk_in != nullptr);
        auto err_in = usb_inspect::VerifyEndpointInspect(bulk_in, tx_size, std::nullopt, 0,
                                                         std::nullopt, tx_size);
        EXPECT_TRUE(err_in.is_ok()) << err_in.error_value();

        auto* bulk_out = hierarchy.GetByPath({"usb-fastboot", "bulk_out"});
        ASSERT_TRUE(bulk_out != nullptr);
        auto err_out = usb_inspect::VerifyEndpointInspect(bulk_out, std::nullopt, rx_size,
                                                          std::nullopt, 0, rx_size);
        EXPECT_TRUE(err_out.is_ok()) << err_out.error_value();
      });

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, TeardownWithPendingReceiveDrainsCleanly) {
  EnableUsb();

  libsync::Completion requests_queued;
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).SetOnQueueRequests([&]() { requests_queued.Signal(); });
  });

  std::thread client_thread([&]() {
    auto res = client()->Receive(1024);
    ASSERT_TRUE(res.ok());
    EXPECT_TRUE(res->is_error());
    if (res->is_error()) {
      EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
    }
  });

  // Await requests queued in fake endpoint deterministically.
  requests_queued.Wait();

  // Verify requests were queued in fake endpoint.
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_GT(env.fake_dev_.fake_endpoint(kBulkOutEp).pending_request_count(), 0u);
  });

  // StopDriver should drain requests and complete pending client call.
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());

  client_thread.join();

  // Verify fake endpoint has no pending requests remaining and was disabled.
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).pending_request_count(), 0u);
    EXPECT_EQ(env.fake_dev_.disabled_endpoints().size(), 2u);
  });
}

TEST_F(UsbFastbootFunctionTest, TeardownWithPendingSendDrainsCleanly) {
  EnableUsb();

  const std::string_view send_data = "PENDING_SEND_DATA";
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, send_data);

  libsync::Completion requests_queued;
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkInEp).SetOnQueueRequests([&]() { requests_queued.Signal(); });
  });

  std::thread client_thread([&]() {
    auto res = client()->Send(send_vmo.Release());
    ASSERT_TRUE(res.ok());
    EXPECT_TRUE(res->is_error());
    if (res->is_error()) {
      EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
    }
  });

  // Await requests queued in fake endpoint deterministically.
  requests_queued.Wait();

  // Verify requests were queued in fake endpoint.
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_GT(env.fake_dev_.fake_endpoint(kBulkInEp).pending_request_count(), 0u);
  });

  // StopDriver should drain requests and complete pending client call.
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());

  client_thread.join();

  // Verify fake endpoint has no pending requests remaining and was disabled.
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).pending_request_count(), 0u);
    EXPECT_EQ(env.fake_dev_.disabled_endpoints().size(), 2u);
  });
}

TEST_F(UsbFastbootFunctionTest, SendAndReceiveFailWithCanceledWhileStopping) {
  EnableUsb();

  libsync::Completion cancel_started;
  libsync::Completion client_calls_done;

  std::thread client_thread([&]() {
    // Wait until Stop() has set stopping_ = true and invoked CancelAll().
    cancel_started.Wait();

    // Calls to Receive() and Send() while stopping must return ZX_ERR_CANCELED.
    {
      auto res = client()->Receive(1024);
      ASSERT_TRUE(res.ok());
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
      }
    }
    {
      const std::string_view send_data = "CANCEL_TEST";
      fzl::OwnedVmoMapper send_vmo;
      InitializeSendVmo(send_vmo, send_data);
      auto res = client()->Send(send_vmo.Release());
      ASSERT_TRUE(res.ok());
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
      }
    }

    client_calls_done.Signal();
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).SetOnCancelAll([&]() {
      cancel_started.Signal();
      client_calls_done.Wait();
    });
  });

  // StopDriver runs on the main test thread.
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());

  client_thread.join();
}

TEST_F(UsbFastbootFunctionTest, SetConfiguredFalseWithPendingReceiveDrainsAndCancels) {
  EnableUsb();

  libsync::Completion requests_queued;
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.set_verify_lifecycle_order(true);
    env.fake_dev_.fake_endpoint(kBulkOutEp).SetOnQueueRequests([&]() { requests_queued.Signal(); });
  });

  std::thread client_thread([&]() {
    auto res = client()->Receive(1024);
    ASSERT_TRUE(res.ok());
    EXPECT_TRUE(res->is_error());
    if (res->is_error()) {
      EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
    }
  });

  requests_queued.Wait();

  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_GT(env.fake_dev_.fake_endpoint(kBulkOutEp).pending_request_count(), 0u);
  });

  // Deconfigure USB interface while Receive is pending.
  fidl::Result result = function_client_->SetConfigured({{
      .configured = false,
      .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kUndefined,
  }});
  ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();

  client_thread.join();

  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_TRUE(env.fake_dev_.fake_endpoint(kBulkOutEp).cancel_all_called());
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).pending_request_count(), 0u);
    EXPECT_EQ(env.fake_dev_.disabled_endpoints().size(), 2u);
  });

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, SetConfiguredFalseWithPendingSendDrainsAndCancels) {
  EnableUsb();

  const std::string_view send_data = "PENDING_SEND_DATA";
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, send_data);

  libsync::Completion requests_queued;
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.set_verify_lifecycle_order(true);
    env.fake_dev_.fake_endpoint(kBulkInEp).SetOnQueueRequests([&]() { requests_queued.Signal(); });
  });

  std::thread client_thread([&]() {
    auto res = client()->Send(send_vmo.Release());
    ASSERT_TRUE(res.ok());
    EXPECT_TRUE(res->is_error());
    if (res->is_error()) {
      EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
    }
  });

  requests_queued.Wait();

  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_GT(env.fake_dev_.fake_endpoint(kBulkInEp).pending_request_count(), 0u);
  });

  // Deconfigure USB interface while Send is pending.
  fidl::Result result = function_client_->SetConfigured({{
      .configured = false,
      .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kUndefined,
  }});
  ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();

  client_thread.join();

  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_TRUE(env.fake_dev_.fake_endpoint(kBulkInEp).cancel_all_called());
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).pending_request_count(), 0u);
    EXPECT_EQ(env.fake_dev_.disabled_endpoints().size(), 2u);
  });

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, SendAfterShorterSendIsNotTruncated) {
  EnableUsb();

  // Cycle every pooled bulk-IN request through a shorter 4-byte send so every
  // request in the pool retains a 4-byte BufferRegion::size.
  const std::string_view short_data = "OKAY";
  for (size_t i = 0; i < kMaxRequestCount; ++i) {
    fzl::OwnedVmoMapper send_vmo;
    InitializeSendVmo(send_vmo, short_data);
    std::thread t([&]() {
      auto result = client()->Send(send_vmo.Release());
      ASSERT_TRUE(result.ok());
      ASSERT_TRUE(result->is_ok());
    });
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      env.fake_dev_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, short_data.size());
    });
    t.join();
  }

  // Send a longer 12-byte reply using a recycled request and verify the full
  // payload is queued on the endpoint rather than truncated to 4 bytes.
  const std::string_view long_data = "DATA13ed0040";
  fzl::OwnedVmoMapper send_vmo;
  InitializeSendVmo(send_vmo, long_data);

  libsync::Completion request_queued;
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkInEp).SetOnQueueRequests([&]() { request_queued.Signal(); });
  });

  std::thread t([&]() {
    auto result = client()->Send(send_vmo.Release());
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
  });

  request_queued.Wait();

  zx::result<std::vector<uint8_t>> queued_data = zx::error(ZX_ERR_BAD_STATE);
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    auto& bulk_in = env.fake_dev_.fake_endpoint(kBulkInEp);
    bulk_in.SetOnQueueRequests(nullptr);
    queued_data = bulk_in.ReadPendingRequestData();
    // Complete with `long_data.size()` so `t` unblocks cleanly even if the
    // queued request was truncated.
    bulk_in.RequestComplete(ZX_OK, long_data.size());
  });

  t.join();

  EXPECT_EQ(ZX_OK, queued_data.status_value());
  if (queued_data.is_ok()) {
    EXPECT_EQ(queued_data->size(), long_data.size());
    EXPECT_EQ(
        std::string_view(reinterpret_cast<const char*>(queued_data->data()), queued_data->size()),
        long_data);
  }
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, ReceiveRequeuesOnIoRefusedBeforeData) {
  const std::string_view test_data = "getvar:all";
  EnableUsb();

  std::thread t([&]() {
    auto res = client()->Receive(0);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
    ValidateVmo(res.value()->data, test_data);
  });

  // Complete the initial parked RX request with ZX_ERR_IO_REFUSED (e.g.
  // ClearFeature(ENDPOINT_HALT)) before any payload bytes have been received; driver must
  // transparently re-queue it.
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_IO_REFUSED, 0);
  });

  // The re-queued RX request completes with valid command data.
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, test_data.size());
  });

  t.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, ReceiveFailsOnIoRefusedMidDownload) {
  EnableUsb();

  constexpr size_t kChunkSize = 4096;
  constexpr size_t kTotalSize = kChunkSize * 2;
  std::atomic<zx_status_t> rx_status = ZX_OK;
  std::thread t([&]() {
    auto res = client()->Receive(kTotalSize);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    rx_status = res->error_value();
  });

  // First chunk succeeds (received_size_ > 0), then second chunk aborts with ZX_ERR_IO_REFUSED.
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kChunkSize);
    env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_IO_REFUSED, 0);
  });

  t.join();
  EXPECT_EQ(rx_status.load(), ZX_ERR_IO_REFUSED);
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootFunctionTest, VmosRegisteredOnlyWhileConfigured) {
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
  });

  EnableUsb();
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).registered_vmo_count(), kMaxRequestCount);
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).registered_vmo_count(), kMaxRequestCount);
  });

  // Duplicate SetConfigured(true) must not register additional VMOs.
  fidl::Result dup_cfg = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(dup_cfg.is_ok()) << dup_cfg.error_value().FormatDescription();
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).registered_vmo_count(), kMaxRequestCount);
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).registered_vmo_count(), kMaxRequestCount);
  });

  fidl::Result uncfg = function_client_->SetConfigured({{
      .configured = false,
      .speed = fdescriptor::UsbSpeed::kUndefined,
  }});
  ASSERT_TRUE(uncfg.is_ok()) << uncfg.error_value().FormatDescription();

  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
  });

  // Re-configuring registers fresh VMOs and allows transfers.
  EnableUsb();
  const std::string_view test_data = "getvar:all";
  std::thread t([&] {
    auto res = client()->Receive(0);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
    ValidateVmo(res.value()->data, test_data);
  });
  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, test_data.size());
  });
  t.join();

  // Direct StopDriver() while configured must unpin all registered VMOs.
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
  });
}

TEST_F(UsbFastbootFunctionTest, ConfigureRollbackOnRegisterVmosFailure) {
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    env.fake_dev_.fake_endpoint(kBulkInEp).set_register_vmo_limit(2);
  });

  fidl::Result cfg = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(cfg.is_error());
  ASSERT_TRUE(cfg.error_value().is_domain_error());
  EXPECT_EQ(cfg.error_value().domain_error(), ZX_ERR_NO_MEMORY);

  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_dev_.disabled_endpoints().size(), 2u);
    env.fake_dev_.fake_endpoint(kBulkInEp).set_register_vmo_limit(std::nullopt);
  });

  auto recv_res = client()->Receive(0);
  ASSERT_TRUE(recv_res.ok());
  EXPECT_TRUE(recv_res->is_error());
  if (recv_res->is_error()) {
    EXPECT_EQ(recv_res->error_value(), ZX_ERR_UNAVAILABLE);
  }

  // Subsequent configuration must recover cleanly and register the full request pools.
  EnableUsb();
  driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkOutEp).registered_vmo_count(), kMaxRequestCount);
    EXPECT_EQ(env.fake_dev_.fake_endpoint(kBulkInEp).registered_vmo_count(), kMaxRequestCount);
  });

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

std::vector<uint8_t> MakeTestPayload(size_t size) {
  std::vector<uint8_t> payload(size);
  for (size_t i = 0; i < size; ++i) {
    payload[i] = static_cast<uint8_t>(((i * 31u) + 7u) & 0xffu);
  }
  return payload;
}

void ValidateVmoBytes(const zx::vmo& vmo, const std::vector<uint8_t>& expected) {
  fzl::VmoMapper mapper;
  ASSERT_EQ(ZX_OK, mapper.Map(vmo));
  size_t content_size = 0;
  ASSERT_EQ(ZX_OK, vmo.get_prop_content_size(&content_size));
  ASSERT_EQ(content_size, expected.size());
  EXPECT_EQ(0, memcmp(mapper.start(), expected.data(), expected.size()));
}

TEST_F(UsbFastbootFunctionTest, NonScatterGatherFallsBackTo4KiB) {
  driver_test_.RunInDriverContext([](UsbFastbootFunction& driver) {
    EXPECT_EQ(driver.bulk_out_request_size(), kBulkRequestSize);
    EXPECT_EQ(driver.bulk_in_request_size(), kBulkRequestSize);
  });

  EnableUsb();

  // Multi-chunk RX splits into kBulkRequestSize (4 KiB) chunks plus a packet-rounded tail.
  const std::vector<uint8_t> rx_payload = MakeTestPayload(kBulkRequestSize + 1500);
  std::thread rx_thread([&] {
    auto res = client()->Receive(rx_payload.size());
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
    ValidateVmoBytes(res.value()->data, rx_payload);
  });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      pending = env.fake_dev_.fake_endpoint(kBulkOutEp).pending_request_count();
    });
    return pending == 2u;
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    auto& ep = env.fake_dev_.fake_endpoint(kBulkOutEp);
    EXPECT_EQ(ep.queued_request_sizes(), (std::vector<size_t>{kBulkRequestSize, 3 * kPacketSize}));
    ep.RequestComplete(
        ZX_OK, std::vector<uint8_t>(rx_payload.begin(), rx_payload.begin() + kBulkRequestSize));
    ep.RequestComplete(
        ZX_OK, std::vector<uint8_t>(rx_payload.begin() + kBulkRequestSize, rx_payload.end()));
  });
  rx_thread.join();

  // Multi-chunk TX splits into kBulkRequestSize (4 KiB) chunks plus a trailing chunk.
  const std::vector<uint8_t> tx_payload = MakeTestPayload(kBulkRequestSize + 700);
  fzl::OwnedVmoMapper send_vmo;
  ASSERT_EQ(ZX_OK, send_vmo.CreateAndMap(tx_payload.size(), "test"));
  ASSERT_EQ(ZX_OK, send_vmo.vmo().set_prop_content_size(tx_payload.size()));
  memcpy(send_vmo.start(), tx_payload.data(), tx_payload.size());

  std::thread tx_thread([&] {
    auto res = client()->Send(send_vmo.Release());
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
  });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      pending = env.fake_dev_.fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 2u;
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    auto& ep = env.fake_dev_.fake_endpoint(kBulkInEp);
    EXPECT_EQ(ep.queued_request_sizes(), (std::vector<size_t>{kBulkRequestSize, 700}));
    auto first_chunk = ep.ReadPendingRequestData();
    ASSERT_TRUE(first_chunk.is_ok());
    EXPECT_EQ(*first_chunk,
              std::vector<uint8_t>(tx_payload.begin(), tx_payload.begin() + kBulkRequestSize));
    ep.RequestComplete(ZX_OK, kBulkRequestSize);

    auto second_chunk = ep.ReadPendingRequestData();
    ASSERT_TRUE(second_chunk.is_ok());
    EXPECT_EQ(*second_chunk,
              std::vector<uint8_t>(tx_payload.begin() + kBulkRequestSize, tx_payload.end()));
    ep.RequestComplete(ZX_OK, 700);
  });
  tx_thread.join();

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

class UsbFastbootExplicitGetInfoTest : public UsbFastbootFunctionTest {
 protected:
  void SetUp() override {
    driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
      env.fake_dev_.fake_endpoint(kBulkOutEp)
          .ExpectGetInfo(
              ZX_OK, fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk(
                         fuchsia_hardware_usb_endpoint::BulkEndpointInfo().supports_scatter_gather(
                             false)));
      env.fake_dev_.fake_endpoint(kBulkInEp).ExpectGetInfo(
          ZX_OK, fuchsia_hardware_usb_endpoint::EndpointInfo::WithControl({}));
    });
    UsbFastbootFunctionTest::SetUp();
  }
};

TEST_F(UsbFastbootExplicitGetInfoTest, NonScatterGatherOrNonBulkInfoFallsBackTo4KiB) {
  driver_test_.RunInDriverContext([](UsbFastbootFunction& driver) {
    EXPECT_EQ(driver.bulk_out_request_size(), kBulkRequestSize);
    EXPECT_EQ(driver.bulk_in_request_size(), kBulkRequestSize);
  });
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

class UsbFastbootScatterGatherTest : public UsbFastbootFunctionTest {
 protected:
  void SetUp() override {
    driver_test_.RunInEnvironmentTypeContext([](UsbFastbootEnvironment& env) {
      env.fake_dev_.fake_endpoint(kBulkOutEp).set_supports_scatter_gather(true);
      env.fake_dev_.fake_endpoint(kBulkInEp).set_supports_scatter_gather(true);
    });
    UsbFastbootFunctionTest::SetUp();
  }
};

TEST_F(UsbFastbootScatterGatherTest, ProbesScatterGatherBulkRequestSize) {
  driver_test_.RunInDriverContext([](UsbFastbootFunction& driver) {
    EXPECT_EQ(driver.bulk_out_request_size(), kScatterGatherBulkRequestSize);
    EXPECT_EQ(driver.bulk_in_request_size(), kScatterGatherBulkRequestSize);
  });
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootScatterGatherTest, MultiPageReceiveShortPacketBoundary) {
  EnableUsb();

  const size_t tail_bytes = 1500;
  const std::vector<uint8_t> payload = MakeTestPayload(kScatterGatherBulkRequestSize + tail_bytes);
  std::thread rx_thread([&] {
    auto res = client()->Receive(payload.size());
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
    ValidateVmoBytes(res.value()->data, payload);
  });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      pending = env.fake_dev_.fake_endpoint(kBulkOutEp).pending_request_count();
    });
    return pending == 2u;
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    auto& ep = env.fake_dev_.fake_endpoint(kBulkOutEp);
    EXPECT_EQ(ep.queued_request_sizes(),
              (std::vector<size_t>{kScatterGatherBulkRequestSize, 3 * kPacketSize}));
    ep.RequestComplete(
        ZX_OK,
        std::vector<uint8_t>(payload.begin(), payload.begin() + kScatterGatherBulkRequestSize));
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>(payload.begin() + kScatterGatherBulkRequestSize,
                                                   payload.end()));
  });

  rx_thread.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootScatterGatherTest, MultiPageReceiveExactPacketMultipleBoundary) {
  EnableUsb();

  const std::vector<uint8_t> payload = MakeTestPayload(kScatterGatherBulkRequestSize + kPacketSize);
  std::thread rx_thread([&] {
    auto res = client()->Receive(payload.size());
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
    ValidateVmoBytes(res.value()->data, payload);
  });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      pending = env.fake_dev_.fake_endpoint(kBulkOutEp).pending_request_count();
    });
    return pending == 2u;
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    auto& ep = env.fake_dev_.fake_endpoint(kBulkOutEp);
    EXPECT_EQ(ep.queued_request_sizes(),
              (std::vector<size_t>{kScatterGatherBulkRequestSize, kPacketSize}));
    ep.RequestComplete(
        ZX_OK,
        std::vector<uint8_t>(payload.begin(), payload.begin() + kScatterGatherBulkRequestSize));
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>(payload.begin() + kScatterGatherBulkRequestSize,
                                                   payload.end()));
  });

  rx_thread.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

TEST_F(UsbFastbootScatterGatherTest, MultiPageSendAfterSmallSend) {
  EnableUsb();

  // Send a small response first to exercise request-buffer size reset on subsequent multi-page TX.
  const std::string_view small_response = "OKAY0.4";
  {
    fzl::OwnedVmoMapper small_vmo;
    InitializeSendVmo(small_vmo, small_response);
    std::thread small_tx_thread([&] {
      auto res = client()->Send(small_vmo.Release());
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_ok());
    });
    driver_test_.runtime().RunUntil([&] {
      size_t pending = 0;
      driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
        pending = env.fake_dev_.fake_endpoint(kBulkInEp).pending_request_count();
      });
      return pending == 1u;
    });
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      auto& ep = env.fake_dev_.fake_endpoint(kBulkInEp);
      auto chunk = ep.ReadPendingRequestData();
      ASSERT_TRUE(chunk.is_ok());
      EXPECT_EQ(std::string_view(reinterpret_cast<const char*>(chunk->data()), chunk->size()),
                small_response);
      ep.RequestComplete(ZX_OK, small_response.size());
    });
    small_tx_thread.join();
  }

  const size_t tail_bytes = 1500;
  const std::vector<uint8_t> payload = MakeTestPayload(kScatterGatherBulkRequestSize + tail_bytes);
  fzl::OwnedVmoMapper send_vmo;
  ASSERT_EQ(ZX_OK, send_vmo.CreateAndMap(payload.size(), "test"));
  ASSERT_EQ(ZX_OK, send_vmo.vmo().set_prop_content_size(payload.size()));
  memcpy(send_vmo.start(), payload.data(), payload.size());

  std::thread tx_thread([&] {
    auto res = client()->Send(send_vmo.Release());
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
  });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
      pending = env.fake_dev_.fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 2u;
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbFastbootEnvironment& env) {
    auto& ep = env.fake_dev_.fake_endpoint(kBulkInEp);
    EXPECT_EQ(
        ep.queued_request_sizes(),
        (std::vector<size_t>{small_response.size(), kScatterGatherBulkRequestSize, tail_bytes}));

    auto first_chunk = ep.ReadPendingRequestData();
    ASSERT_TRUE(first_chunk.is_ok());
    EXPECT_EQ(*first_chunk, std::vector<uint8_t>(payload.begin(),
                                                 payload.begin() + kScatterGatherBulkRequestSize));
    ep.RequestComplete(ZX_OK, kScatterGatherBulkRequestSize);

    auto second_chunk = ep.ReadPendingRequestData();
    ASSERT_TRUE(second_chunk.is_ok());
    EXPECT_EQ(*second_chunk,
              std::vector<uint8_t>(payload.begin() + kScatterGatherBulkRequestSize, payload.end()));
    ep.RequestComplete(ZX_OK, tail_bytes);
  });

  tx_thread.join();
  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
}

}  // namespace
}  // namespace usb_fastboot_function
