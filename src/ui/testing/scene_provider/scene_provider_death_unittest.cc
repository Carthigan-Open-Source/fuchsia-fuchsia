// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.session.scene/cpp/fidl.h>

#include <gtest/gtest.h>

#include "src/ui/testing/scene_provider/scene_provider_test_fixture.h"

namespace ui_testing {
namespace {

class SceneProviderDeathTest : public SceneProviderTest {
 protected:
  void PresentClientViewAndRun() {
    EXPECT_TRUE(controller()
                    ->PresentClientView({{.viewport_creation_token = MakeViewportCreationToken()}})
                    .is_ok());
    RunLoopUntilIdle();
  }
};

TEST_F(SceneProviderDeathTest, PresentClientViewDomainErrorCrashes) {
  fake_scene_manager().SetPresentRootViewError(
      fuchsia_session_scene::PresentRootViewError::kInternalError);

  EXPECT_DEATH(PresentClientViewAndRun(), "Failed to present root view");
}

TEST_F(SceneProviderDeathTest, PresentClientViewTransportErrorCrashes) {
  fake_scene_manager().SetCloseChannelOnPresentRootView(true);

  EXPECT_DEATH(PresentClientViewAndRun(), "Failed to present root view");
}

}  // namespace
}  // namespace ui_testing
