// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/layer.h"

#include <fidl/fuchsia.hardware.display.types/cpp/wire.h>
#include <fidl/fuchsia.math/cpp/wire.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fit/defer.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/event.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <cstdint>
#include <format>
#include <utility>

#include <fbl/intrusive_double_list.h>
#include <fbl/ref_ptr.h>
#include <gtest/gtest.h>

#include "src/graphics/display/drivers/coordinator/fence.h"
#include "src/graphics/display/drivers/coordinator/image-lifecycle-listener.h"
#include "src/graphics/display/drivers/coordinator/image.h"
#include "src/graphics/display/lib/api-types/cpp/alpha-mode.h"
#include "src/graphics/display/lib/api-types/cpp/color.h"
#include "src/graphics/display/lib/api-types/cpp/coordinate-transformation.h"
#include "src/graphics/display/lib/api-types/cpp/driver-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-layer.h"
#include "src/graphics/display/lib/api-types/cpp/event-id.h"
#include "src/graphics/display/lib/api-types/cpp/image-id.h"
#include "src/graphics/display/lib/api-types/cpp/image-metadata.h"
#include "src/graphics/display/lib/api-types/cpp/layer-id.h"
#include "src/graphics/display/lib/api-types/cpp/pixel-format.h"
#include "src/graphics/display/lib/api-types/cpp/rectangle.h"
#include "src/lib/testing/predicates/status.h"

namespace display_coordinator {

namespace {

class StubImageLifecycleListener : public ImageLifecycleListener {
 public:
  using ImageWillBeDestroyedChecker = fit::function<void(display::DriverImageId)>;

  StubImageLifecycleListener() = default;
  ~StubImageLifecycleListener() = default;

  StubImageLifecycleListener(const StubImageLifecycleListener&) = delete;
  StubImageLifecycleListener& operator=(const StubImageLifecycleListener&) = delete;

  // ImageLifecycleListener:
  void ImageWillBeDestroyed(display::DriverImageId driver_image_id) override {}
};

class StubFenceListener : public FenceListener {
 public:
  StubFenceListener() = default;
  ~StubFenceListener() = default;

  StubFenceListener(const StubFenceListener&) = delete;
  StubFenceListener& operator=(const StubFenceListener&) = delete;

  // `FenceListener`:
  void OnFenceSignaled(Fence& fence) override { ++signaled_count_; }

  uint64_t signaled_count() const { return signaled_count_; }

 private:
  uint64_t signaled_count_ = 0;
};

}  // namespace

class LayerTest : public ::testing::Test {
 public:
  LayerTest() : fences_(&fence_listener_, driver_runtime_.GetForegroundDispatcher()->borrow()) {}

  fbl::RefPtr<Image> CreateReadyImage() {
    static constexpr ClientId kClientId(1);
    static constexpr display::ImageMetadata kImageMetadata({
        .width = kDisplayWidth,
        .height = kDisplayHeight,
        .tiling_type = display::ImageTilingType::kLinear,
    });

    display::ImageId image_id = next_image_id_;
    ++next_image_id_;

    display::DriverImageId driver_image_id = next_driver_image_id_;
    ++next_driver_image_id_;

    fbl::RefPtr<Image> image = fbl::AdoptRef(new Image(
        &image_lifecycle_listener_, kImageMetadata, image_id, driver_image_id, nullptr, kClientId));
    return image;
  }

  static void MakeLayerCommitted(
      Layer& layer, fbl::DoublyLinkedList<LayerNode*>& committed_display_config_layer_list) {
    committed_display_config_layer_list.push_front(&layer.committed_display_config_list_node_);
  }

  static const display::DriverLayer& GetDraftLayerConfig(const Layer& layer) {
    return layer.draft_layer_config_;
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime driver_runtime_;

  static constexpr uint32_t kDisplayWidth = 1024;
  static constexpr uint32_t kDisplayHeight = 600;

  display::ImageId next_image_id_ = display::ImageId(1000);
  display::DriverImageId next_driver_image_id_ = display::DriverImageId(2000);

  StubImageLifecycleListener image_lifecycle_listener_;
  StubFenceListener fence_listener_;
  FenceCollection fences_;
};

TEST_F(LayerTest, PrimaryBasic) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);
  fbl::RefPtr<Image> image = CreateReadyImage();
  layer.SetImage(image, /*wait_fence=*/nullptr);
  layer.CommitChanges();
}

TEST_F(LayerTest, SetPrimaryConfigResetsPrimaryProperties) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle image_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  const display::Rectangle cropped_area(
      {.x = 10, .y = 20, .width = kDisplayWidth / 2, .height = kDisplayHeight / 2});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kReflectY, cropped_area,
                           cropped_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kPremultiplied, 0.25f);

  // Calling `SetPrimaryConfig()` on a primary layer resets all primary layer
  // properties, even if the image metadata does not change.
  layer.SetPrimaryConfig(image_metadata);
  const display::DriverLayer& draft = GetDraftLayerConfig(layer);
  EXPECT_EQ(draft.image_metadata(), image_metadata);
  EXPECT_EQ(draft.image_source(), image_area);
  EXPECT_EQ(draft.display_destination(), image_area);
  EXPECT_EQ(draft.image_source_transformation(), display::CoordinateTransformation::kIdentity);
  EXPECT_EQ(draft.alpha_mode(), display::AlphaMode::kDisable);
  EXPECT_EQ(draft.alpha_coefficient(), 1.0f);
}

TEST_F(LayerTest, SetColorConfigDoesNotInheritPrimaryProperties) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kReflectY, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kHwMultiply, 0.02f);

  // Translucent (32% opaque) black, as used by Android's dim layers.
  const display::Color translucent_color({
      .format = display::PixelFormat::kB8G8R8A8,
      .bytes = {{0, 0, 0, 0x52, 0, 0, 0, 0}},
  });
  layer.SetColorConfig(translucent_color, display_area);
  const display::DriverLayer& draft = GetDraftLayerConfig(layer);
  EXPECT_EQ(draft.fallback_color(), translucent_color);
  EXPECT_EQ(draft.display_destination(), display_area);
  EXPECT_EQ(draft.image_source_transformation(), display::CoordinateTransformation::kIdentity);
  EXPECT_EQ(draft.alpha_mode(), display::AlphaMode::kPremultiplied);
  EXPECT_EQ(draft.alpha_coefficient(), 1.0f);
}

TEST_F(LayerTest, SetColorConfigWithOpaqueColorDisablesAlpha) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryAlpha(display::AlphaMode::kPremultiplied, 0.5f);

  const display::Color opaque_rgba_color({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = {{0x12, 0x34, 0x56, 0xff, 0, 0, 0, 0}},
  });
  layer.SetColorConfig(opaque_rgba_color, display_area);
  const display::DriverLayer& draft = GetDraftLayerConfig(layer);
  EXPECT_EQ(draft.alpha_mode(), display::AlphaMode::kDisable);
  EXPECT_EQ(draft.alpha_coefficient(), 1.0f);
}

TEST_F(LayerTest, SetColorConfigDerivesAlphaModeFromColorAlpha) {
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});

  // Byte 3 holds the alpha: the whole 8-bit alpha channel, or the 2-bit alpha
  // in its two most significant bits. Each alpha-carrying format has a
  // translucent row, which fails if `IsOpaqueColor()` stops checking that
  // format. 0xfe pins the 8-bit threshold at fully opaque, and 0xbf and 0xc0
  // bracket the 2-bit one. A format without an alpha channel is opaque
  // whatever byte 3 holds. `kR8G8B8`'s byte 3 is padding, so it is 0, which
  // would read as transparent if the format were treated as having alpha.
  struct Case {
    display::PixelFormat format;
    uint8_t alpha_byte;
    display::AlphaMode expected_alpha_mode;
  };
  static constexpr Case kCases[] = {
      {display::PixelFormat::kR8G8B8A8, 0x52, display::AlphaMode::kPremultiplied},
      {display::PixelFormat::kR8G8B8A8, 0xff, display::AlphaMode::kDisable},
      {display::PixelFormat::kB8G8R8A8, 0xff, display::AlphaMode::kDisable},
      {display::PixelFormat::kB8G8R8A8, 0xfe, display::AlphaMode::kPremultiplied},
      {display::PixelFormat::kR8G8B8, 0x00, display::AlphaMode::kDisable},
      {display::PixelFormat::kA2R10G10B10, 0xbf, display::AlphaMode::kPremultiplied},
      {display::PixelFormat::kA2R10G10B10, 0xc0, display::AlphaMode::kDisable},
      {display::PixelFormat::kA2B10G10R10, 0xbf, display::AlphaMode::kPremultiplied},
      {display::PixelFormat::kA2B10G10R10, 0xc0, display::AlphaMode::kDisable},
  };

  for (const Case& test_case : kCases) {
    SCOPED_TRACE(
        std::format("format {}, alpha byte {:#04x}", test_case.format, test_case.alpha_byte));
    Layer layer(display::LayerId(1));
    const display::Color color({
        .format = test_case.format,
        .bytes = {{0xff, 0xff, 0xff, test_case.alpha_byte, 0, 0, 0, 0}},
    });
    layer.SetColorConfig(color, display_area);
    EXPECT_EQ(GetDraftLayerConfig(layer).alpha_mode(), test_case.expected_alpha_mode);
  }
}

TEST_F(LayerTest, SetPrimaryConfigAfterColorConfigUsesDefaults) {
  Layer layer(display::LayerId(1));

  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  const display::Color translucent_color({
      .format = display::PixelFormat::kB8G8R8A8,
      .bytes = {{0, 0, 0, 0x52, 0, 0, 0, 0}},
  });
  layer.SetColorConfig(translucent_color, display_area);

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  layer.SetPrimaryConfig(image_metadata);
  const display::DriverLayer& draft = GetDraftLayerConfig(layer);
  EXPECT_EQ(draft.image_source(), display_area);
  EXPECT_EQ(draft.display_destination(), display_area);
  EXPECT_EQ(draft.image_source_transformation(), display::CoordinateTransformation::kIdentity);
  EXPECT_EQ(draft.alpha_mode(), display::AlphaMode::kDisable);
  EXPECT_EQ(draft.alpha_coefficient(), 1.0f);
}

TEST_F(LayerTest, CleanUpImage) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);

  auto displayed_image = CreateReadyImage();
  layer.SetImage(displayed_image, /*wait_fence=*/nullptr);
  layer.CommitChanges();

  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));

  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  constexpr display::EventId kWaitFenceId(1);
  ASSERT_OK(fences_.ImportEvent(std::move(event), kWaitFenceId));
  auto fence_release = fit::defer([&] { fences_.ReleaseEvent(kWaitFenceId); });

  auto waiting_image = CreateReadyImage();
  layer.SetImage(waiting_image, fences_.GetFence(kWaitFenceId));
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(2)));

  auto draft_image = CreateReadyImage();
  layer.SetImage(draft_image, /*wait_fence=*/nullptr);

  ASSERT_TRUE(layer.ActivateLatestReadyImage());

  EXPECT_TRUE(layer.committed_image());

  // Nothing should happen if image doesn't match.
  auto not_matching_image = CreateReadyImage();
  EXPECT_FALSE(layer.CleanUpImage(*not_matching_image));
  EXPECT_TRUE(layer.committed_image());

  // Test cleaning up a waiting image.
  EXPECT_FALSE(layer.CleanUpImage(*waiting_image));
  EXPECT_TRUE(layer.committed_image());

  // Test cleaning up a draft image.
  EXPECT_FALSE(layer.CleanUpImage(*draft_image));
  EXPECT_TRUE(layer.committed_image());

  // Test cleaning up the associated image.
  //
  // The layer is not in a display's committed configuration list. So, cleaning up
  // the layer's image doesn't change the committed config.
  EXPECT_FALSE(layer.CleanUpImage(*displayed_image));
  EXPECT_FALSE(layer.committed_image());
}

TEST_F(LayerTest, CleanUpImage_CheckConfigChange) {
  fbl::DoublyLinkedList<LayerNode*> applied_layers;

  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);

  // Clean up images, which doesn't change the committed config.
  {
    fbl::RefPtr<Image> image = CreateReadyImage();
    layer.SetImage(image, /*wait_fence=*/nullptr);
    layer.CommitChanges();
    ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));
    ASSERT_TRUE(layer.ActivateLatestReadyImage());

    EXPECT_TRUE(layer.committed_image());
    // The layer is not in a display's committed configuration list. So, cleaning
    // up the layer's image doesn't change the committed config.
    EXPECT_FALSE(layer.CleanUpImage(*image));
    EXPECT_FALSE(layer.committed_image());
  }

  // Clean up images, which changes the committed config.
  {
    MakeLayerCommitted(layer, applied_layers);

    fbl::RefPtr<Image> image = CreateReadyImage();
    layer.SetImage(image, /*wait_fence=*/nullptr);
    layer.CommitChanges();
    ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(2)));
    ASSERT_TRUE(layer.ActivateLatestReadyImage());

    EXPECT_TRUE(layer.committed_image());

    // The layer is in a display's committed configuration list. So, cleaning up
    // the layer's image changes the committed config.
    EXPECT_TRUE(layer.CleanUpImage(*image));
    EXPECT_FALSE(layer.committed_image());

    applied_layers.clear();
  }
}

TEST_F(LayerTest, CleanUpAllImages) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);

  auto displayed_image = CreateReadyImage();
  layer.SetImage(displayed_image, /*wait_fence=*/nullptr);
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));

  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  constexpr display::EventId kWaitFenceId(1);
  ASSERT_OK(fences_.ImportEvent(std::move(event), kWaitFenceId));
  auto fence_release = fit::defer([&] { fences_.ReleaseEvent(kWaitFenceId); });

  auto waiting_image = CreateReadyImage();
  layer.SetImage(waiting_image, fences_.GetFence(kWaitFenceId));
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(2)));

  auto draft_image = CreateReadyImage();
  layer.SetImage(draft_image, /*wait_fence=*/nullptr);

  ASSERT_TRUE(layer.ActivateLatestReadyImage());

  // The layer is not in a display's committed configuration list. So, cleaning
  // up the layer's image doesn't change the committed config.
  EXPECT_FALSE(layer.CleanUpAllImages());
  EXPECT_FALSE(layer.committed_image());
}

TEST_F(LayerTest, CleanUpAllImages_CheckConfigChange) {
  fbl::DoublyLinkedList<LayerNode*> applied_layers;

  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);

  // Clean up all images, which doesn't change the committed config.
  {
    fbl::RefPtr<Image> image = CreateReadyImage();
    layer.SetImage(image, /*wait_fence=*/nullptr);
    layer.CommitChanges();
    ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));
    ASSERT_TRUE(layer.ActivateLatestReadyImage());

    EXPECT_TRUE(layer.committed_image());
    // The layer is not in a display's committed configuration list. So, cleaning
    // up the layer's image doesn't change the committed config.
    EXPECT_FALSE(layer.CleanUpAllImages());
    EXPECT_FALSE(layer.committed_image());
  }

  // Clean up all images, which changes the committed config.
  {
    MakeLayerCommitted(layer, applied_layers);

    fbl::RefPtr<Image> image = CreateReadyImage();
    layer.SetImage(image, /*wait_fence=*/nullptr);
    layer.CommitChanges();
    ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(2)));
    ASSERT_TRUE(layer.ActivateLatestReadyImage());

    EXPECT_TRUE(layer.committed_image());
    // The layer is in a display's committed configuration list. So, cleaning up
    // the layer's image changes the committed config.
    EXPECT_TRUE(layer.CleanUpAllImages());
    EXPECT_FALSE(layer.committed_image());

    applied_layers.clear();
  }
}

TEST_F(LayerTest, ReuseImageInDifferentConfigs) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);

  fbl::RefPtr<Image> image = CreateReadyImage();
  layer.SetImage(image, /*wait_fence=*/nullptr);
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));
  ASSERT_TRUE(layer.ActivateLatestReadyImage());

  EXPECT_TRUE(layer.committed_image());
  EXPECT_EQ(layer.committed_image()->id(), image->id());

  layer.SetImage(image, /*wait_fence=*/nullptr);
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(2)));
  ASSERT_TRUE(layer.ActivateLatestReadyImage());

  EXPECT_TRUE(layer.committed_image());
  EXPECT_EQ(layer.committed_image()->id(), image->id());
}

TEST_F(LayerTest, ReusedCommittedImageWithPendingFenceDoesNotRegressStamp) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);

  fbl::RefPtr<Image> image1 = CreateReadyImage();
  fbl::RefPtr<Image> image2 = CreateReadyImage();

  // Config 1: activate image1 immediately.
  layer.SetImage(image1, /*wait_fence=*/nullptr);
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));
  ASSERT_TRUE(layer.ActivateLatestReadyImage());
  EXPECT_EQ(layer.committed_image(), image1);
  EXPECT_EQ(layer.GetCurrentClientConfigStamp(), display::ConfigStamp(1));

  zx::event event;
  constexpr display::EventId kWaitFenceId_2(2);
  constexpr display::EventId kWaitFenceId_3(3);
  ASSERT_OK(zx::event::create(0, &event));
  ASSERT_OK(fences_.ImportEvent(std::move(event), kWaitFenceId_2));
  ASSERT_OK(zx::event::create(0, &event));
  ASSERT_OK(fences_.ImportEvent(std::move(event), kWaitFenceId_3));
  auto fence_release = fit::defer([&] {
    fences_.ReleaseEvent(kWaitFenceId_2);
    fences_.ReleaseEvent(kWaitFenceId_3);
  });

  // Config 2: submit image2 behind unsignaled fence 2.
  layer.SetImage(image2, fences_.GetFence(kWaitFenceId_2));
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(2)));
  EXPECT_FALSE(layer.ActivateLatestReadyImage());
  EXPECT_EQ(layer.committed_image(), image1);
  EXPECT_EQ(layer.GetCurrentClientConfigStamp(), display::ConfigStamp(1));

  // Config 3: re-submit the currently committed image1 behind unsignaled fence 3.
  layer.SetImage(image1, fences_.GetFence(kWaitFenceId_3));
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(3)));
  EXPECT_FALSE(layer.ActivateLatestReadyImage());
  // The currently displayed image is still from config 1.
  EXPECT_EQ(layer.committed_image(), image1);
  EXPECT_EQ(layer.GetCurrentClientConfigStamp(), display::ConfigStamp(1));

  // Fence 2 becomes ready before fence 3: activating image2 (stamp 2) must succeed.
  EXPECT_TRUE(layer.MarkFenceReady(*fences_.GetFence(kWaitFenceId_2)));
  ASSERT_TRUE(layer.ActivateLatestReadyImage());
  EXPECT_EQ(layer.committed_image(), image2);
  EXPECT_EQ(layer.GetCurrentClientConfigStamp(), display::ConfigStamp(2));

  // Fence 3 becomes ready: activating image1 (stamp 3) advances the stamp to 3.
  EXPECT_TRUE(layer.MarkFenceReady(*fences_.GetFence(kWaitFenceId_3)));
  ASSERT_TRUE(layer.ActivateLatestReadyImage());
  EXPECT_EQ(layer.committed_image(), image1);
  EXPECT_EQ(layer.GetCurrentClientConfigStamp(), display::ConfigStamp(3));
}

TEST_F(LayerTest, ClearWaitingImagesPreservesCommittedImage) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({.width = kDisplayWidth,
                                               .height = kDisplayHeight,
                                               .tiling_type = display::ImageTilingType::kLinear});
  const display::Rectangle display_area(
      {.x = 0, .y = 0, .width = kDisplayWidth, .height = kDisplayHeight});
  layer.SetPrimaryConfig(image_metadata);
  layer.SetPrimaryPosition(display::CoordinateTransformation::kIdentity, display_area,
                           display_area);
  layer.SetPrimaryAlpha(display::AlphaMode::kDisable, 0);

  fbl::RefPtr<Image> image1 = CreateReadyImage();
  fbl::RefPtr<Image> image2 = CreateReadyImage();

  layer.SetImage(image1, /*wait_fence=*/nullptr);
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));
  ASSERT_TRUE(layer.ActivateLatestReadyImage());

  zx::event event;
  constexpr display::EventId kWaitFenceId(1);
  ASSERT_OK(zx::event::create(0, &event));
  ASSERT_OK(fences_.ImportEvent(std::move(event), kWaitFenceId));
  auto fence_release = fit::defer([&] { fences_.ReleaseEvent(kWaitFenceId); });

  layer.SetImage(image2, fences_.GetFence(kWaitFenceId));
  layer.CommitChanges();
  ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(2)));
  ASSERT_TRUE(layer.HasWaitingImages());

  layer.ClearWaitingImages();
  EXPECT_FALSE(layer.HasWaitingImages());
  EXPECT_EQ(layer.committed_image(), image1);
  EXPECT_EQ(layer.GetCurrentClientConfigStamp(), display::ConfigStamp(1));
  EXPECT_FALSE(layer.MarkFenceReady(*fences_.GetFence(kWaitFenceId)));
}

TEST_F(LayerTest, DraftWaitFenceReleasedOnDiscardAndReconfig) {
  Layer layer(display::LayerId(1));

  const display::ImageMetadata image_metadata({
      .width = kDisplayWidth,
      .height = kDisplayHeight,
      .tiling_type = display::ImageTilingType::kLinear,
  });
  const display::Rectangle display_area({
      .x = 0,
      .y = 0,
      .width = kDisplayWidth,
      .height = kDisplayHeight,
  });
  const display::Color opaque_color({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = {{0x00, 0x00, 0x00, 0xff, 0, 0, 0, 0}},
  });

  auto handle_count = [](const zx::event& event) -> uint32_t {
    zx_info_handle_count_t info{};
    ZX_ASSERT(event.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr) == ZX_OK);
    return info.handle_count;
  };

  auto set_draft_image_with_fence = [&](zx::event& out_event,
                                        fbl::RefPtr<Image>* out_image = nullptr) {
    ASSERT_OK(zx::event::create(/*options=*/0, &out_event));
    zx::event wait_only_event;
    ASSERT_OK(out_event.duplicate(ZX_RIGHT_WAIT, &wait_only_event));
    zx::result<fbl::RefPtr<Fence>> fence_result =
        Fence::CreateOneShot(&fence_listener_, driver_runtime_.GetForegroundDispatcher()->borrow(),
                             std::move(wait_only_event), ZX_EVENT_SIGNALED);
    ASSERT_OK(fence_result);
    ASSERT_NE(fence_result.value(), nullptr);
    fbl::RefPtr<Image> image = CreateReadyImage();
    if (out_image != nullptr) {
      *out_image = image;
    }
    layer.SetImage(std::move(image), std::move(fence_result).value());
    EXPECT_EQ(handle_count(out_event), 2u);
  };

  layer.SetPrimaryConfig(image_metadata);

  // `DiscardChanges()` releases the draft wait fence.
  {
    zx::event event;
    ASSERT_NO_FATAL_FAILURE(set_draft_image_with_fence(event));
    layer.DiscardChanges();
    EXPECT_EQ(handle_count(event), 1u);
  }

  // `SetPrimaryConfig()` releases the draft wait fence.
  {
    zx::event event;
    ASSERT_NO_FATAL_FAILURE(set_draft_image_with_fence(event));
    layer.SetPrimaryConfig(image_metadata);
    EXPECT_EQ(handle_count(event), 1u);
  }

  // `SetColorConfig()` releases the draft wait fence.
  {
    zx::event event;
    ASSERT_NO_FATAL_FAILURE(set_draft_image_with_fence(event));
    layer.SetColorConfig(opaque_color, display_area);
    EXPECT_EQ(handle_count(event), 1u);
  }

  layer.SetPrimaryConfig(image_metadata);

  // Overwriting the draft image with `SetImage()` releases the previous draft
  // wait fence.
  {
    zx::event event;
    ASSERT_NO_FATAL_FAILURE(set_draft_image_with_fence(event));
    layer.SetImage(CreateReadyImage(), /*wait_fence=*/nullptr);
    EXPECT_EQ(handle_count(event), 1u);
  }

  // `CleanUpImage()` releases a draft image's wait fence.
  {
    zx::event event;
    fbl::RefPtr<Image> draft_image;
    ASSERT_NO_FATAL_FAILURE(set_draft_image_with_fence(event, &draft_image));
    EXPECT_FALSE(layer.CleanUpImage(*draft_image));
    EXPECT_EQ(handle_count(event), 1u);
  }

  // `CleanUpImage()` releases a waiting image's wait fence and cancels its
  // async wait.
  {
    zx::event event;
    fbl::RefPtr<Image> waiting_image;
    ASSERT_NO_FATAL_FAILURE(set_draft_image_with_fence(event, &waiting_image));
    ASSERT_TRUE(layer.ResolveDraftImage(display::ConfigStamp(1)));
    EXPECT_EQ(handle_count(event), 2u);
    EXPECT_FALSE(layer.CleanUpImage(*waiting_image));
    EXPECT_EQ(handle_count(event), 1u);
    ASSERT_OK(event.signal(/*clear_mask=*/0, /*set_mask=*/ZX_EVENT_SIGNALED));
    driver_runtime_.RunUntilIdle();
    EXPECT_EQ(fence_listener_.signaled_count(), 0u);
  }
}

}  // namespace display_coordinator
