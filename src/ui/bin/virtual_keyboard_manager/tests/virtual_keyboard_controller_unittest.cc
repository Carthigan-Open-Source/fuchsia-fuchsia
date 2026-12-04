// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_controller.h"

#include <fidl/fuchsia.input.virtualkeyboard/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/ui/scenic/cpp/view_ref_pair.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <optional>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_coordinator.h"

namespace virtual_keyboard_manager {
namespace virtual_keyboard_controller {
namespace {

class FakeVirtualKeyboardCoordinator : public VirtualKeyboardCoordinator {
 public:
  FakeVirtualKeyboardCoordinator() : weak_ptr_factory_(this) {}
  ~FakeVirtualKeyboardCoordinator() override = default;

  // |VirtualKeyboardCoordinator|
  void NotifyVisibilityChange(
      bool is_visible, fuchsia_input_virtualkeyboard::VisibilityChangeReason reason) override {
    FX_NOTIMPLEMENTED();
  }
  void NotifyManagerError(zx_status_t error) override { FX_NOTIMPLEMENTED(); }
  void RequestTypeAndVisibility(zx_koid_t requestor_view_koid,
                                fuchsia_input_virtualkeyboard::TextType text_type,
                                bool is_visible) override {
    requested_text_type_ = text_type;
    want_visible_ = is_visible;
  }
  void NotifyFocusChange(fuchsia_ui_views::ViewRef focused_view) override { FX_NOTIMPLEMENTED(); }

  // Test support.
  void Reset() {
    want_visible_.reset();
    requested_text_type_.reset();
  }
  const auto& want_visible() { return want_visible_; }
  const auto& requested_text_type() { return requested_text_type_; }

  fxl::WeakPtr<FakeVirtualKeyboardCoordinator> GetWeakPtr() {
    return weak_ptr_factory_.GetWeakPtr();
  }

 private:
  std::optional<bool> want_visible_;
  std::optional<fuchsia_input_virtualkeyboard::TextType> requested_text_type_;
  fxl::WeakPtrFactory<FakeVirtualKeyboardCoordinator> weak_ptr_factory_;
};

class BoundController {
 public:
  BoundController(async_dispatcher_t* dispatcher,
                  fxl::WeakPtr<VirtualKeyboardCoordinator> coordinator, zx_koid_t view_koid,
                  fuchsia_input_virtualkeyboard::TextType text_type)
      : endpoints_(fidl::Endpoints<fuchsia_input_virtualkeyboard::Controller>::Create()),
        server_(std::move(coordinator), view_koid, text_type),
        binding_(dispatcher, std::move(endpoints_.server), &server_, fidl::kIgnoreBindingClosure),
        client_(std::move(endpoints_.client), dispatcher) {}

  fidl::Client<fuchsia_input_virtualkeyboard::Controller>& client() { return client_; }
  FidlBoundVirtualKeyboardController& server() { return server_; }

 private:
  fidl::Endpoints<fuchsia_input_virtualkeyboard::Controller> endpoints_;
  FidlBoundVirtualKeyboardController server_;
  fidl::ServerBinding<fuchsia_input_virtualkeyboard::Controller> binding_;
  fidl::Client<fuchsia_input_virtualkeyboard::Controller> client_;
};

class VirtualKeyboardControllerTest : public gtest::TestLoopFixture {
 protected:
  VirtualKeyboardControllerTest() {
    view_ref_pair_ = scenic::cpp::ViewRefPair::New();
    zx_info_handle_basic_t view_ref_info{};
    if (auto status = view_ref_pair_.view_ref.reference().get_info(
            ZX_INFO_HANDLE_BASIC, &view_ref_info, sizeof(view_ref_info), nullptr, nullptr);
        status != ZX_OK) {
      FX_LOGS(ERROR) << __FUNCTION__ << ": failed to get koid for view ref ("
                     << zx_status_get_string(status) << ")";
      view_koid_ = ZX_KOID_INVALID;
    } else {
      view_koid_ = view_ref_info.koid;
    }
  }

  zx_koid_t view_koid() const { return view_koid_; }
  fxl::WeakPtr<FakeVirtualKeyboardCoordinator> coordinator() { return coordinator_.GetWeakPtr(); }

 private:
  scenic::cpp::ViewRefPair view_ref_pair_;
  zx_koid_t view_koid_;
  FakeVirtualKeyboardCoordinator coordinator_;
};

TEST_F(VirtualKeyboardControllerTest, FirstWatchReturnsImmediately) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bool was_called = false;
  bound.client()->WatchVisibility().Then([&was_called](auto& result) {
    EXPECT_TRUE(result.is_ok()) << result.error_value();
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardControllerTest, InitialVisibilityIsFalse) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  std::optional<bool> is_visible;
  bound.client()->WatchVisibility().Then([&is_visible](auto& result) {
    EXPECT_TRUE(result.is_ok()) << result.error_value();
    if (result.is_ok()) {
      is_visible = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  ASSERT_EQ(false, is_visible);
}

TEST_F(VirtualKeyboardControllerTest, SecondWatchHangsUntilChange) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);

  // Make the initial call to WatchVisibility(), which invokes its callback immediately, so that
  // the next call will block until a visibility change.
  bound.client()->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Invoke WatchVisibility() again without any change to visibility. WatchVisibility() should _not_
  // invoke its callback.
  bool was_called = false;
  bound.client()->WatchVisibility().Then([&was_called](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_FALSE(was_called);

  // Make a no-op request. WatchVisibility() should _not_ invoke its callback.
  ASSERT_TRUE(bound.client()->RequestHide().is_ok());
  RunLoopUntilIdle();
  ASSERT_FALSE(was_called);

  // Make a request that changes visibility. WatchVisibility() _should_ invoke its callback.
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardControllerTest, SecondWatchReturnsImmediatelyIfAlreadyChanged) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);

  // Make the initial call to WatchVisibility(), which invokes its callback immediately, so that
  // we know we're exercise the second-and-later logic.
  bound.client()->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Make a change before invoking WatchVisibility().
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();

  // Invoke WatchVisibility() again. The callback should be invoked immediately.
  bool was_called = false;
  bound.client()->WatchVisibility().Then([&was_called](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();

  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardControllerTest, FirstWatchCallbackIsOnlyInvokedOnce) {
  // Make the initial call to WatchVisibility(), which invokes its callback immediately.
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  size_t n_callbacks = 0;
  bound.client()->WatchVisibility().Then([&n_callbacks](auto& result) {
    EXPECT_TRUE(result.is_ok());
    ++n_callbacks;
  });
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_callbacks);

  // Watches are one-shot, so a change to visibility should not trigger another callback.
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_callbacks);
}

TEST_F(VirtualKeyboardControllerTest, SecondWatchCallbackIsOnlyInvokedOnce) {
  // Make the initial call to WatchVisibility(), which invokes its callback immediately, so that
  // we know we're exercise the second-and-later logic.
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Set a watch, and make a change, causing the watch to fire.
  size_t n_callbacks = 0;
  bound.client()->WatchVisibility().Then([&n_callbacks](auto& result) {
    EXPECT_TRUE(result.is_ok());
    ++n_callbacks;
  });
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_callbacks);

  // Watches are one-shot, so a change to visibility should not trigger another callback.
  ASSERT_TRUE(bound.client()->RequestHide().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_callbacks);
}

TEST_F(VirtualKeyboardControllerTest, ConcurrentCallsLastWatcherGetsNewValue) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);

  // Make the initial call to WatchVisibility(), which invokes its callback immediately, so that
  // subsequent calls will block until a visibility change.
  bound.client()->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Invoke WatchVisibility() twice, concurrently. Then change the visibility.
  // The later call should get the new value.
  std::optional<bool> last_watcher_visibility;
  bound.client()->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  bound.client()->WatchVisibility().Then([&last_watcher_visibility](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      last_watcher_visibility = result->is_visible();
    }
  });
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(true, last_watcher_visibility);
}

TEST_F(VirtualKeyboardControllerTest, ConcurrentCallsFirstWatchersGetsOldValue) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);

  // Make the initial call to WatchVisibility(), which invokes its callback immediately, so that
  // subsequent calls will block until a visibility change.
  bound.client()->WatchVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Invoke WatchVisibility() twice, concurrently. Then change the visibility.
  // The earlier call should get the old value.
  std::optional<bool> first_watcher_visibility;
  bound.client()->WatchVisibility().Then([&first_watcher_visibility](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      first_watcher_visibility = result->is_visible();
    }
  });
  bound.client()->WatchVisibility().Then([](auto& result) {});
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(false, first_watcher_visibility);
}

TEST_F(VirtualKeyboardControllerTest, RequestShowInformsCoordinatorOfVisibility) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(true, coordinator()->want_visible());
}

TEST_F(VirtualKeyboardControllerTest, RequestHideInformsCoordinatorOfVisibility) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  ASSERT_TRUE(bound.client()->RequestHide().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(false, coordinator()->want_visible());
}

TEST_F(VirtualKeyboardControllerTest, RequestShowDoesNotCrashWhenCoordinatorIsNull) {
  std::optional<FakeVirtualKeyboardCoordinator> coordinator(std::in_place);
  BoundController bound(dispatcher(), coordinator->GetWeakPtr(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  coordinator.reset();
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
}

TEST_F(VirtualKeyboardControllerTest, RequestHideDoesNotCrashWhenCoordinatorIsNull) {
  std::optional<FakeVirtualKeyboardCoordinator> coordinator(std::in_place);
  BoundController bound(dispatcher(), coordinator->GetWeakPtr(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  coordinator.reset();
  ASSERT_TRUE(bound.client()->RequestHide().is_ok());
  RunLoopUntilIdle();
}

TEST_F(VirtualKeyboardControllerTest, SetTextTypeKeepsKeyboardShown) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  coordinator()->Reset();
  ASSERT_TRUE(bound.client()
                  ->SetTextType({{.text_type = fuchsia_input_virtualkeyboard::TextType::kPhone}})
                  .is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(true, coordinator()->want_visible());
}

TEST_F(VirtualKeyboardControllerTest, SetTextTypeKeepsKeyboardHidden) {
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  coordinator()->Reset();
  ASSERT_TRUE(bound.client()
                  ->SetTextType({{.text_type = fuchsia_input_virtualkeyboard::TextType::kPhone}})
                  .is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(false, coordinator()->want_visible());
}

TEST_F(VirtualKeyboardControllerTest, SetTextTypeDoesNotReopenKeyboardClosedByUser) {
  // Create controller, and request that the keyboard be shown.
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(true, coordinator()->want_visible());

  // Report that the user hid the keyboard, and reset previous state of the fake coordinator.
  bound.server().OnUserAction(VirtualKeyboardController::UserAction::HIDE_KEYBOARD);
  coordinator()->Reset();
  ASSERT_EQ(std::nullopt, coordinator()->want_visible());

  // Modify the text type. This should not override the user's choice to hide the keyboard.
  ASSERT_TRUE(bound.client()
                  ->SetTextType({{.text_type = fuchsia_input_virtualkeyboard::TextType::kPhone}})
                  .is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(false, coordinator()->want_visible());
}

class VirtualKeyboardControllerTextTypeParamFixture
    : public VirtualKeyboardControllerTest,
      public testing::WithParamInterface<fuchsia_input_virtualkeyboard::TextType> {};

TEST_P(VirtualKeyboardControllerTextTypeParamFixture,
       RequestShowInformsCoordinatorOfInitialTextType) {
  auto expected_text_type = GetParam();
  BoundController bound(dispatcher(), coordinator(), view_koid(), expected_text_type);
  ASSERT_TRUE(bound.client()->RequestShow().is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(expected_text_type, coordinator()->requested_text_type());
}

TEST_P(VirtualKeyboardControllerTextTypeParamFixture, SetTextTypeInformsCoordinator) {
  auto expected_text_type = GetParam();
  BoundController bound(dispatcher(), coordinator(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  ASSERT_TRUE(bound.client()->SetTextType({{.text_type = expected_text_type}}).is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(expected_text_type, coordinator()->requested_text_type());
}

INSTANTIATE_TEST_SUITE_P(VirtualKeyboardControllerTextTypeParameterizedTests,
                         VirtualKeyboardControllerTextTypeParamFixture,
                         ::testing::Values(fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
                                           fuchsia_input_virtualkeyboard::TextType::kNumeric,
                                           fuchsia_input_virtualkeyboard::TextType::kPhone));

TEST_F(VirtualKeyboardControllerTest, SetTextTypeDoesNotCrashWhenCoordinatorIsNull) {
  std::optional<FakeVirtualKeyboardCoordinator> coordinator(std::in_place);
  BoundController bound(dispatcher(), coordinator->GetWeakPtr(), view_koid(),
                        fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  coordinator.reset();
  ASSERT_TRUE(bound.client()
                  ->SetTextType({{.text_type = fuchsia_input_virtualkeyboard::TextType::kNumeric}})
                  .is_ok());
  RunLoopUntilIdle();
}

}  // namespace
}  // namespace virtual_keyboard_controller
}  // namespace virtual_keyboard_manager
