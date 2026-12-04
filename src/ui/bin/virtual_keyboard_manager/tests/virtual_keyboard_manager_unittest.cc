// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_manager.h"

#include <fidl/fuchsia.input.virtualkeyboard/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/status.h>

#include <gtest/gtest.h>

#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_coordinator.h"

namespace virtual_keyboard_manager {
namespace {

class FakeVirtualKeyboardCoordinator : public VirtualKeyboardCoordinator {
 public:
  FakeVirtualKeyboardCoordinator() : weak_ptr_factory_(this) {}
  ~FakeVirtualKeyboardCoordinator() override = default;

  // |VirtualKeyboardCoordinator|
  void NotifyVisibilityChange(
      bool is_visible, fuchsia_input_virtualkeyboard::VisibilityChangeReason reason) override {
    is_visible_ = is_visible;
    change_reason_ = reason;
  }
  void NotifyManagerError(zx_status_t error) override { manager_error_ = error; }
  void RequestTypeAndVisibility(zx_koid_t requestor_view_koid,
                                fuchsia_input_virtualkeyboard::TextType text_type,
                                bool is_visibile) override {
    FX_NOTIMPLEMENTED();
  }
  void NotifyFocusChange(fuchsia_ui_views::ViewRef focused_view) override { FX_NOTIMPLEMENTED(); }

  // Test support.
  const auto& is_visible() { return is_visible_; }
  const auto& change_reason() { return change_reason_; }
  const auto& manager_error() { return manager_error_; }

  fxl::WeakPtr<FakeVirtualKeyboardCoordinator> GetWeakPtr() {
    return weak_ptr_factory_.GetWeakPtr();
  }

 private:
  std::optional<bool> is_visible_;
  std::optional<fuchsia_input_virtualkeyboard::VisibilityChangeReason> change_reason_;
  std::optional<zx_status_t> manager_error_;
  fxl::WeakPtrFactory<FakeVirtualKeyboardCoordinator> weak_ptr_factory_;
};

class BoundManager {
 public:
  BoundManager(async_dispatcher_t* dispatcher, fxl::WeakPtr<VirtualKeyboardCoordinator> coordinator,
               fuchsia_input_virtualkeyboard::TextType initial_text_type)
      : endpoints_(fidl::Endpoints<fuchsia_input_virtualkeyboard::Manager>::Create()),
        server_(std::move(coordinator), initial_text_type),
        binding_(dispatcher, std::move(endpoints_.server), &server_, fidl::kIgnoreBindingClosure),
        client_(std::move(endpoints_.client), dispatcher) {}

  fidl::Client<fuchsia_input_virtualkeyboard::Manager>& client() { return client_; }
  VirtualKeyboardManager& server() { return server_; }

 private:
  fidl::Endpoints<fuchsia_input_virtualkeyboard::Manager> endpoints_;
  VirtualKeyboardManager server_;
  fidl::ServerBinding<fuchsia_input_virtualkeyboard::Manager> binding_;
  fidl::Client<fuchsia_input_virtualkeyboard::Manager> client_;
};

class VirtualKeyboardManagerTest : public gtest::TestLoopFixture {
 protected:
  VirtualKeyboardManagerTest() {}
  fxl::WeakPtr<FakeVirtualKeyboardCoordinator> coordinator() { return coordinator_.GetWeakPtr(); }

 private:
  FakeVirtualKeyboardCoordinator coordinator_;
};

TEST_F(VirtualKeyboardManagerTest, CtorDoesNotCrash) {
  VirtualKeyboardManager(coordinator(), fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
}

TEST_F(VirtualKeyboardManagerTest, FirstWatchReturnsImmediately) {
  bool was_called = false;
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()->WatchTypeAndVisibility().Then([&was_called](auto& result) {
    EXPECT_TRUE(result.is_ok()) << result.error_value();
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardManagerTest, InitialVisibilityIsFalse) {
  std::optional<bool> is_visible;
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok()) << result.error_value();
    if (result.is_ok()) {
      is_visible = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  ASSERT_EQ(false, is_visible);
}

TEST_F(VirtualKeyboardManagerTest, SecondWatchHangsUntilChange) {
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);

  // Make the initial call to WatchTypeAndVisibility(), which invokes its callback immediately, so
  // that the next call will block until type or visibility changes.
  bound.client()->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Invoke WatchTypeAndVisibility() again without changing either parameter. This call should
  // _not_ invoke its callback yet.
  bool was_called = false;
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_FALSE(was_called);

  // Make a no-op request. WatchTypeAndVisibility() should _not_ invoke its callback yet.
  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
                                      false);
  RunLoopUntilIdle();
  ASSERT_FALSE(was_called);

  // Change visibility. Now, Manager should invoke its callback.
  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kPhone, false);
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardManagerTest, SecondWatchReturnsImmediatelyIfAlreadyChanged) {
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);

  // Make the initial call to WatchTypeAndVisibility(), which invokes its callback immediately, so
  // that we know we're exercising the second-and-later logic below.
  bound.client()->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Make a change before invoking WatchTypeAndVisibility() again.
  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kPhone, true);

  // Invoke WatchTypeAndVisibility() again. The callback should be invoked immediately.
  bool was_called = false;
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardManagerTest, FirstWatchCallbackIsOnlyInvokedOnce) {
  // Make the initial call to WatchTypeAndVisibility(), which invokes its callback immediately.
  size_t n_calls = 0;
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()->WatchTypeAndVisibility().Then([&n_calls](auto& result) {
    EXPECT_TRUE(result.is_ok());
    ++n_calls;
  });
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_calls);

  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kPhone, false);
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_calls);
}

TEST_F(VirtualKeyboardManagerTest, SecondWatchCallbackIsOnlyInvokedOnce) {
  // Make the initial call to WatchTypeAndVisibility(), which invokes its callback immediately,
  // so that we know we're exercising the second-and-later logic below.
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Set a watch, and make a change, causing the watch to fire.
  size_t n_callbacks = 0;
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    ++n_callbacks;
  });
  RunLoopUntilIdle();
  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kPhone, false);
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_callbacks);

  // Watches are one-shot, so another should _not_ trigger another callback.
  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kPhone, true);
  RunLoopUntilIdle();
  ASSERT_EQ(1u, n_callbacks);
}

TEST_F(VirtualKeyboardManagerTest, ConcurrentWatchesReportErrorToCoordinator) {
  // Make the initial call to WatchTypeAndVisibility(), which invokes its callback immediately,
  // so that we know we're exercising the second-and-later logic below.
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // Set up first watch.
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {});

  // Set up second watch.
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {});
  RunLoopUntilIdle();

  ASSERT_EQ(ZX_ERR_BAD_STATE, coordinator()->manager_error());
}

class VirtualKeyboardManagerWatchTestFixture
    : public VirtualKeyboardManagerTest,
      public testing::WithParamInterface<
          std::tuple<fuchsia_input_virtualkeyboard::TextType, bool>> {};

TEST_P(VirtualKeyboardManagerWatchTestFixture, WatchProvidesCorrectValues) {
  const auto& [expected_text_type, expected_visibility] = GetParam();
  std::optional<fuchsia_input_virtualkeyboard::TextType> actual_text_type;
  std::optional<bool> actual_visibility;
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.server().SetTypeAndVisibility(expected_text_type, expected_visibility);
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      actual_text_type = result->text_type();
      actual_visibility = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  EXPECT_EQ(expected_text_type, actual_text_type);
  EXPECT_EQ(expected_visibility, actual_visibility);
}

INSTANTIATE_TEST_SUITE_P(
    VirtualKeyboardManagerWatchTests, VirtualKeyboardManagerWatchTestFixture,
    ::testing::Combine(::testing::Values(fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
                                         fuchsia_input_virtualkeyboard::TextType::kNumeric,
                                         fuchsia_input_virtualkeyboard::TextType::kPhone),
                       ::testing::Values(false, true)));

TEST_F(VirtualKeyboardManagerTest, NotifyInvokesCallback) {
  bool was_called = false;
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([&was_called](auto& result) {
        EXPECT_TRUE(result.is_ok());
        was_called = true;
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

TEST_F(VirtualKeyboardManagerTest, NotifyInvokesCallbackEvenIfCoordinatorIsNull) {
  bool was_called = false;
  std::optional<FakeVirtualKeyboardCoordinator> coordinator(std::in_place);
  BoundManager bound(dispatcher(), coordinator->GetWeakPtr(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  coordinator.reset();
  bound.client()
      ->Notify(
          {{.is_visible = true,
            .reason = fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction}})
      .Then([&was_called](auto& result) {
        EXPECT_TRUE(result.is_ok());
        was_called = true;
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);
}

class VirtualKeyboardManagerNotifyTestFixture
    : public VirtualKeyboardManagerTest,
      public testing::WithParamInterface<
          std::tuple<bool, fuchsia_input_virtualkeyboard::VisibilityChangeReason>> {};

TEST_P(VirtualKeyboardManagerNotifyTestFixture, InformsCoordinator) {
  const auto& [expected_visibility, expected_reason] = GetParam();
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  bound.client()
      ->Notify({{.is_visible = expected_visibility, .reason = expected_reason}})
      .Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();
  EXPECT_EQ(expected_visibility, coordinator()->is_visible());
  EXPECT_EQ(expected_reason, coordinator()->change_reason());
}

INSTANTIATE_TEST_SUITE_P(
    VirtualKeyboardManagerNotifyTests, VirtualKeyboardManagerNotifyTestFixture,
    ::testing::Combine(
        ::testing::Values(false, true),
        ::testing::Values(fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction,
                          fuchsia_input_virtualkeyboard::VisibilityChangeReason::kProgrammatic)));

TEST_F(VirtualKeyboardManagerTest, SetVisibilityUpdatesVisibilityAndPreservesInitialTextType) {
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kNumeric /* non-zero value */);
  std::optional<fuchsia_input_virtualkeyboard::TextType> text_type;
  std::optional<bool> is_visible;

  // With no previous call to SetTypeAndVisility() or WatchTypeAndVisibility(), the call below
  // should receive the initial TextType passed to the manager ctor.
  bound.server().SetVisibility(true);
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      text_type = result->text_type();
      is_visible = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  EXPECT_EQ(fuchsia_input_virtualkeyboard::TextType::kNumeric, text_type);
  EXPECT_EQ(true, is_visible);
}

TEST_F(VirtualKeyboardManagerTest, SetVisibilityUpdatesVisibilityAndPreservesPendingTextType) {
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  std::optional<fuchsia_input_virtualkeyboard::TextType> text_type;
  std::optional<bool> is_visible;
  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kNumeric, true);

  // With a previous call to SetTypeAndVisility(), but no previous call to WatchTypeAndVisibility(),
  // the call below should receive the TextType passed to SetTypeAndVisibiilty() above.
  bound.server().SetVisibility(false);
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      text_type = result->text_type();
      is_visible = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  EXPECT_EQ(fuchsia_input_virtualkeyboard::TextType::kNumeric, text_type);
  EXPECT_EQ(false, is_visible);
}

TEST_F(VirtualKeyboardManagerTest, SetVisibilityUpdatesVisibilityAndPreservesLastSentTextType) {
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);
  std::optional<fuchsia_input_virtualkeyboard::TextType> text_type;
  std::optional<bool> is_visible;
  bound.server().SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType::kNumeric, true);
  bound.client()->WatchTypeAndVisibility().Then([](auto& result) { EXPECT_TRUE(result.is_ok()); });
  RunLoopUntilIdle();

  // With a previous call to SetTypeAndVisility(), and a previous call to WatchTypeAndVisibility(),
  // the call below should receive the same value as the previous call to WatchTypeAndVisibiility().
  bound.server().SetVisibility(false);
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      text_type = result->text_type();
      is_visible = result->is_visible();
    }
  });
  RunLoopUntilIdle();
  EXPECT_EQ(fuchsia_input_virtualkeyboard::TextType::kNumeric, text_type);
  EXPECT_EQ(false, is_visible);
}

TEST_F(VirtualKeyboardManagerTest, FocusLossResetsPendingConfig) {
  BoundManager bound(dispatcher(), coordinator(),
                     fuchsia_input_virtualkeyboard::TextType::kAlphanumeric);

  // 1. Initial watch to clear pending_config_ and set last_sent_config_ to false.
  bool was_called = false;
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    was_called = true;
  });
  RunLoopUntilIdle();
  ASSERT_TRUE(was_called);

  // 2. Set visibility to true.
  bound.server().SetVisibility(true);

  // 3. Set visibility to false (simulating focus loss).
  bound.server().SetVisibility(false);

  // 4. Register a new watch.
  was_called = false;
  bound.client()->WatchTypeAndVisibility().Then([&](auto& result) { was_called = true; });
  RunLoopUntilIdle();
  EXPECT_FALSE(was_called);
}

}  // namespace
}  // namespace virtual_keyboard_manager
