// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.input.virtualkeyboard/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/ui/scenic/cpp/view_ref_pair.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <optional>
#include <tuple>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_controller.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_coordinator.h"

namespace virtual_keyboard_manager {
namespace virtual_keyboard_fidl {
namespace {

template <typename Protocol>
class ErrorRecorder : public fidl::AsyncEventHandler<Protocol> {
 public:
  void on_fidl_error(fidl::UnbindInfo error) override { status_ = error.status(); }
  zx_status_t status() const { return status_; }

 private:
  zx_status_t status_ = ZX_OK;
};

// Tests the virtual keyboard subsystem through the FIDL interfaces exposed
// by the objects that compose the subsystem.
class VirtualKeyboardFidlTest : public gtest::TestLoopFixture {
 protected:
  VirtualKeyboardFidlTest() : outgoing_(dispatcher()), coordinator_(dispatcher(), &outgoing_) {
    auto [root_client, root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ZX_ASSERT(outgoing_.Serve(std::move(root_server)).is_ok());
    auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    fidl::OneWayStatus status =
        fidl::WireCall(root_client)
            ->Open("svc",
                   fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory,
                   {}, svc_server.TakeChannel());
    ZX_ASSERT(status.ok());
    svc_client_ = std::move(svc_client);
  }

  template <typename Protocol>
  fidl::ClientEnd<Protocol> ConnectToPublicService() {
    auto client_end = component::ConnectAt<Protocol>(svc_client_.borrow());
    ZX_ASSERT(client_end.is_ok());
    return std::move(*client_end);
  }

  auto CreateManagerClient(
      fidl::AsyncEventHandler<fuchsia_input_virtualkeyboard::Manager>* event_handler = nullptr) {
    return fidl::Client<fuchsia_input_virtualkeyboard::Manager>(
        ConnectToPublicService<fuchsia_input_virtualkeyboard::Manager>(), dispatcher(),
        event_handler);
  }

  std::tuple<fidl::Client<fuchsia_input_virtualkeyboard::Controller>, fuchsia_ui_views::ViewRef,
             fuchsia_ui_views::ViewRefControl>
  CreateControllerClient(
      fidl::AsyncEventHandler<fuchsia_input_virtualkeyboard::Controller>* event_handler = nullptr,
      fuchsia_input_virtualkeyboard::TextType initial_text_type =
          fuchsia_input_virtualkeyboard::TextType::kAlphanumeric) {
    // Connect to `ControllerCreator` protocol.
    fidl::Client<fuchsia_input_virtualkeyboard::ControllerCreator> controller_creator(
        ConnectToPublicService<fuchsia_input_virtualkeyboard::ControllerCreator>(), dispatcher());

    // Create a `Controller`.
    auto [controller_client, controller_server] =
        fidl::Endpoints<fuchsia_input_virtualkeyboard::Controller>::Create();
    auto view_ref_pair = scenic::cpp::ViewRefPair::New();
    EXPECT_TRUE(controller_creator
                    ->Create({{.view_ref = scenic::cpp::CloneViewRef(view_ref_pair.view_ref),
                               .text_type = initial_text_type,
                               .controller_request = std::move(controller_server)}})
                    .is_ok());

    return {fidl::Client<fuchsia_input_virtualkeyboard::Controller>(std::move(controller_client),
                                                                    dispatcher(), event_handler),
            std::move(view_ref_pair.view_ref), std::move(view_ref_pair.control_ref)};
  }

  void UpdateFocusedView(fuchsia_ui_views::ViewRef focused_view) {
    coordinator_.NotifyFocusChange(std::move(focused_view));
  }

 private:
  component::OutgoingDirectory outgoing_;
  FidlBoundVirtualKeyboardCoordinator coordinator_;
  fidl::ClientEnd<fuchsia_io::Directory> svc_client_;
};

// Tests which verify that the virtual keyboard subsystem registers the `Discoverable`
// protocols in the `fuchsia.input.virtualkeyboard` library.
namespace protocol_registration {
TEST_F(VirtualKeyboardFidlTest, RegistersControllerCreatorService) {
  ErrorRecorder<fuchsia_input_virtualkeyboard::ControllerCreator> creator_error;
  fidl::Client<fuchsia_input_virtualkeyboard::ControllerCreator> controller_creator(
      ConnectToPublicService<fuchsia_input_virtualkeyboard::ControllerCreator>(), dispatcher(),
      &creator_error);

  auto [controller_client, controller_server] =
      fidl::Endpoints<fuchsia_input_virtualkeyboard::Controller>::Create();
  auto view_ref_pair = scenic::cpp::ViewRefPair::New();
  ASSERT_TRUE(controller_creator
                  ->Create({{.view_ref = std::move(view_ref_pair.view_ref),
                             .text_type = fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
                             .controller_request = std::move(controller_server)}})
                  .is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, creator_error.status())
      << "status = " << zx_status_get_string(creator_error.status());
}

TEST_F(VirtualKeyboardFidlTest, RegistersManagerService) {
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_error;
  auto manager = CreateManagerClient(&manager_error);
  manager
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, manager_error.status())
      << "status = " << zx_status_get_string(manager_error.status());
}
}  // namespace protocol_registration

// Tests which validate how connections to `fuchsia.input.virtualkeyboard.Controller` are handled.
namespace fuchsia_input_virtualkeyboard_controller_connections {
TEST_F(VirtualKeyboardFidlTest, ClosingCreatorDoesNotCloseController) {
  // Note: this test creates the controller manually (instead of using CreateControllerClient()),
  // because this test
  // a) wants to set an error handler on the ControllerCreator
  // b) wants to be explicit about the lifetime of the ControllerCreator

  // Connect to `ControllerCreator` protocol.
  fidl::Client<fuchsia_input_virtualkeyboard::ControllerCreator> controller_creator(
      ConnectToPublicService<fuchsia_input_virtualkeyboard::ControllerCreator>(), dispatcher());

  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_error;
  auto [controller_client, controller_server] =
      fidl::Endpoints<fuchsia_input_virtualkeyboard::Controller>::Create();
  fidl::Client<fuchsia_input_virtualkeyboard::Controller> controller(
      std::move(controller_client), dispatcher(), &controller_error);
  auto view_ref_pair1 = scenic::cpp::ViewRefPair::New();
  ASSERT_TRUE(controller_creator
                  ->Create({{.view_ref = std::move(view_ref_pair1.view_ref),
                             .text_type = fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
                             .controller_request = std::move(controller_server)}})
                  .is_ok());
  RunLoopUntilIdle();

  // Close the `ControllerCreator` connection.
  controller_creator = {};
  RunLoopUntilIdle();

  // Call a method on the `Controller`, and verify no error occurred.
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, controller_error.status())
      << "status = " << zx_status_get_string(controller_error.status());
}

TEST_F(VirtualKeyboardFidlTest, MultipleControllersAreSupported) {
  // Create first controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller1_error;
  auto [controller1, view_ref1, view_ref_control1] = CreateControllerClient(&controller1_error);
  RunLoopUntilIdle();

  // Create second controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller2_error;
  auto [controller2, view_ref2, view_ref_control2] = CreateControllerClient(&controller2_error);
  RunLoopUntilIdle();

  // Verify that the first controller can invoke a method.
  ASSERT_TRUE(controller1->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, controller1_error.status())
      << "status = " << zx_status_get_string(controller1_error.status());

  // Verify that the second controller can invoke a method.
  ASSERT_TRUE(controller2->RequestHide().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, controller2_error.status())
      << "status = " << zx_status_get_string(controller2_error.status());
}

TEST_F(VirtualKeyboardFidlTest, DuplicateControllerForSameViewRefFails) {
  fidl::Client<fuchsia_input_virtualkeyboard::ControllerCreator> controller_creator(
      ConnectToPublicService<fuchsia_input_virtualkeyboard::ControllerCreator>(), dispatcher());

  auto view_ref_pair = scenic::cpp::ViewRefPair::New();

  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller1_error;
  auto [controller1_client, controller1_server] =
      fidl::Endpoints<fuchsia_input_virtualkeyboard::Controller>::Create();
  fidl::Client<fuchsia_input_virtualkeyboard::Controller> controller1(
      std::move(controller1_client), dispatcher(), &controller1_error);
  ASSERT_TRUE(controller_creator
                  ->Create({{.view_ref = scenic::cpp::CloneViewRef(view_ref_pair.view_ref),
                             .text_type = fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
                             .controller_request = std::move(controller1_server)}})
                  .is_ok());

  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller2_error;
  auto [controller2_client, controller2_server] =
      fidl::Endpoints<fuchsia_input_virtualkeyboard::Controller>::Create();
  fidl::Client<fuchsia_input_virtualkeyboard::Controller> controller2(
      std::move(controller2_client), dispatcher(), &controller2_error);
  ASSERT_TRUE(controller_creator
                  ->Create({{.view_ref = scenic::cpp::CloneViewRef(view_ref_pair.view_ref),
                             .text_type = fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
                             .controller_request = std::move(controller2_server)}})
                  .is_ok());

  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, controller1_error.status());
  ASSERT_EQ(ZX_ERR_ALREADY_EXISTS, controller2_error.status());
}
}  // namespace fuchsia_input_virtualkeyboard_controller_connections

// Tests that verify the behavior of the methods of `fuchsia.input.virtualkeyboard.Controller`.
//
// Note: these tests focus on the values/errors returned by Controller methods, _not_ how these
// methods affect values returned to calls on other protocols.
//
// To see, for example, how Controller.RequestShow() resolves a hanging get call to
// Manager.WatchtypeAndVisibility(), see the fuchsia_input_virtualkeyboard_manager_methods
// tests.
namespace fuchsia_input_virtualkeyboard_controller_methods {

TEST_F(VirtualKeyboardFidlTest, SetTextTypeDoesNotError) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_error;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_error);

  // Invoke SetTextType(), and verify there is no error on the channel.
  ASSERT_TRUE(
      controller->SetTextType({{.text_type = fuchsia_input_virtualkeyboard::TextType::kPhone}})
          .is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, controller_error.status())
      << "status = " << zx_status_get_string(controller_error.status());
}

TEST_F(VirtualKeyboardFidlTest, RequestShowDoesNotError) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_error;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_error);

  // Invoke RequestShow(), and verify there is no error on the channel.
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, controller_error.status())
      << "status = " << zx_status_get_string(controller_error.status());
}

TEST_F(VirtualKeyboardFidlTest, RequestHideDoesNotError) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_error;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_error);

  // Invoke RequestHide(), and verify there is no error on the channel.
  ASSERT_TRUE(controller->RequestHide().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, controller_error.status())
      << "status = " << zx_status_get_string(controller_error.status());
}

TEST_F(VirtualKeyboardFidlTest, WatchVisibility_FirstCallReturnsImmediately) {
  // Create controller.
  auto [controller, view_ref, view_ref_control] = CreateControllerClient();

  // Send watch.
  bool got_watch_visibility_result = false;
  controller->WatchVisibility().Then([&got_watch_visibility_result](auto& result) {
    EXPECT_TRUE(result.is_ok());
    got_watch_visibility_result = true;
  });
  RunLoopUntilIdle();

  // Verify watch completed immediately.
  ASSERT_TRUE(got_watch_visibility_result);
}

TEST_F(VirtualKeyboardFidlTest, WatchVisibility_SecondCallHangs) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_error;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_error);

  // Send first watch, which completes immediately.
  controller->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Send second watch, which hangs.
  bool got_watch_visibility_result = false;
  controller->WatchVisibility().Then([&got_watch_visibility_result](auto& result) {
    EXPECT_TRUE(result.is_ok());
    got_watch_visibility_result = true;
  });
  RunLoopUntilIdle();
  ASSERT_FALSE(got_watch_visibility_result);
  ASSERT_EQ(ZX_OK, controller_error.status())
      << "status = " << zx_status_get_string(controller_error.status());
}

TEST_F(VirtualKeyboardFidlTest, WatchVisibility_SecondCallIsResolvedByOwnRequestShow) {
  // Create controller.
  auto [controller, view_ref, view_ref_control] = CreateControllerClient();
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));

  // Send first watch, which completes immediately.
  controller->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Second second watch, and let it hang.
  bool got_watch_visibility_result = false;
  controller->WatchVisibility().Then([&got_watch_visibility_result](auto& result) {
    EXPECT_TRUE(result.is_ok());
    got_watch_visibility_result = true;
  });
  RunLoopUntilIdle();

  // Request the keyboard to be shown. This changes the state of the keyboard, since
  // the default state is hidden.
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();

  // Verify that the watch completed.
  //
  // Note: when we incorporate focus state into VirtualKeyboardCoordinator, we'll need
  // to update this test. (The watch should not complete until the `View` associated with
  // `view_ref_pair` has focus.)
  ASSERT_TRUE(got_watch_visibility_result);
}

TEST_F(VirtualKeyboardFidlTest, WatchVisibility_SecondCallIsNotResolvedByOwnRequestHide) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_error;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_error);
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));

  // Send first watch, which completes immediately.
  controller->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Second second watch, and let it hang.
  bool got_watch_visibility_result = false;
  controller->WatchVisibility().Then([&got_watch_visibility_result](auto& result) {
    EXPECT_TRUE(result.is_ok());
    got_watch_visibility_result = true;
  });
  RunLoopUntilIdle();

  // Request the keyboard to be hidden. This does _not_ change the state of the keyboard,
  // since the default state is also hidden.
  ASSERT_TRUE(controller->RequestHide().is_ok());
  RunLoopUntilIdle();

  // Verify that the watch did not complete.
  ASSERT_FALSE(got_watch_visibility_result);
  ASSERT_EQ(ZX_OK, controller_error.status())
      << "status = " << zx_status_get_string(controller_error.status());
}

TEST_F(VirtualKeyboardFidlTest,
       WatchVisibility_SecondCallIsResolvedByManagerReportOfUserInteraction) {
  // Create controller.
  auto [controller, view_ref, view_ref_control] = CreateControllerClient();
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));

  // Send first watch, which completes immediately.
  controller->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Second second watch, and let it hang.
  bool got_watch_visibility_result = false;
  controller->WatchVisibility().Then([&got_watch_visibility_result](auto& result) {
    EXPECT_TRUE(result.is_ok());
    got_watch_visibility_result = true;
  });
  RunLoopUntilIdle();

  // Create Manager, and call Notify().
  auto manager = CreateManagerClient();
  manager
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Verify that the watch completed.
  ASSERT_TRUE(got_watch_visibility_result);
}

TEST_F(VirtualKeyboardFidlTest, WatchVisibility_OnlyFocusedControllerIsToldOfUserInteraction) {
  // Create controller.
  auto [controller1, view_ref1, view_ref_control1] = CreateControllerClient();
  auto [controller2, view_ref2, view_ref_control2] = CreateControllerClient();

  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref1));

  // Send first watch for each controller, which completes immediately.
  controller1->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  controller2->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Second second watch on each controller, and let them hang.
  bool c1_got_watch_visibility_result = false;
  bool c2_got_watch_visibility_result = false;
  controller1->WatchVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    c1_got_watch_visibility_result = true;
  });
  controller2->WatchVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    c2_got_watch_visibility_result = true;
  });
  RunLoopUntilIdle();

  // Create Manager, and call Notify().
  auto manager = CreateManagerClient();
  manager
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Verify that only the focused controller received the notification.
  ASSERT_TRUE(c1_got_watch_visibility_result);
  ASSERT_FALSE(c2_got_watch_visibility_result);
}

}  // namespace fuchsia_input_virtualkeyboard_controller_methods

// Tests which validate how connections to `fuchsia.input.virtualkeyboard.Manager` are handled.
namespace fuchsia_input_virtualkeyboard_manager_connections {
TEST_F(VirtualKeyboardFidlTest, FirstManagerClientHasPriority) {
  // First client tries to connect.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> client1_error;
  auto client1 = CreateManagerClient(&client1_error);
  RunLoopUntilIdle();

  // Second client tries to connect.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> client2_error;
  auto client2 = CreateManagerClient(&client2_error);
  RunLoopUntilIdle();

  // Both clients try to call `Notify()`.
  client1
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([](auto& result) {});
  client2
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([](auto& result) {});
  RunLoopUntilIdle();

  ASSERT_EQ(ZX_OK, client1_error.status())
      << "status = " << zx_status_get_string(client1_error.status());
  ASSERT_NE(ZX_OK, client2_error.status())
      << "status = " << zx_status_get_string(client2_error.status());
}

TEST_F(VirtualKeyboardFidlTest, NewManagerClientCanConnectAndNotifyAfterFirstDisconnects) {
  {
    // First client connects and calls Notify().
    ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> status;
    auto client = CreateManagerClient(&status);
    client
        ->Notify(
            {{.is_visible = true,
              .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
        .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
    RunLoopUntilIdle();
    ASSERT_EQ(ZX_OK, status.status()) << "status = " << zx_status_get_string(status.status());
  }

  // Run event loop, to process side-effects of `client` going away.
  RunLoopUntilIdle();

  {
    // Second client connects and calls Notify().
    ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> status;
    auto client = CreateManagerClient(&status);
    client
        ->Notify(
            {{.is_visible = true,
              .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
        .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
    RunLoopUntilIdle();
    ASSERT_EQ(ZX_OK, status.status()) << "status = " << zx_status_get_string(status.status());
  }
}

TEST_F(VirtualKeyboardFidlTest, NewManagerClientCanConnectAndWatchAfterFirstDisconnects) {
  {
    // Create first Manager client, and have the client call WatchTypeAndVisibility().
    ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> status;
    auto client = CreateManagerClient(&status);
    bool did_watch_complete = false;
    client->WatchTypeAndVisibility().Then([&did_watch_complete](auto& result) {
      EXPECT_TRUE(result.is_ok());
      did_watch_complete = true;
    });

    // Manager client connection should be ok, and the client's WatchTypeAndVisibility() call
    // should have returned.
    RunLoopUntilIdle();
    ASSERT_EQ(ZX_OK, status.status()) << "status = " << zx_status_get_string(status.status());
    ASSERT_TRUE(did_watch_complete);
  }

  // Run event loop, to process side-effects of `client` going away.
  RunLoopUntilIdle();

  {
    // Create second Manager client, and have the client call WatchTypeAndVisibility().
    ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> status;
    auto client = CreateManagerClient(&status);
    bool did_watch_complete = false;
    client->WatchTypeAndVisibility().Then([&did_watch_complete](auto& result) {
      EXPECT_TRUE(result.is_ok());
      did_watch_complete = true;
    });

    // Manager client connection should be ok, and the client's WatchTypeAndVisibility() call
    // should have returned.
    RunLoopUntilIdle();
    ASSERT_EQ(ZX_OK, status.status()) << "status = " << zx_status_get_string(status.status());
    ASSERT_TRUE(did_watch_complete);
  }
}

TEST_F(VirtualKeyboardFidlTest, ManagerDisconnectsOnConcurrentWatches) {
  // Connect client.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> status;
  auto client = CreateManagerClient(&status);

  // Send first watch, which completes immediately.
  client->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Now, set up two concurrent watches.
  client->WatchTypeAndVisibility().Then([](auto& result) {});
  client->WatchTypeAndVisibility().Then([](auto& result) {});
  RunLoopUntilIdle();

  // Verify that the channel was closed, with the expected epitaph.
  ASSERT_EQ(ZX_ERR_BAD_STATE, status.status())
      << "status = " << zx_status_get_string(status.status());
}

TEST_F(VirtualKeyboardFidlTest, ClientDisconnectionNotifiesControllersThatKeyboardIsHidden) {
  // Create controller, and set visibility to true.
  auto [controller, view_ref, view_ref_control] = CreateControllerClient();
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();

  // Send a watch request, which will complete immediately.
  std::optional<bool> first_watcher_visibility;
  controller->WatchVisibility().Then([&first_watcher_visibility](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      first_watcher_visibility = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  ASSERT_EQ(true, first_watcher_visibility);

  // Create manager.
  std::optional<fidl::Client<fuchsia_input_virtualkeyboard::Manager>> manager =
      CreateManagerClient();

  // Set up a watch.
  std::optional<bool> second_visibility_result;
  controller->WatchVisibility().Then([&second_visibility_result](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      second_visibility_result = result->is_visible();
    }
  });
  RunLoopUntilIdle();

  // Disconnect the manager.
  manager.reset();
  RunLoopUntilIdle();

  // Verify that the controller learned that the keyboard was hidden.
  ASSERT_EQ(false, second_visibility_result);
}

TEST_F(VirtualKeyboardFidlTest, NewManagerClientCanConnectAfterFirstIsDisconnectedByError) {
  // Connect client, and set up concurrent watches.
  auto client1 = CreateManagerClient();

  // Send first watch, which completes immediately.
  client1->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Set up two concurrent watches, to force closure of client1.
  client1->WatchTypeAndVisibility().Then([](auto& result) {});
  client1->WatchTypeAndVisibility().Then([](auto& result) {});
  RunLoopUntilIdle();

  // Second client connects and calls Notify().
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> status;
  auto client2 = CreateManagerClient(&status);
  client2
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, status.status()) << "status = " << zx_status_get_string(status.status());
}
}  // namespace fuchsia_input_virtualkeyboard_manager_connections

// Tests that verify the behavior of the methods of `fuchsia.input.virtualkeyboard.Manager`.
//
// Note: these tests focus on the values/errors returned by Manager methods, _not_ how these
// methods affect values returned to calls on other protocols.
//
// To see, for example, how Manager.Notify() resolves a hanging get call to
// Controller.WatchVisibility(), see the fuchsia_input_virtualkeyboard_controller_methods
// tests.
namespace fuchsia_input_virtualkeyboard_manager_methods {

TEST_F(VirtualKeyboardFidlTest, WatchTypeAndVisibility_FirstCallReturnsImmediately) {
  auto manager = CreateManagerClient();
  bool was_called = false;
  manager->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardFidlTest, WatchTypeAndVisibility_SecondCallHangs) {
  // Create manager.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Send first watch, which completes immediately.
  manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });

  // Send second watch, which hangs.
  bool was_called = false;
  manager->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_FALSE(was_called);
  ASSERT_EQ(ZX_OK, manager_status.status())
      << "status = " << zx_status_get_string(manager_status.status());
}

TEST_F(VirtualKeyboardFidlTest, WatchTypeAndVisibility_SecondCallIsResolvedByRequestShow) {
  // Create manager.
  auto manager = CreateManagerClient();

  // Send first watch, which completes immediately.
  manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });

  // Send second watch, which hangs.
  bool was_called = false;
  manager->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();

  // Create a Controller, and ask for the keyboard to be shown. This changes the state of
  // the keyboard, since the default state is hidden.
  auto [controller, view_ref, view_ref_control] = CreateControllerClient();
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();

  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardFidlTest, WatchTypeAndVisibility_SecondCallIsNotResolvedByRequestHide) {
  // Create manager.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Send first watch, which completes immediately.
  manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });

  // Send second watch, which hangs.
  bool was_called = false;
  manager->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();

  // Create a Controller, and ask for the keyboard to be hidden. This does _not_ change the
  // state of the keyboard, since the default state is also hidden.
  auto [controller, view_ref, view_ref_control] = CreateControllerClient();
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  ASSERT_TRUE(controller->RequestHide().is_ok());
  RunLoopUntilIdle();

  ASSERT_FALSE(was_called);
  ASSERT_EQ(ZX_OK, manager_status.status())
      << "status = " << zx_status_get_string(manager_status.status());
}

TEST_F(VirtualKeyboardFidlTest, WatchTypeAndVisibility_SecondCallIsResolvedBySetTextType) {
  // Create manager.
  auto manager = CreateManagerClient();

  // Send first watch, which completes immediately.
  manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });

  // Send second watch, which hangs.
  bool was_called = false;
  manager->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();

  // Create a Controller, then change the text type.
  auto [controller, view_ref, view_ref_control] =
      CreateControllerClient(nullptr, fuchsia_input_virtualkeyboard::TextType::kNumeric);
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  ASSERT_TRUE(
      controller->SetTextType({{.text_type = fuchsia_input_virtualkeyboard::TextType::kPhone}})
          .is_ok());
  RunLoopUntilIdle();

  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardFidlTest, WatchTypeAndVisibility_ReceivesConfigSetBeforeManagerConnection) {
  // Create a Controller, and request that the keyboard be shown.
  auto [controller, view_ref, view_ref_control] =
      CreateControllerClient(nullptr, fuchsia_input_virtualkeyboard::TextType::kNumeric);
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();

  // Create manager.
  auto manager = CreateManagerClient();

  // Try to get the visibility of the keyboard.
  std::optional<bool> is_visible;
  manager->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      is_visible = result->is_visible();
    }
  });
  RunLoopUntilIdle();

  ASSERT_EQ(true, is_visible);
}

TEST_F(VirtualKeyboardFidlTest,
       WatchTypeAndVisibility_SecondNewManagerDoesNotReceiveBufferedConfig) {
  // Create a Controller, and request that the keyboard be shown.
  auto [controller, view_ref, view_ref_control] =
      CreateControllerClient(nullptr, fuchsia_input_virtualkeyboard::TextType::kNumeric);
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();

  {
    // Create first manager.
    auto manager = CreateManagerClient();

    // Get configuration.
    manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
    RunLoopUntilIdle();
  }

  {
    // Create second manager.
    auto manager = CreateManagerClient();

    // Get configuration.
    std::optional<fuchsia_input_virtualkeyboard::TextType> text_type;
    manager->WatchTypeAndVisibility().Then([&](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        text_type = result->text_type();
      }
    });
    RunLoopUntilIdle();
    ASSERT_NE(fuchsia_input_virtualkeyboard::TextType::kNumeric, text_type);
  }
}

TEST_F(VirtualKeyboardFidlTest,
       WatchTypeAndVisibility_GetsCorrectVisibilityAfterRaceOnProgrammaticChangeNotification) {
  // Create controller and manager.
  auto [controller, view_ref, view_ref_control] =
      CreateControllerClient(nullptr, fuchsia_input_virtualkeyboard::TextType::kNumeric);
  auto manager = CreateManagerClient();
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));

  // Request the keyboard to be hidden.
  ASSERT_TRUE(controller->RequestHide().is_ok());
  RunLoopUntilIdle();

  // Request the keyboard to be shown.
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();

  // Echo back the first request. We deliberately send this _after_ the RequestShow() above.
  manager
      ->Notify({{.is_visible = false,
                 .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kProgrammatic}})
      .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Modify the text type.
  ASSERT_TRUE(
      controller->SetTextType({{.text_type = fuchsia_input_virtualkeyboard::TextType::kPhone}})
          .is_ok());
  RunLoopUntilIdle();

  // Verify that the keyboard is still shown.
  std::optional<bool> actual_visibility;
  manager->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      actual_visibility = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  ASSERT_EQ(true, actual_visibility);
}

TEST_F(VirtualKeyboardFidlTest, NotifyIsAcked) {
  bool got_ack = false;
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> status;
  auto manager = CreateManagerClient(&status);
  manager
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([&got_ack](auto& result) {
        EXPECT_TRUE(result.is_ok());
        got_ack = true;
      });
  RunLoopUntilIdle();
  ASSERT_EQ(ZX_OK, status.status()) << "status = " << zx_status_get_string(status.status());
  ASSERT_EQ(true, got_ack);
}
}  // namespace fuchsia_input_virtualkeyboard_manager_methods

// Tests which validate the virtual keyboard subsystem's response to focus changes.
namespace focus_management {
TEST_F(VirtualKeyboardFidlTest, TellsManagerToHideKeyboardOnFocusChange) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_status;
  auto [controller, view_ref1, view_ref_control1] = CreateControllerClient(&controller_status);
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref1));

  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Invoke RequestShow(), and verify that manager learns that the keyboard is shown.
  {
    std::optional<bool> actual_visibility;
    ASSERT_TRUE(controller->RequestShow().is_ok());
    manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, controller_status.status());
    EXPECT_EQ(ZX_OK, manager_status.status());
    ASSERT_EQ(true, actual_visibility);
  }

  // Update focus and verify that manager learns that the keyboard is hidden.
  {
    auto [view_ref_control2, view_ref2] = scenic::cpp::ViewRefPair::New();
    std::optional<bool> actual_visibility;
    UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref2));
    manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, manager_status.status());
    ASSERT_EQ(false, actual_visibility);
  }
}

TEST_F(VirtualKeyboardFidlTest, TellsControllerKeyboardIsHiddenOnFocusChange) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_status;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_status);
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));

  // Invoke RequestShow(), and verify that controller learns that the keyboard is shown.
  {
    std::optional<bool> actual_visibility;
    ASSERT_TRUE(controller->RequestShow().is_ok());
    controller->WatchVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, controller_status.status());
    ASSERT_EQ(true, actual_visibility);
  }

  // Update focus and verify that controller learns that the keyboard is hidden.
  {
    std::optional<bool> actual_visibility;
    auto [view_ref_control2, view_ref2] = scenic::cpp::ViewRefPair::New();
    UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref2));
    controller->WatchVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, controller_status.status());
    ASSERT_EQ(false, actual_visibility);
  }
}

TEST_F(VirtualKeyboardFidlTest, SkipsHideOnSpuriousFocusChange) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_status;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_status);
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));

  // Create manager.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Invoke RequestShow(), and verify that manager learns that the keyboard is shown.
  {
    std::optional<bool> manager_visibility;
    ASSERT_TRUE(controller->RequestShow().is_ok());
    manager->WatchTypeAndVisibility().Then([&manager_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        manager_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, controller_status.status());
    EXPECT_EQ(true, manager_visibility);
  }

  // Send spurious focus update, and verify that neither controller nor manager is told
  // that the keyboard is hidden.
  {
    std::optional<bool> controller_visibility;
    std::optional<bool> manager_visibility;
    UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
    controller->WatchVisibility().Then([&controller_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        controller_visibility = result->is_visible();
      }
    });
    manager->WatchTypeAndVisibility().Then([&manager_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        manager_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, controller_status.status());
    EXPECT_NE(false, controller_visibility);
    EXPECT_NE(false, manager_visibility);
  }
}

TEST_F(VirtualKeyboardFidlTest, TellsManagerToShowKeyboardOnFocusChangeWithPendingShow) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_status;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_status);

  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Read and discard initial visibility.
  manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Invoke RequestShow() before focusing `view_ref`, and verify that manager is not asked
  // to show the keyboard yet.
  std::optional<bool> actual_visibility;
  ASSERT_TRUE(controller->RequestShow().is_ok());
  manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      actual_visibility = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, controller_status.status());
  EXPECT_EQ(ZX_OK, manager_status.status());
  ASSERT_EQ(std::nullopt, actual_visibility);

  // Update focus and verify that manager is asked to show the keyboard.
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  RunLoopUntilIdle();  // Complete WatchTypeAndVisibility() from previous block.
  EXPECT_EQ(ZX_OK, manager_status.status());
  ASSERT_EQ(true, actual_visibility);
}

TEST_F(VirtualKeyboardFidlTest, OnlyAppliesPendingShowOnce) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_status;
  auto [controller, view_ref, view_ref_control] = CreateControllerClient(&controller_status);

  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Read and discard initial visibility.
  manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Invoke RequestShow() before focusing `view_ref`. This causes the request to be
  // buffered in the VirtualKeyboardCoordinator.
  ASSERT_TRUE(controller->RequestShow().is_ok());
  RunLoopUntilIdle();

  // Update focus and verify that manager is asked to show the keyboard.
  {
    std::optional<bool> actual_visibility;
    UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
    manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, manager_status.status());
    ASSERT_EQ(true, actual_visibility);
  }

  // Shift focus to a different view, and verify that the manager is asked to hide the keyboard.
  {
    std::optional<bool> actual_visibility;
    auto [view_ref_control2, view_ref2] = scenic::cpp::ViewRefPair::New();
    UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref2));
    manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, manager_status.status());
    ASSERT_EQ(false, actual_visibility);
  }

  // Update focus back to the original view, and verify that manager is _not_ asked to
  // show the keyboard.
  {
    std::optional<bool> actual_visibility;
    UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
    manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, manager_status.status());
    ASSERT_EQ(std::nullopt, actual_visibility);
  }
}

TEST_F(VirtualKeyboardFidlTest, DoesNotApplyPendingShowFromDisconnectedController) {
  // Create controller.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> controller_status;
  auto [ctrlr, view_ref, view_ref_control] = CreateControllerClient(&controller_status);
  std::optional controller = std::move(ctrlr);

  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Read and discard initial visibility.
  manager->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Invoke RequestShow() before focusing `view_ref`. This causes the request to be
  // buffered in the VirtualKeyboardCoordinator.
  ASSERT_TRUE(controller.value()->RequestShow().is_ok());
  RunLoopUntilIdle();

  // Destroy the controller, then shift focus to the view associated with the controller.
  // Verify that the manager is _not_ asked to show the keyboard.
  std::optional<bool> actual_visibility;
  controller.reset();
  RunLoopUntilIdle();  // Let virtual keyboard process side-effects of controller going away.
  UpdateFocusedView(scenic::cpp::CloneViewRef(view_ref));
  manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      actual_visibility = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, manager_status.status());
  ASSERT_EQ(std::nullopt, actual_visibility);
}

TEST_F(VirtualKeyboardFidlTest, UnfocusedControllerCannotHideKeyboard) {
  // Create a controller and focus its view.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> focused_controller_status;
  auto [focused_controller, focused_view_ref, focused_view_ref_control] =
      CreateControllerClient(&focused_controller_status);
  UpdateFocusedView(scenic::cpp::CloneViewRef(focused_view_ref));

  // Create another controller and do _not_ focus its view.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Controller> unfocused_controller_status;
  auto [unfocused_controller, unfocused_view_ref, unfocused_view_ref_control] =
      CreateControllerClient(&unfocused_controller_status);

  // Create a manager.
  ErrorRecorder<fuchsia_input_virtualkeyboard::Manager> manager_status;
  auto manager = CreateManagerClient(&manager_status);

  // Show the keyboard using the `focused_controller`, and verify that the keyboard is shown.
  {
    std::optional<bool> actual_visibility;
    ASSERT_TRUE(focused_controller->RequestShow().is_ok());
    manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, focused_controller_status.status());
    EXPECT_EQ(ZX_OK, manager_status.status());
    ASSERT_EQ(true, actual_visibility);
  }

  // Hide the keyboard using the `unfocused_controller`, and verify that the keyboard state
  // did not change.
  {
    std::optional<bool> actual_visibility;
    ASSERT_TRUE(unfocused_controller->RequestHide().is_ok());
    manager->WatchTypeAndVisibility().Then([&actual_visibility](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        actual_visibility = result->is_visible();
      }
    });
    RunLoopUntilIdle();
    EXPECT_EQ(ZX_OK, unfocused_controller_status.status());
    EXPECT_EQ(ZX_OK, manager_status.status());
    ASSERT_EQ(std::nullopt, actual_visibility);
  }
}
}  // namespace focus_management

}  // namespace
}  // namespace virtual_keyboard_fidl
}  // namespace virtual_keyboard_manager
