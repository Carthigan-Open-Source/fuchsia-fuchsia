// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/testing/util/web_view_client.h"

#include <fidl/fuchsia.buildinfo/cpp/fidl.h>
#include <fidl/fuchsia.fonts/cpp/fidl.h>
#include <fidl/fuchsia.intl/cpp/fidl.h>
#include <fidl/fuchsia.kernel/cpp/fidl.h>
#include <fidl/fuchsia.logger/cpp/fidl.h>
#include <fidl/fuchsia.mem/cpp/fidl.h>
#include <fidl/fuchsia.memorypressure/cpp/fidl.h>
#include <fidl/fuchsia.metrics/cpp/fidl.h>
#include <fidl/fuchsia.net.interfaces/cpp/fidl.h>
#include <fidl/fuchsia.posix.socket/cpp/fidl.h>
#include <fidl/fuchsia.process/cpp/fidl.h>
#include <fidl/fuchsia.scheduler/cpp/fidl.h>
#include <fidl/fuchsia.sysmem/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.tracing.provider/cpp/fidl.h>
#include <fidl/fuchsia.vulkan.loader/cpp/fidl.h>
#include <lib/fidl/cpp/channel.h>
#include <lib/stdcompat/string_view.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/vmo.h>
#include <zircon/status.h>

#include <memory>
#include <utility>
#include <vector>

namespace ui_testing {
namespace {

using component_testing::ChildRef;
using component_testing::DependencyType;
using component_testing::Directory;
using component_testing::ParentRef;
using component_testing::Protocol;

constexpr char kFontsProvider[] = "fonts_provider";
constexpr char kFontsProviderUrl[] = "#meta/font_provider_hermetic_for_test.cm";

constexpr char kIntl[] = "intl";
constexpr char kIntlUrl[] = "#meta/intl_property_manager.cm";

constexpr char kMemoryPressureSignaler[] = "memory_pressure_signaler";
constexpr char kMemoryPressureSignalerUrl[] = "#meta/memory_pressure_signaler.cm";

constexpr char kNetstackUrl[] = "netstack#meta/netstack3.cm";

constexpr char kWebContextProvider[] = "web_context_provider";
constexpr char kWebContextProviderUrl[] =
    "fuchsia-pkg://fuchsia.com/web_engine#meta/context_provider.cm";

constexpr char kBuildInfoProvider[] = "build_info_provider";
constexpr char kBuildInfoProviderUrl[] = "#meta/fake_build_info.cm";

constexpr char kFakeCobalt[] = "cobalt";
constexpr char kFakeCobaltUrl[] = "#meta/fake_cobalt.cm";

constexpr std::string_view kMessagePortSetupJs = R"JS(
  let port;
  window.onresize = function(event) {
    if (window.innerWidth != 0 && window.innerHeight != 0) {
      document.title = [document.title, 'window_resized'].join(' ');
    }
  };
  window.addEventListener('message', function(event) {
    if (event.data == 'REGISTER_PORT') {
      port = event.ports[0];
      if (window.innerWidth != 0 && window.innerHeight != 0) {
        port.postMessage('PORT_REGISTERED WINDOW_RESIZED');
      } else {
        port.postMessage('PORT_REGISTERED');
      }
    }
  }, false);
  function waitForVisible(elementId) {
    return new Promise((resolve) => {
      function check() {
        const element = document.getElementById(elementId);
        if (element) {
          const hasDimensions = element.offsetWidth > 0 && element.offsetHeight > 0;
          const style = window.getComputedStyle(element);
          if (hasDimensions && style.visibility === 'visible') {
            resolve(element);
            return;
          }
        }
        requestAnimationFrame(check);
      }
      requestAnimationFrame(check);
    });
  }
)JS";

fuchsia_mem::Buffer BufferFromString(std::string_view script) {
  uint64_t num_bytes = script.size();

  zx::vmo vmo;
  zx_status_t status = zx::vmo::create(num_bytes, /* options = */ 0u, &vmo);
  FX_CHECK(status == ZX_OK) << zx_status_get_string(status);

  status = vmo.write(script.data(), /* offset = */ 0u, num_bytes);
  FX_CHECK(status == ZX_OK) << zx_status_get_string(status);
  return fuchsia_mem::Buffer{{.vmo = std::move(vmo), .size = num_bytes}};
}

std::string StringFromBuffer(const fuchsia_mem::Buffer& buffer) {
  std::string str(buffer.size(), '\0');
  zx_status_t status = buffer.vmo().read(str.data(), /* offset = */ 0u, buffer.size());
  FX_CHECK(status == ZX_OK) << zx_status_get_string(status);
  return str;
}

void CheckOneWayResult(const fit::result<fidl::OneWayError>& result, std::string_view op) {
  if (result.is_error()) {
    FX_LOGS(WARNING) << op << " failed: " << result.error_value();
  }
}

}  // namespace

// static
void WebViewClient::AddWebEngineSupportToRealm(component_testing::Realm& realm,
                                               component_testing::ChildRef target) {
  realm.AddChild(kFontsProvider, kFontsProviderUrl);
  realm.AddChild(kIntl, kIntlUrl);
  realm.AddChild(kMemoryPressureSignaler, kMemoryPressureSignalerUrl);
  realm.AddChild(kNetstackChildName, kNetstackUrl);
  realm.AddChild(kWebContextProvider, kWebContextProviderUrl);
  realm.AddChild(kBuildInfoProvider, kBuildInfoProviderUrl);
  realm.AddChild(kFakeCobalt, kFakeCobaltUrl);

  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>}},
       .source = ParentRef(),
       .targets = {target, ChildRef{kFontsProvider}, ChildRef{kMemoryPressureSignaler},
                   ChildRef{kBuildInfoProvider}, ChildRef{kWebContextProvider}, ChildRef{kIntl},
                   ChildRef{kFakeCobalt}}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_fonts::Provider>}},
       .source = ChildRef{kFontsProvider},
       .targets = {target}});
  realm.AddRoute(
      {.capabilities = {
           Protocol{fidl::DiscoverableProtocolName<fuchsia_tracing_provider::Registry>}},
       .source = ParentRef(),
       .targets = {target, ChildRef{kFontsProvider}, ChildRef{kMemoryPressureSignaler}}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_memorypressure::Provider>}},
       .source = ChildRef{kMemoryPressureSignaler},
       .targets = {target}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_net_interfaces::State>},
                        Protocol{fidl::DiscoverableProtocolName<fuchsia_posix_socket::Provider>}},
       .source = kNetstackRef,
       .targets = {target}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_kernel::VmexResource>},
                        Protocol{fidl::DiscoverableProtocolName<fuchsia_process::Launcher>},
                        Protocol{fidl::DiscoverableProtocolName<fuchsia_vulkan_loader::Loader>}},
       .source = ParentRef(),
       .targets = {target}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_web::ContextProvider>}},
       .source = ChildRef{kWebContextProvider},
       .targets = {target}});
  realm.AddRoute({.capabilities = {Protocol{
                      fidl::DiscoverableProtocolName<fuchsia_metrics::MetricEventLoggerFactory>}},
                  .source = ChildRef{kFakeCobalt},
                  .targets = {ChildRef{kMemoryPressureSignaler}}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_sysmem::Allocator>},
                        Protocol{fidl::DiscoverableProtocolName<fuchsia_sysmem2::Allocator>}},
       .source = ParentRef(),
       .targets = {ChildRef{kMemoryPressureSignaler}, target}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_kernel::RootJobForInspect>},
                        Protocol{fidl::DiscoverableProtocolName<fuchsia_kernel::Stats>}},
       .source = ParentRef(),
       .targets = {ChildRef{kMemoryPressureSignaler}}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_scheduler::RoleManager>}},
       .source = ParentRef(),
       .targets = {ChildRef{kMemoryPressureSignaler}, target}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_buildinfo::Provider>}},
       .source = ChildRef{kBuildInfoProvider},
       .targets = {target, ChildRef{kWebContextProvider}}});
  realm.AddRoute({.capabilities = {
                      Directory{
                          .name = "root-ssl-certificates",
                          .type = DependencyType::STRONG,
                      },
                      Directory{
                          .name = "tzdata-icu",
                          .type = DependencyType::STRONG,
                      },
                  },
                  .source = ParentRef(),
                  .targets = {ChildRef{kWebContextProvider}}});
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_intl::PropertyProvider>}},
       .source = ChildRef{kIntl},
       .targets = {target}});
}

// static
void WebViewClient::AddToRealm(component_testing::Realm& realm, async_dispatcher_t* dispatcher,
                               WebViewClient** out_client,
                               fuchsia_web::ContextFeatureFlags features) {
  realm.AddLocalChild(kChildName, [dispatcher, out_client, features] {
    return std::make_unique<WebViewClient>(dispatcher, features, out_client);
  });
  AddWebEngineSupportToRealm(realm, kChildRef);
  realm.AddRoute(
      {.capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_ui_app::ViewProvider>}},
       .source = kChildRef,
       .targets = {ParentRef()}});
}

WebViewClient::WebViewClient(async_dispatcher_t* dispatcher,
                             fuchsia_web::ContextFeatureFlags features, WebViewClient** out_client)
    : dispatcher_(dispatcher), features_(features), out_client_(out_client) {
  if (out_client_ != nullptr) {
    *out_client_ = this;
  }
}

WebViewClient::~WebViewClient() {
  if (out_client_ != nullptr && *out_client_ == this) {
    *out_client_ = nullptr;
  }
}

void WebViewClient::LoadUrl(std::string url) {
  FX_CHECK(is_started_);
  is_main_document_loaded_ = false;
  is_window_resized_ = false;
  title_.clear();
  navigation_controller_->LoadUrl({{.url = std::move(url), .params = {}}})
      .Then([](fidl::Result<fuchsia_web::NavigationController::LoadUrl>& result) {
        FX_CHECK(result.is_ok()) << "Error while loading URL: " << result.error_value();
      });
}

void WebViewClient::ExecuteJavaScript(std::string_view script, fit::closure on_complete) {
  FX_CHECK(is_started_);
  web_frame_->ExecuteJavaScript({{.origins = {"*"}, .script = BufferFromString(script)}})
      .Then([on_complete = std::move(on_complete)](
                fidl::Result<fuchsia_web::Frame::ExecuteJavaScript>& result) mutable {
        FX_CHECK(result.is_ok()) << "Error while executing JavaScript: " << result.error_value();
        if (on_complete) {
          on_complete();
        }
      });
}

void WebViewClient::RegisterMessagePort(fit::closure on_registered) {
  FX_CHECK(is_started_);
  ExecuteJavaScript(
      kMessagePortSetupJs, [this, on_registered = std::move(on_registered)]() mutable {
        auto [port_client, port_server] = fidl::Endpoints<fuchsia_web::MessagePort>::Create();
        message_port_ = fidl::Client<fuchsia_web::MessagePort>(std::move(port_client), dispatcher_);

        std::vector<fuchsia_web::OutgoingTransferable> outgoing;
        outgoing.emplace_back(
            fuchsia_web::OutgoingTransferable::WithMessagePort(std::move(port_server)));

        fuchsia_web::WebMessage web_message;
        web_message.data(BufferFromString("REGISTER_PORT"));
        web_message.outgoing_transfer(std::move(outgoing));

        web_frame_->PostMessage({{.target_origin = "*", .message = std::move(web_message)}})
            .Then([](fidl::Result<fuchsia_web::Frame::PostMessage>& result) {
              FX_CHECK(result.is_ok()) << "PostMessage failed: " << result.error_value();
            });
        message_port_->ReceiveMessage().Then(
            [this, on_registered = std::move(on_registered)](
                fidl::Result<fuchsia_web::MessagePort::ReceiveMessage>& result) mutable {
              FX_CHECK(result.is_ok()) << "ReceiveMessage failed: " << result.error_value();
              FX_CHECK(result->message().data().has_value());
              std::string message = StringFromBuffer(*result->message().data());
              if (message == "PORT_REGISTERED WINDOW_RESIZED") {
                is_window_resized_ = true;
              } else {
                FX_CHECK(message == "PORT_REGISTERED") << "Unexpected message: " << message;
              }
              if (on_registered) {
                on_registered();
              }
            });
      });
}

void WebViewClient::ReceiveMessage(fit::function<void(std::string)> callback) {
  FX_CHECK(message_port_.is_valid());
  message_port_->ReceiveMessage().Then(
      [callback =
           std::move(callback)](fidl::Result<fuchsia_web::MessagePort::ReceiveMessage>& result) {
        if (result.is_error()) {
          if (!result.error_value().is_peer_closed()) {
            FX_LOGS(WARNING) << "message_port_->ReceiveMessage failed: " << result.error_value();
          }
          return;
        }
        FX_CHECK(result->message().data().has_value());
        callback(StringFromBuffer(*result->message().data()));
      });
}

void WebViewClient::OnStart() {
  zx::result add_result = outgoing()->AddUnmanagedProtocol<fuchsia_ui_app::ViewProvider>(
      view_provider_bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure));
  FX_CHECK(add_result.is_ok()) << add_result.status_string();

  zx::result provider_client_end = Connect<fuchsia_web::ContextProvider>();
  FX_CHECK(provider_client_end.is_ok()) << provider_client_end.status_string();
  web_context_provider_.Bind(std::move(*provider_client_end), dispatcher_,
                             &web_context_provider_error_handler_);

  zx::result svc_dir = svc();
  FX_CHECK(svc_dir.is_ok()) << svc_dir.status_string();

  fuchsia_web::CreateContextParams params;
  params.service_directory(std::move(*svc_dir));
  params.features(features_);

  auto [context_client, context_server] = fidl::Endpoints<fuchsia_web::Context>::Create();
  web_context_.Bind(std::move(context_client), dispatcher_, &web_context_error_handler_);
  CheckOneWayResult(web_context_provider_->Create(
                        {{.params = std::move(params), .context = std::move(context_server)}}),
                    "web_context_provider_->Create");

  auto [frame_client, frame_server] = fidl::Endpoints<fuchsia_web::Frame>::Create();
  web_frame_.Bind(std::move(frame_client), dispatcher_, &web_frame_error_handler_);
  CheckOneWayResult(web_context_->CreateFrame({{.frame = std::move(frame_server)}}),
                    "web_context_->CreateFrame");

  CheckOneWayResult(
      web_frame_->SetJavaScriptLogLevel({{.level = fuchsia_web::ConsoleLogLevel::kError}}),
      "web_frame_->SetJavaScriptLogLevel");

  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_web::NavigationEventListener>::Create();
  navigation_event_listener_binding_.emplace(dispatcher_, std::move(listener_server), this,
                                             fidl::kIgnoreBindingClosure);
  CheckOneWayResult(
      web_frame_->SetNavigationEventListener({{.listener = std::move(listener_client)}}),
      "web_frame_->SetNavigationEventListener");

  auto [nav_client, nav_server] = fidl::Endpoints<fuchsia_web::NavigationController>::Create();
  navigation_controller_.Bind(std::move(nav_client), dispatcher_);
  CheckOneWayResult(web_frame_->GetNavigationController({{.controller = std::move(nav_server)}}),
                    "web_frame_->GetNavigationController");

  is_started_ = true;
}

void WebViewClient::CreateView2(CreateView2Request& request,
                                CreateView2Completer::Sync& completer) {
  FX_CHECK(request.args().view_creation_token().has_value());
  fuchsia_web::CreateView2Args create_view_args;
  create_view_args.view_creation_token(std::move(*request.args().view_creation_token()));
  CheckOneWayResult(web_frame_->CreateView2({{.args = std::move(create_view_args)}}),
                    "web_frame_->CreateView2");
}

void WebViewClient::CreateViewWithViewRef(CreateViewWithViewRefRequest& request,
                                          CreateViewWithViewRefCompleter::Sync& completer) {
  ZX_PANIC("Not Implemented");
}

void WebViewClient::OnNavigationStateChanged(OnNavigationStateChangedRequest& request,
                                             OnNavigationStateChangedCompleter::Sync& completer) {
  const auto& nav_state = request.change();
  if (nav_state.is_main_document_loaded().has_value()) {
    is_main_document_loaded_ = *nav_state.is_main_document_loaded();
  }
  if (nav_state.page_type().has_value()) {
    FX_CHECK(*nav_state.page_type() != fuchsia_web::PageType::kError);
  }
  if (nav_state.title().has_value()) {
    title_ = *nav_state.title();
    if (cpp23::contains(title_, "window_resized")) {
      is_window_resized_ = true;
    }
  }
  completer.Reply();
}

// static
void WebViewClient::LogFidlError(std::string_view name, fidl::UnbindInfo error) {
  FX_LOGS(WARNING) << name << ": " << error;
}

}  // namespace ui_testing
