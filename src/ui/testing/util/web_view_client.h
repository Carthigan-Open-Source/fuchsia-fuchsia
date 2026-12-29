// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_TESTING_UTIL_WEB_VIEW_CLIENT_H_
#define SRC_UI_TESTING_UTIL_WEB_VIEW_CLIENT_H_

#include <fidl/fuchsia.ui.app/cpp/fidl.h>
#include <fidl/fuchsia.web/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fidl/cpp/client.h>
#include <lib/fit/function.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>
#include <lib/sys/component/cpp/testing/realm_builder_types.h>

#include <optional>
#include <string>
#include <string_view>

namespace ui_testing {

// In-process RealmBuilder component that hosts a Chromium WebEngine Frame and
// serves `fuchsia.ui.app.ViewProvider` to the test scene.
class WebViewClient final : public fidl::Server<fuchsia_ui_app::ViewProvider>,
                            public fidl::Server<fuchsia_web::NavigationEventListener>,
                            public component_testing::LocalCppComponent {
 public:
  static constexpr char kChildName[] = "web_view";
  static constexpr component_testing::ChildRef kChildRef{kChildName};

  static constexpr char kNetstackChildName[] = "netstack";
  static constexpr component_testing::ChildRef kNetstackRef{kNetstackChildName};

  // Adds the hermetic WebEngine support components (`context_provider`,
  // `fonts_provider`, `intl`, `memory_pressure_signaler`, `netstack`,
  // `build_info_provider`, and `cobalt`) to `realm` and routes their
  // capabilities to `target`.
  static void AddWebEngineSupportToRealm(component_testing::Realm& realm,
                                         component_testing::ChildRef target);

  // Adds a local `WebViewClient` child (`kChildName`) and hermetic WebEngine
  // support components to `realm`, routing `ViewProvider` to `ParentRef`.
  //
  // When Component Manager starts the local child, `*out_client` is set to the
  // running instance and cleared when the instance is destroyed.
  //
  // Callers must still route UI and accessibility protocols (such as
  // `Flatland`, `Allocator`, `ImeService`, and `SemanticsManager`) from their
  // respective realm sources to `kChildRef`.
  static void AddToRealm(
      component_testing::Realm& realm, async_dispatcher_t* dispatcher, WebViewClient** out_client,
      fuchsia_web::ContextFeatureFlags features = fuchsia_web::ContextFeatureFlags::kNetwork);

  explicit WebViewClient(
      async_dispatcher_t* dispatcher,
      fuchsia_web::ContextFeatureFlags features = fuchsia_web::ContextFeatureFlags::kNetwork,
      WebViewClient** out_client = nullptr);
  ~WebViewClient() override;

  bool is_started() const { return is_started_; }
  bool is_main_document_loaded() const { return is_main_document_loaded_; }
  bool is_window_resized() const { return is_window_resized_; }
  const std::string& title() const { return title_; }

  // Starts navigating the frame to `url` and resets navigation state.
  //
  // Precondition: `is_started()` must be true.
  void LoadUrl(std::string url);

  // Executes `script` in the frame across all origins and invokes `on_complete`
  // when execution finishes.
  //
  // Precondition: `is_started()` must be true.
  void ExecuteJavaScript(std::string_view script, fit::closure on_complete = nullptr);

  // Injects message-port and resize-tracking helpers (`port` and
  // `waitForVisible(elementId)`) into the current page, registers a
  // `MessagePort` with the page, and invokes `on_registered` once the port
  // handshake completes. Also updates `is_window_resized()` once the page
  // reports non-zero window dimensions.
  //
  // Precondition: `is_started()` must be true.
  void RegisterMessagePort(fit::closure on_registered);

  // Reads the next message sent by the web page on the registered `MessagePort`
  // and passes its payload as a string to `callback`.
  //
  // Precondition: `RegisterMessagePort()` must have been called.
  void ReceiveMessage(fit::function<void(std::string)> callback);

  // |component_testing::LocalCppComponent|
  void OnStart() override;

  // |fidl::Server<fuchsia_ui_app::ViewProvider>|
  void CreateView2(CreateView2Request& request, CreateView2Completer::Sync& completer) override;
  void CreateViewWithViewRef(CreateViewWithViewRefRequest& request,
                             CreateViewWithViewRefCompleter::Sync& completer) override;

  // |fidl::Server<fuchsia_web::NavigationEventListener>|
  void OnNavigationStateChanged(OnNavigationStateChangedRequest& request,
                                OnNavigationStateChangedCompleter::Sync& completer) override;

 private:
  template <typename Protocol>
  class ErrorLogger final : public fidl::AsyncEventHandler<Protocol> {
   public:
    explicit ErrorLogger(std::string_view name) : name_(name) {}

    void on_fidl_error(fidl::UnbindInfo error) override { LogFidlError(name_, error); }

   private:
    std::string_view name_;
  };

  static void LogFidlError(std::string_view name, fidl::UnbindInfo error);

  async_dispatcher_t* dispatcher_ = nullptr;
  fuchsia_web::ContextFeatureFlags features_;
  WebViewClient** out_client_ = nullptr;
  ErrorLogger<fuchsia_web::ContextProvider> web_context_provider_error_handler_{
      "web_context_provider_"};
  fidl::Client<fuchsia_web::ContextProvider> web_context_provider_;
  ErrorLogger<fuchsia_web::Context> web_context_error_handler_{"web_context_"};
  fidl::Client<fuchsia_web::Context> web_context_;
  ErrorLogger<fuchsia_web::Frame> web_frame_error_handler_{"web_frame_"};
  fidl::Client<fuchsia_web::Frame> web_frame_;
  fidl::Client<fuchsia_web::NavigationController> navigation_controller_;
  fidl::Client<fuchsia_web::MessagePort> message_port_;
  bool is_started_ = false;
  bool is_main_document_loaded_ = false;
  bool is_window_resized_ = false;
  std::string title_;
  std::optional<fidl::ServerBinding<fuchsia_web::NavigationEventListener>>
      navigation_event_listener_binding_;
  fidl::ServerBindingGroup<fuchsia_ui_app::ViewProvider> view_provider_bindings_;
};

}  // namespace ui_testing

#endif  // SRC_UI_TESTING_UTIL_WEB_VIEW_CLIENT_H_
