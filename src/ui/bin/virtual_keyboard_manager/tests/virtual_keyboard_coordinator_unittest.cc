// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_coordinator.h"

#include <fidl/fuchsia.input.virtualkeyboard/cpp/fidl.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/ui/scenic/cpp/view_ref_pair.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace virtual_keyboard_manager {
namespace virtual_keyboard_coordinator {
namespace {

class FakeVirtualKeyboardController : public VirtualKeyboardController {
 public:
  explicit FakeVirtualKeyboardController(zx_koid_t view_koid = 100) : view_koid_(view_koid) {}
  ~FakeVirtualKeyboardController() override = default;

  zx_koid_t view_koid() const override { return view_koid_; }

  // |fuchsia.input.virtualkeyboard.Controller|
  void SetTextType(SetTextTypeRequest& request, SetTextTypeCompleter::Sync& completer) override {
    FX_NOTIMPLEMENTED();
  }
  void RequestShow(RequestShowCompleter::Sync& completer) override { is_visible_ = true; }
  void RequestHide(RequestHideCompleter::Sync& completer) override { is_visible_ = false; }
  void WatchVisibility(WatchVisibilityCompleter::Sync& completer) override { FX_NOTIMPLEMENTED(); }

  // |VirtualKeyboardController|
  void OnUserAction(UserAction action) override {
    switch (action) {
      case UserAction::HIDE_KEYBOARD:
        is_visible_ = false;
        break;
      case UserAction::SHOW_KEYBOARD:
        is_visible_ = true;
        break;
    }
  }

  // Test support.
  const std::optional<bool>& is_visible() { return is_visible_; }

 private:
  zx_koid_t view_koid_;
  std::optional<bool> is_visible_;
};

class VirtualKeyboardCoordinatorTest : public gtest::TestLoopFixture {
 protected:
  auto* outgoing() { return &outgoing_; }

 private:
  component::OutgoingDirectory outgoing_{dispatcher()};
};

TEST_F(VirtualKeyboardCoordinatorTest, CtorDoesNotCrash) {
  FidlBoundVirtualKeyboardCoordinator coordinator(dispatcher(), outgoing());
}

// For tests exercising `Create()`, see virtual_keyboard_fidl_test.cc.

// For tests observing NotifyVisibilityChange()'s side-effects over FIDL,
// see virtual_keyboard_fidl_test.cc.

TEST_F(VirtualKeyboardCoordinatorTest, NotifyVisibilityChangeDoesNotCrashWhenControllerIsNotBound) {
  FidlBoundVirtualKeyboardCoordinator coordinator(dispatcher(), outgoing());
  coordinator.NotifyVisibilityChange(
      false, fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction);
}

TEST_F(VirtualKeyboardCoordinatorTest, NotifyVisibilityChangePropagatesUserChanges) {
  FidlBoundVirtualKeyboardCoordinator coordinator(dispatcher(), outgoing());
  scenic::cpp::ViewRefPair view_ref_pair = scenic::cpp::ViewRefPair::New();
  zx_info_handle_basic_t view_ref_info{};
  ASSERT_EQ(ZX_OK,
            view_ref_pair.view_ref.reference().get_info(ZX_INFO_HANDLE_BASIC, &view_ref_info,
                                                        sizeof(view_ref_info), nullptr, nullptr));
  auto controller = std::make_unique<FakeVirtualKeyboardController>(view_ref_info.koid);
  FakeVirtualKeyboardController* controller_ptr = controller.get();
  coordinator.SetControllerForTest(std::move(controller));
  coordinator.NotifyFocusChange(std::move(view_ref_pair.view_ref));
  coordinator.NotifyVisibilityChange(
      false, fuchsia_input_virtualkeyboard::VisibilityChangeReason::kUserInteraction);
  ASSERT_EQ(false, controller_ptr->is_visible());
}

TEST_F(VirtualKeyboardCoordinatorTest, NotifyVisibilityChangeDoesNotPropagateProgrammaticChanges) {
  FidlBoundVirtualKeyboardCoordinator coordinator(dispatcher(), outgoing());
  auto controller = std::make_unique<FakeVirtualKeyboardController>();
  FakeVirtualKeyboardController* controller_ptr = controller.get();
  coordinator.SetControllerForTest(std::move(controller));
  coordinator.NotifyVisibilityChange(
      false, fuchsia_input_virtualkeyboard::VisibilityChangeReason::kProgrammatic);
  ASSERT_EQ(std::nullopt, controller_ptr->is_visible());
}

// For tests observing RequestTypeAndVisibility()'s side-effects over FIDL,
// see virtual_keyboard_fidl_test.cc.

TEST_F(VirtualKeyboardCoordinatorTest, RequestTypeAndVisibilityDoesNotCrash) {
  FidlBoundVirtualKeyboardCoordinator coordinator(dispatcher(), outgoing());
  scenic::cpp::ViewRefPair view_ref_pair = scenic::cpp::ViewRefPair::New();
  zx_info_handle_basic_t view_ref_info{};
  ASSERT_EQ(ZX_OK,
            view_ref_pair.view_ref.reference().get_info(ZX_INFO_HANDLE_BASIC, &view_ref_info,
                                                        sizeof(view_ref_info), nullptr, nullptr));
  coordinator.RequestTypeAndVisibility(
      view_ref_info.koid, fuchsia_input_virtualkeyboard::TextType::kAlphanumeric, true);
}

}  // namespace
}  // namespace virtual_keyboard_coordinator
}  // namespace virtual_keyboard_manager
