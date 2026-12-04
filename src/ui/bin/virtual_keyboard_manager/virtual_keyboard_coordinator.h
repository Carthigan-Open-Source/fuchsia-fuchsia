// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_VIRTUAL_KEYBOARD_COORDINATOR_H_
#define SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_VIRTUAL_KEYBOARD_COORDINATOR_H_

#include <fidl/fuchsia.input.virtualkeyboard/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <zircon/types.h>

#include <map>
#include <memory>
#include <optional>
#include <string>
#include <variant>
#include <vector>

#include "src/ui/bin/virtual_keyboard_manager/focus_listener.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_controller.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_manager.h"

namespace virtual_keyboard_manager {

class VirtualKeyboardController;

// Methods called by `VirtualKeyboardControllerCreator` and `VirtualKeyboardManager`.
// Factored into a separate class to support unit testing.
class VirtualKeyboardCoordinator : public FocusListener {
 public:
  virtual ~VirtualKeyboardCoordinator() = default;

  // Reports a change in the virtual keyboard's visibility, along with the reason
  // for the change.
  virtual void NotifyVisibilityChange(
      bool is_visible, fuchsia_input_virtualkeyboard::VisibilityChangeReason reason) = 0;

  // Requests a change in the visibility and/or text type of the virtual keyboard.
  virtual void RequestTypeAndVisibility(zx_koid_t requestor_view_koid,
                                        fuchsia_input_virtualkeyboard::TextType text_type,
                                        bool is_visibile) = 0;

  // Reports an error from the Manager. The coordinator should close the corresponding FIDL
  // connection with `error`.
  virtual void NotifyManagerError(zx_status_t error) = 0;

  // Reports a change in view focus. The coordinator should
  // a) dismiss the keyboard, and
  // b) process any pending RequestTypeAndVisibility() calls for `view_ref`, and
  // c) accept new RequestTypeAndVisibility() calls for `view_ref`.
  void NotifyFocusChange(fuchsia_ui_views::ViewRef focused_view) override = 0;
};

// Coordinates all activities for a single virtual keyboard.
//
// This includes:
// * Publishing the `fuchsia.input.virtualkeyboard.ControllerCreator` FIDL
//   protocol, and binding `VirtualKeyboardController`s to the virtual keyboard.
// * Publishing the `fuchsia.input.virtualkeyboard.Manager` FIDL protocol, and
//   binding a `VirtualKeyboardManager` to the virtual keyboard.
// * Relaying messages between `VirtualKeyboardController`s and the
//   `VirtualKeyboardManager`
class FidlBoundVirtualKeyboardCoordinator
    : public fidl::Server<fuchsia_input_virtualkeyboard::ControllerCreator>,
      public VirtualKeyboardCoordinator {
 public:
  // Constructs a VirtualKeyboardCoordinator, and publishes the relevant FIDLs
  // using `outgoing`.
  //
  // Callers _should_ construct this object before entering the event loop.
  FidlBoundVirtualKeyboardCoordinator(async_dispatcher_t* dispatcher,
                                      component::OutgoingDirectory* outgoing);
  ~FidlBoundVirtualKeyboardCoordinator() override;

  fxl::WeakPtr<FidlBoundVirtualKeyboardCoordinator> GetWeakPtr() {
    return weak_ptr_factory_.GetWeakPtr();
  }

  // |VirtualKeyboardCoordinator|
  void NotifyVisibilityChange(
      bool is_visible, fuchsia_input_virtualkeyboard::VisibilityChangeReason reason) override;
  void NotifyManagerError(zx_status_t error) override;
  void RequestTypeAndVisibility(zx_koid_t requestor_view_koid,
                                fuchsia_input_virtualkeyboard::TextType text_type,
                                bool is_visible) override;
  void NotifyFocusChange(fuchsia_ui_views::ViewRef focused_view) override;

  void SetControllerForTest(std::unique_ptr<VirtualKeyboardController> controller);

 private:
  struct KeyboardConfig {
    fuchsia_input_virtualkeyboard::TextType text_type;
    bool is_visible;
  };

  // |fuchsia.input.virtualkeyboard.ControllerCreator|
  void Create(CreateRequest& request, CreateCompleter::Sync& completer) override;

  // Creates a VirtualKeyboardManager and binds the manager to the provided channel.
  void BindManager(fidl::ServerEnd<fuchsia_input_virtualkeyboard::Manager> request);

  // Destroys the VirtualKeyboardManager after the associated channel closes.
  void HandleManagerBindingError(fidl::UnbindInfo info);

  // Applies the `KeyboardConfig` for `focused_view_koid_` in
  // `view_koid_to_pending_manager_config_`, if
  // a) such a `KeyboardConfig` exists, AND
  // b) a `fuchsia.input.virtualkeyboard.Manager` is bound.
  //
  // Also clears the entry for `focused_view_koid_` in the map,
  // if it exists.
  //
  // Returns the KOID of the View whose request was applied, or
  // a string describing why the request was not applied.
  std::variant<zx_koid_t, std::string> ApplyFocusedRequest();

  async_dispatcher_t* const dispatcher_;

  fidl::ServerBindingGroup<fuchsia_input_virtualkeyboard::ControllerCreator> creator_bindings_;

  // `controllers_` and `manager_` are declared before their respective bindings
  // so that the bindings unbind and tear down before the server implementations
  // are destroyed.
  std::vector<std::unique_ptr<VirtualKeyboardController>> controllers_;
  fidl::ServerBindingGroup<fuchsia_input_virtualkeyboard::Controller> controller_bindings_;

  std::unique_ptr<VirtualKeyboardManager> manager_;
  std::optional<fidl::ServerBinding<fuchsia_input_virtualkeyboard::Manager>> manager_binding_;

  // Unfulfilled configuration requests for the virtual keyboard.
  //
  // * Used to buffer configuration changes when
  //   * the requestor does not have focus, OR
  //   * there is no manager client connected.
  // * Equal to `nullopt`, except in the transient state where
  //   * `this` received a RequestTypeAndVisibility() call
  //     when there was no manager connected, and
  //   * no manager has connected since the RequestTypeAndVisibility()
  //     call.
  std::map<zx_koid_t /* requestor_view_koid */, KeyboardConfig>
      view_koid_to_pending_manager_config_;

  // The view that is currently focused.
  //
  // * This is initially `nullopt`.
  // * This will have a value after FocusDispatcher receives the first
  //   `OnFocusChange()` from Scenic.
  // * This will have a value forever thereafter.
  std::optional<zx_koid_t> focused_view_koid_;

  // Must be last, to invalidate weak pointers held by other fields before their
  // destructors are called.
  fxl::WeakPtrFactory<FidlBoundVirtualKeyboardCoordinator> weak_ptr_factory_;
};

inline void FidlBoundVirtualKeyboardCoordinator::SetControllerForTest(
    std::unique_ptr<VirtualKeyboardController> controller) {
  controller_bindings_.RemoveAll();
  controllers_.clear();
  controllers_.push_back(std::move(controller));
}

}  // namespace virtual_keyboard_manager

#endif  // SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_VIRTUAL_KEYBOARD_COORDINATOR_H_
