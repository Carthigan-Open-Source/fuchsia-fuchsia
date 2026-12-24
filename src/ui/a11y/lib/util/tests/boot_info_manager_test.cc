// Copyright 2020 The Chromium Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/util/boot_info_manager.h"

#include <fidl/fuchsia.feedback/cpp/fidl.h>
#include <lib/sys/cpp/testing/component_context_provider.h>
#include <lib/vfs/cpp/service.h>

#include <future>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace accessibility_test {

class FakeLastRebootInfoProvider : public fidl::Server<fuchsia_feedback::LastRebootInfoProvider> {
 public:
  FakeLastRebootInfoProvider() = default;
  ~FakeLastRebootInfoProvider() override = default;

  void SetLastReboot(fuchsia_feedback::LastReboot last_reboot) {
    last_reboot_ = std::move(last_reboot);
  }

  fidl::ProtocolHandler<fuchsia_feedback::LastRebootInfoProvider> GetHandler(
      async_dispatcher_t* dispatcher) {
    return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  void Get(GetCompleter::Sync& completer) override { completer.Reply(last_reboot_); }

 private:
  fidl::ServerBindingGroup<fuchsia_feedback::LastRebootInfoProvider> bindings_;
  fuchsia_feedback::LastReboot last_reboot_;
};

class BootInfoManagerTest : public gtest::TestLoopFixture {
 public:
  BootInfoManagerTest() = default;
  ~BootInfoManagerTest() override = default;

  void SetUp() override {
    gtest::TestLoopFixture::SetUp();

    fake_last_reboot_info_provider_ = std::make_unique<FakeLastRebootInfoProvider>();

    context_provider_.service_directory_provider()->AddService(
        std::make_unique<vfs::Service>(fake_last_reboot_info_provider_->GetHandler(dispatcher())),
        fidl::DiscoverableProtocolName<fuchsia_feedback::LastRebootInfoProvider>);
    RunLoopUntilIdle();

    boot_info_manager_ = std::make_unique<a11y::BootInfoManager>(context_provider_.context());
    RunLoopUntilIdle();
  }

  bool CallLastRebootWasUserInitiatedAndGetResult() {
    // The BootInfoManager uses a synchronous fidl connection. In a prod
    // environment, the client and server would be running in separate
    // processes. However, in this test, unless we explicitly start a separate
    // thread for the client call, the server's response will be blocked.
    std::future<bool> result =
        std::async([this]() { return boot_info_manager_->LastRebootWasUserInitiated(); });

    while (result.wait_for(std::chrono::milliseconds(1)) != std::future_status::ready) {
      // Run the main thread's loop, allowing the server object to respond to requests.
      RunLoopUntilIdle();
    }
    return result.get();
  }

 protected:
  sys::testing::ComponentContextProvider context_provider_;
  std::unique_ptr<FakeLastRebootInfoProvider> fake_last_reboot_info_provider_;
  std::unique_ptr<a11y::BootInfoManager> boot_info_manager_;
};

TEST_F(BootInfoManagerTest, BootInfoManagerUserInitiated) {
  fuchsia_feedback::LastReboot last_reboot;
  last_reboot.reason(fuchsia_feedback::RebootReason::kUserRequest);
  fake_last_reboot_info_provider_->SetLastReboot(std::move(last_reboot));
  EXPECT_TRUE(CallLastRebootWasUserInitiatedAndGetResult());
}

TEST_F(BootInfoManagerTest, BootInfoManagerSystemInitiated) {
  fuchsia_feedback::LastReboot last_reboot;
  last_reboot.reason(fuchsia_feedback::RebootReason::kSystemUpdate);
  fake_last_reboot_info_provider_->SetLastReboot(std::move(last_reboot));
  EXPECT_FALSE(CallLastRebootWasUserInitiatedAndGetResult());
}

}  // namespace accessibility_test
