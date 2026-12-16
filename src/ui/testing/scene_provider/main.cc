// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/syslog/cpp/macros.h>

#include "src/ui/testing/scene_provider/scene_provider.h"

namespace {

int run_scene_provider(int argc, const char** argv) {
  FX_LOGS(INFO) << "Scene provider starting";

  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
  component::OutgoingDirectory outgoing(loop.dispatcher());

  auto svc = component::OpenServiceRoot();
  FX_CHECK(svc.is_ok()) << "Failed to open service root: " << svc.status_string();

  ui_testing::SceneProvider scene_provider(loop.dispatcher(), std::move(*svc));
  auto add_controller_result = outgoing.AddUnmanagedProtocol<fuchsia_ui_test_scene::Controller>(
      scene_provider.GetSceneControllerHandler());
  FX_CHECK(add_controller_result.is_ok()) << "Failed to add fuchsia.ui.test.scene.Controller: "
                                          << add_controller_result.status_string();

  auto add_presenter_result = outgoing.AddUnmanagedProtocol<fuchsia_element::GraphicalPresenter>(
      scene_provider.GetGraphicalPresenterHandler());
  FX_CHECK(add_presenter_result.is_ok()) << "Failed to add fuchsia.element.GraphicalPresenter: "
                                         << add_presenter_result.status_string();

  auto serve_result = outgoing.ServeFromStartupInfo();
  FX_CHECK(serve_result.is_ok()) << "Failed to serve outgoing directory: "
                                 << serve_result.status_string();

  loop.Run();
  return 0;
}

}  // namespace

int main(int argc, const char** argv) { return run_scene_provider(argc, argv); }
