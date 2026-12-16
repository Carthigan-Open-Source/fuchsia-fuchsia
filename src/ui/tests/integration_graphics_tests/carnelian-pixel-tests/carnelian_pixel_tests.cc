// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.element/cpp/fidl.h>
#include <fidl/fuchsia.logger/cpp/fidl.h>
#include <fidl/fuchsia.sysmem/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.tracing.provider/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <fidl/fuchsia.ui.input3/cpp/fidl.h>
#include <fidl/fuchsia.vulkan.loader/cpp/fidl.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>
#include <lib/sys/component/cpp/testing/realm_builder_types.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/status.h>

#include <gtest/gtest.h>

#include "src/ui/testing/util/portable_ui_test.h"
#include "src/ui/testing/util/screenshot_helper.h"

namespace integration_tests {

using component_testing::ChildRef;
using component_testing::Dictionary;
using component_testing::ParentRef;
using component_testing::Protocol;

constexpr zx::duration kPredicateTimeout = zx::sec(10);

// Launches a carnelian app which draws a solid filled square on the display and takes a screenshot
// to validate content.
class CarnelianPixelTest : public ui_testing::PortableUITest {
 public:
  std::string GetTestUIStackUrl() override { return "#meta/test-ui-stack.cm"; }

 private:
  void ExtendRealm() override {
    // Add the carnelian component.
    realm_builder().AddChild(
        kCarnelianClient, kCarnelianClientUrl,
        component_testing::ChildOptions{.startup_mode = component_testing::StartupMode::EAGER});

    realm_builder().AddRoute(
        {.capabilities = {
             Protocol{fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>},
             Protocol{fidl::DiscoverableProtocolName<fuchsia_sysmem::Allocator>},
             Protocol{fidl::DiscoverableProtocolName<fuchsia_sysmem2::Allocator>},
             Protocol{fidl::DiscoverableProtocolName<fuchsia_tracing_provider::Registry>},
             Protocol{fidl::DiscoverableProtocolName<fuchsia_vulkan_loader::Loader>}},
         .source = ParentRef(),
         .targets = {ChildRef{kCarnelianClient}}});

    realm_builder().AddRoute({.capabilities = {Dictionary{"diagnostics"}},
                              .source = ParentRef(),
                              .targets = {ChildRef{kCarnelianClient}, kTestUIStackRef}});

    realm_builder().AddRoute(
        {.capabilities = {
             Protocol{fidl::DiscoverableProtocolName<fuchsia_element::GraphicalPresenter>},
             Protocol{fidl::DiscoverableProtocolName<fuchsia_ui_composition::FlatlandFactory>},
             Protocol{fidl::DiscoverableProtocolName<fuchsia_ui_composition::Allocator>},
             Protocol{fidl::DiscoverableProtocolName<fuchsia_ui_input3::Keyboard>}},
         .source = kTestUIStackRef,
         .targets = {ChildRef{kCarnelianClient}}});
  }

  static constexpr auto kCarnelianClient = "carnelian_client";
  static constexpr auto kCarnelianClientUrl = "#meta/static_square.cm";
};

// The carnelian app draws a scene as shown below:-
// The square is drawn in the center of the display with length |display_size().height/2|.
//   __________________________________
//  |                                 |
//  |              BLUE               |
//  |            ---------            |
//  |           |         |           |
//  |           | MAGENTA |           |
//  |            ---------            |
//  |                                 |
//  |_________________________________|
TEST_F(CarnelianPixelTest, ValidPixelTest) {
  const uint32_t total_pixels = display_size().width() * display_size().height();
  const uint32_t square_pixels = display_size().height() / 2 * display_size().height() / 2;
  const uint32_t background_pixels = total_pixels - square_pixels;

  WaitForViewPresentation();

  // Take screenshots till the full scene is rendered (no unrendered pixels remain).
  ASSERT_TRUE(TakeScreenshotUntil(
      [&](const ui_testing::Screenshot& screenshot) {
        auto histogram = screenshot.Histogram();
        if (histogram[utils::Pixel(0, 0, 0, 0)] > 0)
          return false;
        // TODO(https://fxbug.dev/42067818): Switch to exact comparisons after Astro
        // precision issues are resolved.
        EXPECT_NEAR(histogram[utils::kMagenta], square_pixels, display_size().width());
        EXPECT_NEAR(histogram[utils::kBlue], background_pixels, display_size().width());
        return true;
      },
      kPredicateTimeout));
}

}  // namespace integration_tests
