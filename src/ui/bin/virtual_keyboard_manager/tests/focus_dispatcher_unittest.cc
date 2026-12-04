// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/focus_dispatcher.h"

#include <fidl/fuchsia.ui.focus/cpp/fidl.h>
#include <fidl/fuchsia.ui.keyboard.focus/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/component/testing/cpp/service_directory_provider.h>
#include <lib/fit/function.h>
#include <lib/ui/scenic/cpp/view_ref_pair.h>

#include <vector>

#include <gtest/gtest.h>

#include "src/lib/fxl/macros.h"
#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/bin/virtual_keyboard_manager/focus_listener.h"
#include "src/ui/bin/virtual_keyboard_manager/tests/fakes/fake_keyboard_focus_controller.h"

namespace virtual_keyboard_manager {

using fuchsia_ui_focus::FocusChain;
using fuchsia_ui_focus::FocusChainListener;
using fuchsia_ui_focus::FocusChainListenerRegistry;
using fuchsia_ui_views::ViewRef;

class FakeFocusListener : public FocusListener {
 public:
  explicit FakeFocusListener(fit::function<void(ViewRef)> callback)
      : callback_(std::move(callback)), weak_ptr_factory_(this) {}
  void NotifyFocusChange(ViewRef focused_view) override { callback_(std::move(focused_view)); }
  fxl::WeakPtr<FakeFocusListener> GetWeakPtr() { return weak_ptr_factory_.GetWeakPtr(); }

 private:
  fit::function<void(ViewRef)> callback_;
  fxl::WeakPtrFactory<FakeFocusListener> weak_ptr_factory_;  // Must be last.
};

class FocusDispatcherTest : public gtest::RealLoopFixture,
                            public fidl::Server<FocusChainListenerRegistry> {
 public:
  FocusDispatcherTest()
      : svc_provider_(dispatcher()),
        focus_listener_(FakeFocusListener([this](ViewRef) { local_listener_notified_ = true; })) {}

  void SetUp() override {
    // Installs 'this' as a fake server for FocusChainListenerRegistry.
    ASSERT_EQ(ZX_OK,
              svc_provider_
                  .AddProtocol<FocusChainListenerRegistry>(focus_listener_registry_.CreateHandler(
                      this, dispatcher(), fidl::kIgnoreBindingClosure))
                  .status_value());

    SetUpKeyboardFocusController();

    // Finally, initializes the unit under test.
    focus_dispatch_ = std::make_unique<FocusDispatcher>(dispatcher(), svc_provider_.client_end(),
                                                        focus_listener_.GetWeakPtr());
  }

  virtual void SetUpKeyboardFocusController() {
    // Installs a fake receiver for keyboard focus events, and asks it to flip
    // a flag if a notification comes in.
    fake_keyboard_focus_controller_ =
        std::make_unique<testing::FakeKeyboardFocusController>(dispatcher(), svc_provider_);
    fake_keyboard_focus_controller_->SetOnNotify(
        [&](const ViewRef& view_ref) { keyboard_notification_received_ = true; });
  }

  // Implements `fuchsia.ui.focus.FocusChainListenerRegistry`, but only for a single
  // listener registration.
  void Register(RegisterRequest& request, RegisterCompleter::Sync& completer) override {
    focus_chain_listener_.Bind(std::move(request.listener()), dispatcher(),
                               &listener_event_handler_);
    register_calls_++;
  }

  void SendFocusChain(FocusChain focus_chain) {
    focus_chain_listener_->OnFocusChange({{.focus_chain = std::move(focus_chain)}})
        .Then([this](fidl::Result<FocusChainListener::OnFocusChange>& result) {
          EXPECT_TRUE(result.is_ok()) << result.error_value();
          focus_dispatched_++;
        });
  }

  void ChangeFocus(std::vector<ViewRef> view_refs) {
    FocusChain focus_chain;
    focus_chain.focus_chain(std::move(view_refs));
    SendFocusChain(std::move(focus_chain));
  }

  void SendEmptyFocus() {
    FocusChain focus_chain;
    SendFocusChain(std::move(focus_chain));
  }

  ViewRef MakeViewRef() { return std::move(scenic::cpp::ViewRefPair::New().view_ref); }

 protected:
  class ListenerEventHandler : public fidl::AsyncEventHandler<FocusChainListener> {
   public:
    void on_fidl_error(fidl::UnbindInfo error) override {
      FAIL() << "error while talking to focus chain listener: " << error;
    }
  };

  component::testing::ServiceDirectoryProvider svc_provider_;

  fidl::ServerBindingGroup<FocusChainListenerRegistry> focus_listener_registry_;

  std::unique_ptr<testing::FakeKeyboardFocusController> fake_keyboard_focus_controller_;

  // Declared before `focus_chain_listener_` so it outlives the client.
  ListenerEventHandler listener_event_handler_;

  // The client-end connection to a test FocusChainListener.
  fidl::Client<FocusChainListener> focus_chain_listener_;

  FakeFocusListener focus_listener_;

  // Class under test.
  // Must not be re-ordered before `focus_listener_`, as the FocusDispatcher's
  // reference to `focus_listener_` must not out-live `focus_listener_`.
  std::unique_ptr<FocusDispatcher> focus_dispatch_;

  bool keyboard_notification_received_{};
  int focus_dispatched_{};
  int register_calls_{};
  bool local_listener_notified_{};
};

TEST_F(FocusDispatcherTest, Forward) {
  // Give the opportunity for Register(...) to get called.
  RunLoopUntilIdle();
  ASSERT_NE(0, register_calls_) << "FocusDispatcher should call Register";

  std::vector<ViewRef> v;
  v.emplace_back(MakeViewRef());
  ChangeFocus(std::move(v));

  RunLoopUntilIdle();
  EXPECT_NE(0, focus_dispatched_) << "ChangeFocus should have dispatched OnFocusChange";
  EXPECT_TRUE(keyboard_notification_received_);
  EXPECT_TRUE(local_listener_notified_);
}

TEST_F(FocusDispatcherTest, DeferCallbackUntilKeyboardFocusControllerResponds) {
  RunLoopUntilIdle();
  ASSERT_NE(0, register_calls_) << "FocusDispatcher should call Register";

  fake_keyboard_focus_controller_->SetDeferNotifyResponse(true);

  std::vector<ViewRef> v;
  v.emplace_back(MakeViewRef());
  ChangeFocus(std::move(v));

  RunLoopUntilIdle();
  // The focus change callback should NOT have been called yet because we deferred the response.
  EXPECT_EQ(0, focus_dispatched_);
  EXPECT_TRUE(keyboard_notification_received_);
  EXPECT_TRUE(local_listener_notified_);

  // Now complete the notify.
  fake_keyboard_focus_controller_->CompleteNotify();

  RunLoopUntilIdle();
  // Now the focus change callback should have been called.
  EXPECT_NE(0, focus_dispatched_);
}

TEST_F(FocusDispatcherTest, DisconnectKeyboardFocusControllerInFlight) {
  RunLoopUntilIdle();
  ASSERT_NE(0, register_calls_) << "FocusDispatcher should call Register";

  fake_keyboard_focus_controller_->SetDeferNotifyResponse(true);

  std::vector<ViewRef> v;
  v.emplace_back(MakeViewRef());
  ChangeFocus(std::move(v));

  RunLoopUntilIdle();
  // The focus change callback should NOT have been called yet.
  EXPECT_EQ(0, focus_dispatched_);

  // Now disconnect the keyboard focus controller by resetting it.
  fake_keyboard_focus_controller_.reset();

  RunLoopUntilIdle();
  // The channel closure should have triggered the deferred callback.
  EXPECT_NE(0, focus_dispatched_);
}

TEST_F(FocusDispatcherTest, DisconnectKeyboardFocusControllerBeforeChangeFocus) {
  RunLoopUntilIdle();
  ASSERT_NE(0, register_calls_) << "FocusDispatcher should call Register";

  // Disconnect the controller right before ChangeFocus() without draining the
  // loop in between.
  fake_keyboard_focus_controller_.reset();

  std::vector<ViewRef> v;
  v.emplace_back(MakeViewRef());
  ChangeFocus(std::move(v));

  RunLoopUntilIdle();
  EXPECT_EQ(1, focus_dispatched_);
  EXPECT_TRUE(local_listener_notified_);

  // Verify FocusChainListener remains bound for subsequent focus changes.
  std::vector<ViewRef> v2;
  v2.emplace_back(MakeViewRef());
  ChangeFocus(std::move(v2));

  RunLoopUntilIdle();
  EXPECT_EQ(2, focus_dispatched_);
}

class FocusDispatcherControllerChannelTest : public FocusDispatcherTest {
 protected:
  void SetUpKeyboardFocusController() override {
    ASSERT_EQ(ZX_OK, svc_provider_
                         .AddProtocol<fuchsia_ui_keyboard_focus::Controller>(
                             [this](fidl::ServerEnd<fuchsia_ui_keyboard_focus::Controller> server) {
                               controller_server_end_ = std::move(server);
                             })
                         .status_value());
  }

  fidl::ServerEnd<fuchsia_ui_keyboard_focus::Controller> controller_server_end_;
};

TEST_F(FocusDispatcherControllerChannelTest, DisconnectKeyboardFocusControllerBeforeNotify) {
  RunLoopUntilIdle();
  ASSERT_NE(0, register_calls_) << "FocusDispatcher should call Register";
  ASSERT_TRUE(controller_server_end_.is_valid());

  std::vector<ViewRef> v;
  v.emplace_back(MakeViewRef());
  // Queue OnFocusChange() before closing the Controller channel synchronously so
  // OnFocusChange() runs first and calls `Notify()`, failing on send while
  // `on_fidl_error()` resets `keyboard_focus_ctl_`.
  ChangeFocus(std::move(v));
  controller_server_end_.reset();

  RunLoopUntilIdle();
  EXPECT_EQ(1, focus_dispatched_);
  EXPECT_TRUE(local_listener_notified_);

  // Verify FocusChainListener remains bound for subsequent focus changes.
  std::vector<ViewRef> v2;
  v2.emplace_back(MakeViewRef());
  ChangeFocus(std::move(v2));

  RunLoopUntilIdle();
  EXPECT_EQ(2, focus_dispatched_);
}

TEST_F(FocusDispatcherTest, EmptyFocusChain) {
  RunLoopUntilIdle();
  ASSERT_NE(0, register_calls_) << "FocusDispatcher should call Register";

  ChangeFocus({});

  RunLoopUntilIdle();
  EXPECT_NE(0, focus_dispatched_) << "ChangeFocus should have dispatched OnFocusChange";

  // Nothing is called with an empty focus chain.
  EXPECT_FALSE(keyboard_notification_received_);
}

TEST_F(FocusDispatcherTest, UnsetFocusChain) {
  RunLoopUntilIdle();
  ASSERT_NE(0, register_calls_) << "FocusDispatcher should call Register";

  SendEmptyFocus();

  RunLoopUntilIdle();
  EXPECT_NE(0, focus_dispatched_) << "ChangeFocus should have dispatched OnFocusChange";

  // Nothing is called with an empty focus chain.
  EXPECT_FALSE(keyboard_notification_received_);
}

}  // namespace virtual_keyboard_manager
