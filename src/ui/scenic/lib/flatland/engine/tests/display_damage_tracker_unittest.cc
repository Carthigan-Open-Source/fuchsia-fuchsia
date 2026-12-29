// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/engine/display_damage_tracker.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>

#include <array>
#include <memory>
#include <utility>
#include <variant>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/ui/scenic/lib/flatland/image_import/imported_collection.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"
#include "src/ui/scenic/lib/flatland/image_import/testing/image_import_test_peer.h"
#include "src/ui/scenic/lib/types/blend_mode.h"
#include "src/ui/scenic/lib/types/rectangle.h"
#include "src/ui/scenic/lib/types/rectangle_f.h"
#include "src/ui/scenic/lib/types/rotate_flip.h"

namespace flatland::test {

class DisplayDamageTrackerTestPeer {
 public:
  static types::Rectangle MapSourceDamageToDisplay(const ResolvedLayer& layer,
                                                   const types::Rectangle& src_damage,
                                                   uint32_t display_width,
                                                   uint32_t display_height) {
    return DisplayDamageTracker::MapSourceDamageToDisplay(layer, src_damage, display_width,
                                                          display_height);
  }

  static void SetTargetPendingDamage(DisplayDamageTracker& tracker, uint32_t vmo,
                                     std::vector<types::Rectangle> pending_damage) {
    tracker.targets_[vmo].pending_damage = std::move(pending_damage);
  }

  static void SetTargetFullDamage(DisplayDamageTracker& tracker, uint32_t vmo, bool full_damage) {
    tracker.targets_[vmo].full_damage = full_damage;
  }
};

namespace {

using testing::ElementsAre;

ResolvedLayer MakeImageLayer(
    types::RectangleF dest, allocation::GlobalImageId image_id, uint64_t serial,
    std::span<const types::Rectangle> damage = {},
    types::RectangleF src = types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 100}),
    types::RotateFlip transform = types::RotateFlip::kIdentity(),
    LayerHandle layer_handle = LayerHandle(1, 1)) {
  return ResolvedLayer{
      .geometry = SrcToDest(src, dest, transform),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = types::BlendMode::kReplace(),
      .content = ResolvedLayer::ImageContent{
          .image_id = image_id,
          .width = static_cast<uint32_t>(src.width()),
          .height = static_cast<uint32_t>(src.height()),
          .content_serial = serial,
          .hint_damage_rects = damage,
      },
      .layer_handle = layer_handle,
  };
}

ResolvedLayer MakeSolidColorLayer(types::RectangleF dest, std::array<float, 4> color,
                                  LayerHandle layer_handle = LayerHandle(1, 1)) {
  return ResolvedLayer{
      .geometry = SrcToDest(dest),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = types::BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = color},
      .layer_handle = layer_handle,
  };
}

TEST(DisplayDamageTrackerTest, MapSourceDamageAllRotateFlipOrientations) {
  // 100x200 source image, damage at (10, 20, 30, 40) -> normalized u=[0.1, 0.4], v=[0.1, 0.3].
  const types::RectangleF src({.x = 0, .y = 0, .width = 100, .height = 200});
  const types::Rectangle src_damage({.x = 10, .y = 20, .width = 30, .height = 40});

  struct Case {
    const char* name;
    types::RotateFlip transform;
    types::RectangleF dest;
    types::Rectangle expected;
  };

  const std::vector<Case> cases = {
      {"kIdentity", types::RotateFlip::kIdentity(),
       types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 200}),
       types::Rectangle({.x = 10, .y = 20, .width = 30, .height = 40})},
      {"kReflectX", types::RotateFlip::kReflectX(),
       types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 200}),
       types::Rectangle({.x = 10, .y = 140, .width = 30, .height = 40})},
      {"kReflectY", types::RotateFlip::kReflectY(),
       types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 200}),
       types::Rectangle({.x = 60, .y = 20, .width = 30, .height = 40})},
      {"kRotateCcw180", types::RotateFlip::kRotateCcw180(),
       types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 200}),
       types::Rectangle({.x = 60, .y = 140, .width = 30, .height = 40})},
      {"kRotateCcw90", types::RotateFlip::kRotateCcw90(),
       types::RectangleF({.x = 0, .y = 0, .width = 200, .height = 100}),
       types::Rectangle({.x = 20, .y = 60, .width = 40, .height = 30})},
      {"kRotateCcw90ReflectX", types::RotateFlip::kRotateCcw90ReflectX(),
       types::RectangleF({.x = 0, .y = 0, .width = 200, .height = 100}),
       types::Rectangle({.x = 20, .y = 10, .width = 40, .height = 30})},
      {"kRotateCcw90ReflectY", types::RotateFlip::kRotateCcw90ReflectY(),
       types::RectangleF({.x = 0, .y = 0, .width = 200, .height = 100}),
       types::Rectangle({.x = 140, .y = 60, .width = 40, .height = 30})},
      {"kRotateCcw270", types::RotateFlip::kRotateCcw270(),
       types::RectangleF({.x = 0, .y = 0, .width = 200, .height = 100}),
       types::Rectangle({.x = 140, .y = 10, .width = 40, .height = 30})},
  };

  for (const Case& c : cases) {
    SCOPED_TRACE(c.name);
    const ResolvedLayer layer =
        MakeImageLayer(c.dest, allocation::GlobalImageId(1), 1, {}, src, c.transform);
    const types::Rectangle mapped =
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(layer, src_damage, 400, 400);
    EXPECT_EQ(mapped, c.expected);
  }
}

TEST(DisplayDamageTrackerTest, MapSourceDamageScaledAddsBilinearPadding) {
  const types::RectangleF src({.x = 0, .y = 0, .width = 100, .height = 100});
  const types::RectangleF dest({.x = 50, .y = 50, .width = 200, .height = 200});
  const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);

  const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
      layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 500, 500);
  // 2x scale expands [10, 20] by 1 source texel to [9, 21], mapping to [68, 92] (width 24).
  EXPECT_EQ(mapped, types::Rectangle({.x = 68, .y = 68, .width = 24, .height = 24}));
}

TEST(DisplayDamageTrackerTest, MapSourceDamageRotatedAnisotropicScale) {
  const types::RectangleF src({.x = 0, .y = 0, .width = 400, .height = 200});
  const types::RectangleF dest({.x = 0, .y = 0, .width = 50, .height = 200});
  const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src,
                                             types::RotateFlip::kRotateCcw90());
  const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
      layer, types::Rectangle({.x = 42, .y = 42, .width = 16, .height = 16}), 500, 500);
  EXPECT_EQ(mapped, types::Rectangle({.x = 9, .y = 170, .width = 7, .height = 10}));
}

TEST(DisplayDamageTrackerTest, MapSourceDamageSubsampledYuvPadding) {
  auto make_layer_with_format = [](types::RectangleF src, types::RectangleF dest,
                                   fuchsia_images2::PixelFormat format) {
    auto collection = std::make_shared<ImportedCollection>(allocation::GlobalBufferCollectionId(1));
    ImageImportTestPeer::SetCollectionState(
        *collection, ImportedCollection::State::kGpuOnly,
        fuchsia_hardware_display_types::wire::kImageTilingTypeLinear, /*per_buffer_bytes=*/4096,
        format);
    auto image = std::make_shared<ImportedImage>(
        allocation::ImageMetadata{
            .collection_id = allocation::GlobalBufferCollectionId(1),
            .identifier = allocation::GlobalImageId(1),
            .vmo_index = 0,
            .width = static_cast<uint32_t>(src.width()),
            .height = static_cast<uint32_t>(src.height()),
        },
        ImageReadinessPolicy::kWaitForImports, nullptr, nullptr);
    ImageImportTestPeer::SetCollection(*image, collection);
    ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    std::get<ResolvedLayer::ImageContent>(layer.content).image = image.get();
    return std::tuple{std::move(collection), std::move(image), layer};
  };

  auto cleanup = [](auto& collection, auto& image) {
    ImageImportTestPeer::ClearForDestruction(*image);
    ImageImportTestPeer::ClearCollectionForDestruction(*collection);
  };

  // 1:1 integer-aligned NV12 still applies 3-texel chroma bleed padding.
  {
    const types::RectangleF rect({.x = 0, .y = 0, .width = 100, .height = 100});
    auto [coll, img, layer] =
        make_layer_with_format(rect, rect, fuchsia_images2::PixelFormat::kNv12);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 16, .y = 16, .width = 16, .height = 16}), 500, 500),
              types::Rectangle({.x = 13, .y = 13, .width = 22, .height = 22}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 11, .y = 11, .width = 2, .height = 2}), 500, 500),
              types::Rectangle({.x = 8, .y = 8, .width = 8, .height = 8}));
    cleanup(coll, img);
  }

  // 1:1 integer-aligned BGRA remains unpadded.
  {
    const types::RectangleF rect({.x = 0, .y = 0, .width = 100, .height = 100});
    auto [coll, img, layer] =
        make_layer_with_format(rect, rect, fuchsia_images2::PixelFormat::kB8G8R8A8);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 16, .y = 16, .width = 16, .height = 16}), 500, 500),
              types::Rectangle({.x = 16, .y = 16, .width = 16, .height = 16}));
    cleanup(coll, img);
  }

  // 2x upscaled NV12 pads by 3 source texels (= 6 display pixels on each side).
  {
    auto [coll, img, layer] =
        make_layer_with_format(types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 100}),
                               types::RectangleF({.x = 0, .y = 0, .width = 200, .height = 200}),
                               fuchsia_images2::PixelFormat::kNv12);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 500, 500),
              types::Rectangle({.x = 14, .y = 14, .width = 32, .height = 32}));
    cleanup(coll, img);
  }

  // 1:1 integer-aligned I420 applies 3-texel chroma bleed padding (`3.0 > 1.0 / 1.0`).
  {
    const types::RectangleF rect({.x = 0, .y = 0, .width = 100, .height = 100});
    auto [coll, img, layer] =
        make_layer_with_format(rect, rect, fuchsia_images2::PixelFormat::kI420);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 16, .y = 16, .width = 16, .height = 16}), 500, 500),
              types::Rectangle({.x = 13, .y = 13, .width = 22, .height = 22}));
    cleanup(coll, img);
  }

  // 2x downscaled I420 uses `max(3.0, 1.0 / 0.5) = 3.0` source texels (`3.0 > 1.0 / scale`),
  // unlike non-YUV bilinear padding (`2.0` source texels, which would produce `{9, 9, 12, 12}`).
  {
    auto [coll, img, layer] =
        make_layer_with_format(types::RectangleF({.x = 0, .y = 0, .width = 200, .height = 200}),
                               types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 100}),
                               fuchsia_images2::PixelFormat::kI420);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 20, .y = 20, .width = 20, .height = 20}), 500, 500),
              types::Rectangle({.x = 8, .y = 8, .width = 14, .height = 14}));
    cleanup(coll, img);
  }

  // 4x downscaled I420 uses `max(3.0, 1.0 / 0.25) = 4.0` source texels.
  {
    auto [coll, img, layer] =
        make_layer_with_format(types::RectangleF({.x = 0, .y = 0, .width = 400, .height = 400}),
                               types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 100}),
                               fuchsia_images2::PixelFormat::kI420);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 42, .y = 42, .width = 16, .height = 16}), 500, 500),
              types::Rectangle({.x = 9, .y = 9, .width = 7, .height = 7}));
    cleanup(coll, img);
  }
}

TEST(DisplayDamageTrackerTest, MapSourceDamageUpscaleAndCropBleed) {
  // 1. 4x upscale.
  {
    const types::RectangleF src({.x = 0, .y = 0, .width = 100, .height = 100});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 400, .height = 400});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 36, .y = 36, .width = 48, .height = 48}));
  }

  // 2. 8x upscale.
  {
    const types::RectangleF src({.x = 0, .y = 0, .width = 100, .height = 100});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 800, .height = 800});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 72, .y = 72, .width = 96, .height = 96}));
  }

  // 3. Adjacent out-of-crop texel bleed.
  {
    const types::RectangleF src({.x = 10, .y = 0, .width = 100, .height = 100});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 400, .height = 400});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 9, .y = 0, .width = 1, .height = 100}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 0, .y = 0, .width = 4, .height = 400}));
  }

  // 4. Fractional `src_w` / `src_h`.
  {
    const types::RectangleF src({.x = 0, .y = 0, .width = 100.5f, .height = 100.5f});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 100.5f, .height = 100.5f});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 9, .y = 9, .width = 12, .height = 12}));
  }

  // 5a. Small width-only scale delta (< 1e-3f) still triggers bilinear padding.
  {
    const types::RectangleF src({.x = 0, .y = 0, .width = 100, .height = 100});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 100.0005f, .height = 100.f});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 9, .y = 9, .width = 13, .height = 12}));
  }

  // 5b. Small height-only scale delta (< 1e-3f) still triggers bilinear padding.
  {
    const types::RectangleF src({.x = 0, .y = 0, .width = 100, .height = 100});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 100.f, .height = 100.0005f});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 9, .y = 9, .width = 12, .height = 13}));
  }

  // 6a. Unaligned 2x downscale requires `1 / scale` (2 texels) to retain a 1 px dest margin.
  {
    const types::RectangleF src({.x = 0, .y = 0, .width = 200, .height = 200});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 100, .height = 100});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 21, .y = 21, .width = 18, .height = 18}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 9, .y = 9, .width = 12, .height = 12}));
  }

  // 6b. Unaligned 4x downscale requires `1 / scale` (4 texels) to retain a 1 px dest margin.
  {
    const types::RectangleF src({.x = 0, .y = 0, .width = 400, .height = 400});
    const types::RectangleF dest({.x = 0, .y = 0, .width = 100, .height = 100});
    const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);
    const types::Rectangle mapped = DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
        layer, types::Rectangle({.x = 42, .y = 42, .width = 16, .height = 16}), 1000, 1000);
    EXPECT_EQ(mapped, types::Rectangle({.x = 9, .y = 9, .width = 7, .height = 7}));
  }
}

TEST(DisplayDamageTrackerTest, MapSourceDamageNonZeroSrcOriginAndClipping) {
  const types::RectangleF src({.x = 50, .y = 40, .width = 100, .height = 100});
  const types::RectangleF dest({.x = 10, .y = 20, .width = 100, .height = 100});
  const ResolvedLayer layer = MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {}, src);

  // In-bounds source damage subtracts non-zero `src` origin.
  EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                layer, types::Rectangle({.x = 60, .y = 50, .width = 20, .height = 30}), 500, 500),
            types::Rectangle({.x = 20, .y = 30, .width = 20, .height = 30}));

  // Partially overlapping source damage clips to `geometry.src`.
  EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                layer, types::Rectangle({.x = 40, .y = 30, .width = 20, .height = 20}), 500, 500),
            types::Rectangle({.x = 10, .y = 20, .width = 10, .height = 10}));

  // Strictly disjoint source damage returns empty (both axes and each axis individually).
  EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                layer, types::Rectangle({.x = 0, .y = 0, .width = 40, .height = 40}), 500, 500),
            types::Rectangle());
  EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                layer, types::Rectangle({.x = 0, .y = 60, .width = 40, .height = 20}), 500, 500),
            types::Rectangle());
  EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                layer, types::Rectangle({.x = 60, .y = 0, .width = 20, .height = 30}), 500, 500),
            types::Rectangle());

  // Exact-edge touching damage on each axis returns empty (1:1 integer and fractional `dest` after
  // the 1-texel bilinear pad so `ix1 == ix0` / `iy1 == iy0` cannot expand to a 1 px dest rect).
  EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                layer, types::Rectangle({.x = 30, .y = 60, .width = 20, .height = 20}), 500, 500),
            types::Rectangle());
  EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                layer, types::Rectangle({.x = 60, .y = 20, .width = 20, .height = 20}), 500, 500),
            types::Rectangle());
  {
    const types::RectangleF frac_dest({.x = 10.5f, .y = 20.5f, .width = 100.f, .height = 100.f});
    const ResolvedLayer frac_layer =
        MakeImageLayer(frac_dest, allocation::GlobalImageId(1), 1, {}, src);
    // `pad_u = pad_v = 1.0`: `x1 = 49 -> 50 == src.x`, `x0 = 151 -> 150 == src.x + src.width`,
    // `y1 = 39 -> 40 == src.y`, `y0 = 141 -> 140 == src.y + src.height`.
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
            frac_layer, types::Rectangle({.x = 29, .y = 60, .width = 20, .height = 20}), 500, 500),
        types::Rectangle());
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
            frac_layer, types::Rectangle({.x = 151, .y = 60, .width = 20, .height = 20}), 500, 500),
        types::Rectangle());
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
            frac_layer, types::Rectangle({.x = 60, .y = 19, .width = 20, .height = 20}), 500, 500),
        types::Rectangle());
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
            frac_layer, types::Rectangle({.x = 60, .y = 141, .width = 20, .height = 20}), 500, 500),
        types::Rectangle());
  }
}

TEST(DisplayDamageTrackerTest, MapSourceDamageEmptySrcAndDegenerateInputs) {
  // Empty `src` (both axes or single-axis, including non-zero `src` origin) on an `ImageContent`
  // layer resets `(src_x, src_y)` to `(0, 0)` and falls back to `(0, 0, width, height)`.
  for (const types::RectangleF empty_src : {
           types::RectangleF({.x = 0, .y = 0, .width = 0, .height = 0}),
           types::RectangleF({.x = 25, .y = 35, .width = 0, .height = 100}),
           types::RectangleF({.x = 25, .y = 35, .width = 100, .height = 0}),
       }) {
    ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 100}),
                       allocation::GlobalImageId(1), 1, {}, empty_src);
    auto& img = std::get<ResolvedLayer::ImageContent>(layer.content);
    img.width = 100;
    img.height = 100;
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 10, .y = 20, .width = 30, .height = 40}), 500, 500),
              types::Rectangle({.x = 10, .y = 20, .width = 30, .height = 40}));
  }

  // Empty `src` on a `SolidColorContent` layer or `ImageContent` with zero `width` and/or `height`
  // returns full clamped `dest`, even when `src_damage` would otherwise be disjoint.
  {
    const types::RectangleF dest({.x = 10, .y = 20, .width = 50, .height = 60});
    const types::Rectangle disjoint_damage({.x = 500, .y = 500, .width = 10, .height = 10});
    const ResolvedLayer solid = MakeSolidColorLayer(dest, {1.f, 0.f, 0.f, 1.f});
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(solid, disjoint_damage, 500, 500),
        types::Rectangle({.x = 10, .y = 20, .width = 50, .height = 60}));

    for (const std::pair<uint32_t, uint32_t> dims : {
             std::pair<uint32_t, uint32_t>{0, 0},
             std::pair<uint32_t, uint32_t>{0, 100},
             std::pair<uint32_t, uint32_t>{100, 0},
         }) {
      ResolvedLayer zero_img =
          MakeImageLayer(dest, allocation::GlobalImageId(1), 1, {},
                         types::RectangleF({.x = 0, .y = 0, .width = 0, .height = 0}));
      auto& img = std::get<ResolvedLayer::ImageContent>(zero_img.content);
      img.width = dims.first;
      img.height = dims.second;
      EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(zero_img, disjoint_damage,
                                                                       500, 500),
                types::Rectangle({.x = 10, .y = 20, .width = 50, .height = 60}));
    }
  }

  // Degenerate dimensions return empty.
  {
    const types::RectangleF rect({.x = 0, .y = 0, .width = 100, .height = 100});
    const ResolvedLayer layer = MakeImageLayer(rect, allocation::GlobalImageId(1), 1, {}, rect);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 10, .y = 10, .width = 0, .height = 10}), 500, 500),
              types::Rectangle());
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 0}), 500, 500),
              types::Rectangle());
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 0, 500),
              types::Rectangle());
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 500, 0),
              types::Rectangle());

    const ResolvedLayer zero_dest_w =
        MakeImageLayer(types::RectangleF({.x = 0, .y = 0, .width = 0, .height = 100}),
                       allocation::GlobalImageId(1), 1, {}, rect);
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
            zero_dest_w, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 500, 500),
        types::Rectangle());

    const ResolvedLayer zero_dest_h =
        MakeImageLayer(types::RectangleF({.x = 0, .y = 0, .width = 100, .height = 0}),
                       allocation::GlobalImageId(1), 1, {}, rect);
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
            zero_dest_h, types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10}), 500, 500),
        types::Rectangle());
  }
}

TEST(DisplayDamageTrackerTest, MapSourceDamageFractionalAndDestEdgeClamp) {
  const types::Rectangle dmg({.x = 10, .y = 10, .width = 10, .height = 10});

  // Isolate fractional `dest.x`.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 10.5f, .y = 10.f, .width = 100.f, .height = 100.f}),
                       allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0.f, .y = 0.f, .width = 100.f, .height = 100.f}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(layer, dmg, 500, 500),
              types::Rectangle({.x = 19, .y = 19, .width = 13, .height = 12}));
  }

  // Isolate fractional `dest.y`.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 10.f, .y = 10.5f, .width = 100.f, .height = 100.f}),
                       allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0.f, .y = 0.f, .width = 100.f, .height = 100.f}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(layer, dmg, 500, 500),
              types::Rectangle({.x = 19, .y = 19, .width = 12, .height = 13}));
  }

  // Isolate fractional `src.x`.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 10.f, .y = 10.f, .width = 100.f, .height = 100.f}),
                       allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0.5f, .y = 0.f, .width = 100.f, .height = 100.f}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(layer, dmg, 500, 500),
              types::Rectangle({.x = 18, .y = 19, .width = 13, .height = 12}));
  }

  // Isolate fractional `src.y`.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 10.f, .y = 10.f, .width = 100.f, .height = 100.f}),
                       allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0.f, .y = 0.5f, .width = 100.f, .height = 100.f}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(layer, dmg, 500, 500),
              types::Rectangle({.x = 19, .y = 18, .width = 12, .height = 13}));
  }

  // Isolate fractional `src.width`.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 0.f, .y = 0.f, .width = 100.5f, .height = 100.f}),
                       allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0.f, .y = 0.f, .width = 100.5f, .height = 100.f}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(layer, dmg, 1000, 1000),
              types::Rectangle({.x = 9, .y = 9, .width = 12, .height = 12}));
  }

  // Isolate fractional `src.height`.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 0.f, .y = 0.f, .width = 100.f, .height = 100.5f}),
                       allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0.f, .y = 0.f, .width = 100.f, .height = 100.5f}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(layer, dmg, 1000, 1000),
              types::Rectangle({.x = 9, .y = 9, .width = 12, .height = 12}));
  }

  // Padding clamps to `geometry.dest` edges.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = 50.f, .y = 50.f, .width = 200.f, .height = 200.f}),
                       allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0.f, .y = 0.f, .width = 100.f, .height = 100.f}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 0, .y = 0, .width = 10, .height = 10}), 500, 500),
              types::Rectangle({.x = 50, .y = 50, .width = 22, .height = 22}));
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 90, .y = 90, .width = 10, .height = 10}), 500, 500),
              types::Rectangle({.x = 228, .y = 228, .width = 22, .height = 22}));
  }
}

TEST(DisplayDamageTrackerTest, MapSourceDamageClampsToDisplayBounds) {
  const types::RectangleF src({.x = 0, .y = 0, .width = 100, .height = 100});

  // Partially off-screen `dest` clamps to `[0, 60] x [0, 60]`.
  {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = -20, .y = -10, .width = 100, .height = 100}),
                       allocation::GlobalImageId(1), 1, {}, src);
    EXPECT_EQ(DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
                  layer, types::Rectangle({.x = 0, .y = 0, .width = 100, .height = 100}), 60, 60),
              types::Rectangle({.x = 0, .y = 0, .width = 60, .height = 60}));
  }

  // Completely off-screen layers return empty (both axes and each axis individually).
  for (const types::RectangleF offscreen_dest : {
           types::RectangleF({.x = 200, .y = 200, .width = 50, .height = 50}),
           types::RectangleF({.x = -100, .y = -100, .width = 50, .height = 50}),
           types::RectangleF({.x = 100, .y = 10, .width = 50, .height = 50}),
           types::RectangleF({.x = -50, .y = 10, .width = 50, .height = 50}),
           types::RectangleF({.x = 10, .y = 100, .width = 50, .height = 50}),
           types::RectangleF({.x = 10, .y = -50, .width = 50, .height = 50}),
       }) {
    const ResolvedLayer offscreen =
        MakeImageLayer(offscreen_dest, allocation::GlobalImageId(1), 1, {},
                       types::RectangleF({.x = 0, .y = 0, .width = 50, .height = 50}));
    EXPECT_EQ(
        DisplayDamageTrackerTestPeer::MapSourceDamageToDisplay(
            offscreen, types::Rectangle({.x = 0, .y = 0, .width = 50, .height = 50}), 100, 100),
        types::Rectangle());
  }
}

TEST(DisplayDamageTrackerTest, TripleBufferRingAccumulatesDamagePerTarget) {
  DisplayDamageTracker tracker;
  const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
  const types::Rectangle d1({.x = 10, .y = 10, .width = 20, .height = 20});
  const types::Rectangle d2({.x = 100, .y = 100, .width = 30, .height = 30});
  const types::Rectangle d3({.x = 400, .y = 400, .width = 40, .height = 40});

  // Frame 0 -> RT[0] (uninitialized => full damage).
  {
    const std::vector<ResolvedLayer> layers = {
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull)};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 3,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(0);
  }

  // Frame 1 -> RT[1] (uninitialized => full damage), RT[0] records d1.
  {
    const std::array<types::Rectangle, 1> dmg = {d1};
    const std::vector<ResolvedLayer> layers = {
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 2, dmg, kFull)};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 3,
        .curr_vmo = 1,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(1);
  }

  // Frame 2 -> RT[2] (uninitialized => full damage), RT[0] records d2, RT[1] records d2.
  {
    const std::array<types::Rectangle, 1> dmg = {d2};
    const std::vector<ResolvedLayer> layers = {
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 3, dmg, kFull)};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 3,
        .curr_vmo = 2,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(2);
  }

  // Frame 3 -> RT[0] (initialized => must receive d1, d2, d3).
  {
    const std::array<types::Rectangle, 1> dmg = {d3};
    const std::vector<ResolvedLayer> layers = {
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 4, dmg, kFull)};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 3,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(d1, d2, d3));
    tracker.OnGpuFrameRendered(0);
  }

  // Frame 4: identical static scene (same serial) -> `SkipRender` reusing RT[0].
  {
    const std::vector<ResolvedLayer> layers = {
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 4, {}, kFull)};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 3,
        .curr_vmo = 1,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan).reuse_vmo, 0u);
  }

  // Frame 5: serial incremented by 1 with `[{0, 0, 0, 0}]` sentinel -> still `SkipRender`.
  {
    const std::array<types::Rectangle, 1> no_dmg = {
        types::Rectangle({.x = 0, .y = 0, .width = 0, .height = 0})};
    const std::vector<ResolvedLayer> layers = {
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 5, no_dmg, kFull)};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 3,
        .curr_vmo = 1,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan).reuse_vmo, 0u);
  }
}

TEST(DisplayDamageTrackerTest, SkipRenderReusesNonZeroVmoAndPreservesPendingDamage) {
  DisplayDamageTracker tracker;
  const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
  const types::Rectangle d1({.x = 10, .y = 10, .width = 20, .height = 20});
  const types::Rectangle d2({.x = 100, .y = 100, .width = 30, .height = 30});
  const types::Rectangle d3({.x = 400, .y = 400, .width = 40, .height = 40});
  const types::Rectangle d4({.x = 600, .y = 600, .width = 25, .height = 25});
  const types::Rectangle d5({.x = 700, .y = 700, .width = 25, .height = 25});

  auto run_frame = [&](uint32_t curr_vmo, uint64_t serial, std::span<const types::Rectangle> dmg) {
    const std::array<ResolvedLayer, 1> layers = {
        MakeImageLayer(kFull, allocation::GlobalImageId(1), serial, dmg, kFull)};
    return tracker.PrepareGpuFrame({
        .vmo_count = 3,
        .curr_vmo = curr_vmo,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
  };

  // Initialize RT[0], RT[1], RT[2], then render RT[0] with d3.
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run_frame(0, 1, {})));
  tracker.OnGpuFrameRendered(0);
  EXPECT_TRUE(
      std::holds_alternative<DisplayDamageTracker::FullDamage>(run_frame(1, 2, std::span(&d1, 1))));
  tracker.OnGpuFrameRendered(1);
  EXPECT_TRUE(
      std::holds_alternative<DisplayDamageTracker::FullDamage>(run_frame(2, 3, std::span(&d2, 1))));
  tracker.OnGpuFrameRendered(2);
  {
    auto plan = run_frame(0, 4, std::span(&d3, 1));
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(d1, d2, d3));
    tracker.OnGpuFrameRendered(0);
  }

  // Render d4 into RT[1]: RT[1] receives accumulated (d2, d3, d4); RT[2] now holds (d3, d4).
  {
    auto plan = run_frame(1, 5, std::span(&d4, 1));
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(d2, d3, d4));
    tracker.OnGpuFrameRendered(1);
  }

  // Identical static frame requesting `curr_vmo = 2` must `SkipRender` reusing non-zero RT[1].
  {
    auto plan = run_frame(2, 5, {});
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan).reuse_vmo, 1u);
  }

  // Damaged frame (d5) requesting `curr_vmo = 2` must still include RT[2]'s pre-skip (d3, d4) + d5.
  {
    auto plan = run_frame(2, 6, std::span(&d5, 1));
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(d3, d4, d5));
    tracker.OnGpuFrameRendered(2);
  }
}

TEST(DisplayDamageTrackerTest, TopLayerAddAndRemoveOnlyDamagesPopupRect) {
  DisplayDamageTracker tracker;
  const types::RectangleF kBg({.x = 0, .y = 0, .width = 1000, .height = 1000});
  const types::RectangleF kPopup({.x = 200, .y = 300, .width = 80, .height = 120});
  const ResolvedLayer bg = MakeImageLayer(kBg, allocation::GlobalImageId(1), 1, {}, kBg,
                                          types::RotateFlip::kIdentity(), LayerHandle(1, 1));
  const ResolvedLayer popup = MakeImageLayer(kPopup, allocation::GlobalImageId(2), 1, {}, kPopup,
                                             types::RotateFlip::kIdentity(), LayerHandle(1, 2));

  // Initialize single render target (`vmo_count = 1`).
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&bg, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(0);
  }

  // Add popup on top: only popup rect is damaged.
  {
    const std::array<ResolvedLayer, 2> layers = {bg, popup};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = layers,
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 200, .y = 300, .width = 80, .height = 120})));
    tracker.OnGpuFrameRendered(0);
  }

  // Remove popup: only popup rect is damaged.
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&bg, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 200, .y = 300, .width = 80, .height = 120})));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, DifferentLayerIdentityAtSameIndexDamagesFullDest) {
  const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
  const std::array<types::Rectangle, 1> kNoDamageSentinel = {
      types::Rectangle({.x = 0, .y = 0, .width = 0, .height = 0})};

  // 1. Fullscreen Layer A replaced at index 0 by fullscreen Layer B carrying sticky sentinel.
  {
    DisplayDamageTracker tracker;
    const ResolvedLayer layer_a = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull,
                                                 types::RotateFlip::kIdentity(), LayerHandle(1, 1));
    auto p0 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer_a, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(p0));
    tracker.OnGpuFrameRendered(0);

    const ResolvedLayer layer_b =
        MakeImageLayer(kFull, allocation::GlobalImageId(2), 2, kNoDamageSentinel, kFull,
                       types::RotateFlip::kIdentity(), LayerHandle(1, 2));
    auto p1 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer_b, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(p1));
    tracker.OnGpuFrameRendered(0);
  }

  // 2. Fullscreen Layer A replaced at index 0 by fullscreen Layer B carrying a small sub-rect hint.
  {
    DisplayDamageTracker tracker;
    const ResolvedLayer layer_a = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull,
                                                 types::RotateFlip::kIdentity(), LayerHandle(1, 1));
    auto p0 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer_a, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(p0));
    tracker.OnGpuFrameRendered(0);

    const std::array<types::Rectangle, 1> small_hint = {
        types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20})};
    const ResolvedLayer layer_b =
        MakeImageLayer(kFull, allocation::GlobalImageId(2), 2, small_hint, kFull,
                       types::RotateFlip::kIdentity(), LayerHandle(1, 2));
    auto p1 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer_b, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(p1));
    tracker.OnGpuFrameRendered(0);
  }

  // 3. Two same-sized non-fullscreen layers `[A, B]` swap to `[B, A]` with sticky sentinel.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kBox({.x = 100, .y = 100, .width = 200, .height = 200});
    const types::RectangleF kSrc({.x = 0, .y = 0, .width = 200, .height = 200});
    const ResolvedLayer layer_a =
        MakeImageLayer(kBox, allocation::GlobalImageId(1), 1, kNoDamageSentinel, kSrc,
                       types::RotateFlip::kIdentity(), LayerHandle(1, 1));
    const ResolvedLayer layer_b =
        MakeImageLayer(kBox, allocation::GlobalImageId(2), 1, kNoDamageSentinel, kSrc,
                       types::RotateFlip::kIdentity(), LayerHandle(1, 2));
    const std::array<ResolvedLayer, 2> ab = {layer_a, layer_b};
    auto p0 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = ab,
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(p0));
    tracker.OnGpuFrameRendered(0);

    const std::array<ResolvedLayer, 2> ba = {layer_b, layer_a};
    auto p1 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = ba,
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(p1));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(p1).damage_rects,
                ElementsAre(types::Rectangle({.x = 100, .y = 100, .width = 200, .height = 200})));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, NonContiguousContentSerialDamagesFullDest) {
  DisplayDamageTracker tracker;
  const types::RectangleF kDest({.x = 100, .y = 100, .width = 300, .height = 300});
  const types::RectangleF kSrc({.x = 0, .y = 0, .width = 300, .height = 300});
  const types::Rectangle kFullDest({.x = 100, .y = 100, .width = 300, .height = 300});
  const std::array<types::Rectangle, 1> kSubHint = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20})};
  const std::array<types::Rectangle, 1> kSentinel = {
      types::Rectangle({.x = 0, .y = 0, .width = 0, .height = 0})};

  auto run = [&](uint64_t serial, std::span<const types::Rectangle> dmg) {
    const ResolvedLayer layer =
        MakeImageLayer(kDest, allocation::GlobalImageId(1), serial, dmg, kSrc);
    return tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
  };

  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(1, {})));
  tracker.OnGpuFrameRendered(0);

  // 1. `content_serial` jumps `1 -> 3` with sub-rect hint.
  {
    auto plan = run(3, kSubHint);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // 2. `content_serial` jumps `3 -> 5` with sentinel `[{0, 0, 0, 0}]`.
  {
    auto plan = run(5, kSentinel);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // 3. `content_serial` resets `5 -> 0` with sub-rect hint.
  {
    auto plan = run(0, kSubHint);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // Re-establish serial 5, then test reset `5 -> 1` with sub-rect hint.
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(run(5, kSubHint)));
  tracker.OnGpuFrameRendered(0);

  // 4. `content_serial` resets `5 -> 1` with sub-rect hint.
  {
    auto plan = run(1, kSubHint);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, SubEpsilonGeometryMovementEmitsDamage) {
  DisplayDamageTracker tracker;
  const types::RectangleF kSrc({.x = 0, .y = 0, .width = 100, .height = 100});

  auto run_at_x = [&](float x) {
    const ResolvedLayer layer =
        MakeImageLayer(types::RectangleF({.x = x, .y = 100.f, .width = 100.f, .height = 100.f}),
                       allocation::GlobalImageId(1), 1, {}, kSrc);
    return tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
  };

  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run_at_x(100.f)));
  tracker.OnGpuFrameRendered(0);

  // A +0.0005f step (smaller than `SrcToDest`'s 0.001f epsilon) must emit damage, not `SkipRender`.
  {
    auto plan = run_at_x(100.0005f);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 100, .y = 100, .width = 101, .height = 100})));
    tracker.OnGpuFrameRendered(0);
  }

  // Repeated +0.0009f steps must each emit damage instead of drifting silently.
  float x = 100.0005f;
  for (int step = 0; step < 3; ++step) {
    SCOPED_TRACE(step);
    x += 0.0009f;
    auto plan = run_at_x(x);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 100, .y = 100, .width = 101, .height = 100})));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, FullScreenDamageAndOverflowShortCircuitToFullDamage) {
  const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});

  // 1. Full-screen layer updating with empty `hint_damage_rects` short-circuits to `FullDamage`.
  {
    DisplayDamageTracker tracker;
    const ResolvedLayer f0 = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    const ResolvedLayer f1 = MakeImageLayer(kFull, allocation::GlobalImageId(1), 2, {}, kFull);
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(0);
  }

  // 2. Layer updating with 17 distinct small non-overlapping hints short-circuits to `FullDamage`.
  {
    DisplayDamageTracker tracker;
    const ResolvedLayer f0 = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    std::vector<types::Rectangle> seventeen_rects;
    seventeen_rects.reserve(17);
    for (int32_t i = 0; i < 17; ++i) {
      seventeen_rects.push_back(types::Rectangle({.x = i * 20, .y = 0, .width = 10, .height = 10}));
    }
    const ResolvedLayer f1 =
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 2, seventeen_rects, kFull);
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, DeduplicatesInPlaceStyleDamageAndAccumulatedRects) {
  // 1. In-place `multiply_color` change emits 1 rect (not 2 duplicates).
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kDest({.x = 100, .y = 100, .width = 50, .height = 50});
    const types::RectangleF kSrc({.x = 0, .y = 0, .width = 50, .height = 50});
    ResolvedLayer layer = MakeImageLayer(kDest, allocation::GlobalImageId(1), 1, {}, kSrc);

    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    layer.multiply_color = {0.5f, 0.5f, 0.5f, 0.5f};
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 100, .y = 100, .width = 50, .height = 50})));
    tracker.OnGpuFrameRendered(0);
  }

  // 2. Double-buffered repeated updates to the same 9 rects stay under the 16-rect cap.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
    std::vector<types::Rectangle> nine_rects;
    nine_rects.reserve(9);
    for (int32_t i = 0; i < 9; ++i) {
      nine_rects.push_back(types::Rectangle({.x = i * 30, .y = 10, .width = 10, .height = 10}));
    }

    auto run = [&](uint32_t curr_vmo, uint64_t serial, std::span<const types::Rectangle> dmg) {
      const ResolvedLayer layer =
          MakeImageLayer(kFull, allocation::GlobalImageId(1), serial, dmg, kFull);
      return tracker.PrepareGpuFrame({
          .vmo_count = 2,
          .curr_vmo = curr_vmo,
          .display_width = 1000,
          .display_height = 1000,
          .layers = std::span(&layer, 1),
      });
    };

    // Initialize RT[0] and RT[1].
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(0, 1, {})));
    tracker.OnGpuFrameRendered(0);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(1, 2, nine_rects)));
    tracker.OnGpuFrameRendered(1);

    // Three consecutive frames updating the same 9 rects alternate RT[0] and RT[1].
    for (uint64_t step = 0; step < 3; ++step) {
      SCOPED_TRACE(step);
      const uint32_t vmo = static_cast<uint32_t>(step % 2);
      auto plan = run(vmo, 3 + step, nine_rects);
      ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
      EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                  testing::ElementsAreArray(nine_rects));
      tracker.OnGpuFrameRendered(vmo);
    }
  }

  // 3. Single frame with 20 duplicate/contained hints deduplicates before hitting the 16-rect cap.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
    const ResolvedLayer f0 = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    std::vector<types::Rectangle> twenty_rects;
    twenty_rects.reserve(20);
    const types::Rectangle kOuter({.x = 10, .y = 10, .width = 20, .height = 20});
    const types::Rectangle kInner({.x = 15, .y = 15, .width = 5, .height = 5});
    for (int i = 0; i < 10; ++i) {
      twenty_rects.push_back(kOuter);
      twenty_rects.push_back(kInner);
    }
    const ResolvedLayer f1 =
        MakeImageLayer(kFull, allocation::GlobalImageId(1), 2, twenty_rects, kFull);
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kOuter));
    tracker.OnGpuFrameRendered(0);
  }

  // 4. Across frames on a double-buffered swapchain, a later superset evicts smaller pending rects.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
    auto run = [&](uint32_t curr_vmo, uint64_t serial, std::span<const types::Rectangle> dmg) {
      const ResolvedLayer layer =
          MakeImageLayer(kFull, allocation::GlobalImageId(1), serial, dmg, kFull);
      return tracker.PrepareGpuFrame({
          .vmo_count = 2,
          .curr_vmo = curr_vmo,
          .display_width = 1000,
          .display_height = 1000,
          .layers = std::span(&layer, 1),
      });
    };

    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(0, 1, {})));
    tracker.OnGpuFrameRendered(0);
    const std::array<types::Rectangle, 2> kTwoSmall = {
        types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
        types::Rectangle({.x = 50, .y = 50, .width = 20, .height = 20}),
    };
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(1, 2, kTwoSmall)));
    tracker.OnGpuFrameRendered(1);

    const std::array<types::Rectangle, 1> kSuperset = {
        types::Rectangle({.x = 0, .y = 0, .width = 200, .height = 200}),
    };
    auto plan = run(0, 3, kSuperset);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kSuperset[0]));
    tracker.OnGpuFrameRendered(0);
  }

  // 5. Across frames, strict subset is skipped while partially overlapping rect is retained.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
    auto run = [&](uint32_t curr_vmo, uint64_t serial, std::span<const types::Rectangle> dmg) {
      const ResolvedLayer layer =
          MakeImageLayer(kFull, allocation::GlobalImageId(1), serial, dmg, kFull);
      return tracker.PrepareGpuFrame({
          .vmo_count = 2,
          .curr_vmo = curr_vmo,
          .display_width = 1000,
          .display_height = 1000,
          .layers = std::span(&layer, 1),
      });
    };

    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(0, 1, {})));
    tracker.OnGpuFrameRendered(0);
    const std::array<types::Rectangle, 1> kExisting = {
        types::Rectangle({.x = 10, .y = 10, .width = 100, .height = 100}),
    };
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(1, 2, kExisting)));
    tracker.OnGpuFrameRendered(1);

    const std::array<types::Rectangle, 2> kNext = {
        types::Rectangle({.x = 20, .y = 20, .width = 20, .height = 20}),
        types::Rectangle({.x = 80, .y = 80, .width = 50, .height = 50}),
    };
    auto plan = run(0, 3, kNext);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kExisting[0], kNext[1]));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, EmptyHintDamageDamagesFullDest) {
  DisplayDamageTracker tracker;
  const types::RectangleF kDest({.x = 100, .y = 100, .width = 200, .height = 200});
  const types::RectangleF kSrc({.x = 0, .y = 0, .width = 200, .height = 200});

  const ResolvedLayer f0 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 1, {}, kSrc);
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&f0, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  const ResolvedLayer f1 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 2, {}, kSrc);
  auto plan = tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&f1, 1),
  });
  ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
  EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
              ElementsAre(types::Rectangle({.x = 100, .y = 100, .width = 200, .height = 200})));
  tracker.OnGpuFrameRendered(0);
}

TEST(DisplayDamageTrackerTest, ImageIdChangeWithSameSerialDamagesLayer) {
  DisplayDamageTracker tracker;
  const types::RectangleF kDest({.x = 100, .y = 100, .width = 200, .height = 200});
  const types::RectangleF kSrc({.x = 0, .y = 0, .width = 200, .height = 200});

  const ResolvedLayer f0 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 1, {}, kSrc);
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&f0, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  // Rebinding `image_id` with an unchanged `content_serial` must fail safe to full `dest` damage
  // even when carrying a small sub-rect hint or `kNoDamageSentinel` (proving the
  // `content_serial != prev.content_serial + 1` check is not masked by an empty hint).
  const std::array<types::Rectangle, 1> kSubHint = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
  };
  const ResolvedLayer f1 = MakeImageLayer(kDest, allocation::GlobalImageId(2), 1, kSubHint, kSrc);
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 100, .y = 100, .width = 200, .height = 200})));
    tracker.OnGpuFrameRendered(0);
  }

  const std::array<types::Rectangle, 1> kNoDamageSentinel = {types::Rectangle()};
  const ResolvedLayer f2 =
      MakeImageLayer(kDest, allocation::GlobalImageId(3), 1, kNoDamageSentinel, kSrc);
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f2, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 100, .y = 100, .width = 200, .height = 200})));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, VisualStyleAndGeometryChangesDamageOldAndNewDest) {
  DisplayDamageTracker tracker;
  const types::RectangleF kOldDest({.x = 100, .y = 100, .width = 80, .height = 80});
  const types::RectangleF kNewDest({.x = 300, .y = 300, .width = 80, .height = 80});
  const types::RectangleF kSrc({.x = 0, .y = 0, .width = 80, .height = 80});
  const types::Rectangle kOldRect({.x = 100, .y = 100, .width = 80, .height = 80});
  const types::Rectangle kNewRect({.x = 300, .y = 300, .width = 80, .height = 80});

  ResolvedLayer layer = MakeImageLayer(kOldDest, allocation::GlobalImageId(1), 1, {}, kSrc);
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&layer, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  // (a) Moving `dest` emits both old and new rects.
  layer.geometry = SrcToDest(kSrc, kNewDest, types::RotateFlip::kIdentity());
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kOldRect, kNewRect));
    tracker.OnGpuFrameRendered(0);
  }

  // (b) Changing `multiply_color` emits `kNewRect`.
  layer.multiply_color = {0.5f, 0.5f, 0.5f, 0.5f};
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kNewRect));
    tracker.OnGpuFrameRendered(0);
  }

  // (c) Changing `blend_mode` emits `kNewRect`.
  layer.blend_mode = types::BlendMode::kPremultipliedAlpha();
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kNewRect));
    tracker.OnGpuFrameRendered(0);
  }

  // (c2) Changing only `geometry.src` emits `kNewRect`.
  const types::RectangleF kNewSrc({.x = 10, .y = 10, .width = 60, .height = 60});
  layer.geometry = SrcToDest(kNewSrc, kNewDest, types::RotateFlip::kIdentity());
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kNewRect));
    tracker.OnGpuFrameRendered(0);
  }

  // (c3) Changing only `geometry.transform` emits `kNewRect`.
  layer.geometry = SrcToDest(kNewSrc, kNewDest, types::RotateFlip::kReflectX());
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kNewRect));
    tracker.OnGpuFrameRendered(0);
  }

  // (d) Replacing `ImageContent` with `SolidColorContent` at the same index emits `kNewRect`.
  // Match `geometry`, `multiply_color`, `blend_mode`, and default `solid_color` `{0, 0, 0, 0}`
  // so only `is_image` differs.
  ResolvedLayer solid = MakeSolidColorLayer(kNewDest, {0.f, 0.f, 0.f, 0.f}, layer.layer_handle);
  solid.geometry = layer.geometry;
  solid.multiply_color = layer.multiply_color;
  solid.blend_mode = layer.blend_mode;
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&solid, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kNewRect));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, SolidColorLayerDiffing) {
  DisplayDamageTracker tracker;
  const types::RectangleF kDest({.x = 50, .y = 50, .width = 100, .height = 100});
  const ResolvedLayer red = MakeSolidColorLayer(kDest, {1.f, 0.f, 0.f, 1.f});
  const ResolvedLayer blue = MakeSolidColorLayer(kDest, {0.f, 0.f, 1.f, 1.f});

  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&red, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  // Identical color returns `SkipRender`.
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&red, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan).reuse_vmo, 0u);
  }

  // Changed color damages `kDest`.
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&blue, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(types::Rectangle({.x = 50, .y = 50, .width = 100, .height = 100})));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, ResetAndModeChangesForceFullDamage) {
  DisplayDamageTracker tracker;
  const types::RectangleF kBg({.x = 0, .y = 0, .width = 1000, .height = 1000});
  const std::array<types::Rectangle, 1> kSmallDmg = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20})};

  uint64_t serial = 1;
  auto make_layer = [&](bool with_small_damage) {
    if (with_small_damage) {
      ++serial;
      return MakeImageLayer(kBg, allocation::GlobalImageId(1), serial, kSmallDmg, kBg);
    }
    return MakeImageLayer(kBg, allocation::GlobalImageId(1), serial, {}, kBg);
  };

  DisplayDamageTracker::FrameArgs state{
      .vmo_count = 2,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .render_in_protected = false,
      .apply_color_conversion = false,
      .color_conversion_version = 0,
      .has_debug_overlay = false,
  };

  // Verifies that both RT[0] (current) and RT[1] (next frame with a small damage update so it
  // renders rather than skipping) require `FullDamage`.
  auto expect_full_damage_on_both_targets = [&](const char* case_label) {
    SCOPED_TRACE(case_label);
    ResolvedLayer l0 = make_layer(/*with_small_damage=*/false);
    state.curr_vmo = 0;
    state.layers = std::span(&l0, 1);
    EXPECT_TRUE(
        std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame(state)));
    tracker.OnGpuFrameRendered(0);

    ResolvedLayer l1 = make_layer(/*with_small_damage=*/true);
    state.curr_vmo = 1;
    state.layers = std::span(&l1, 1);
    EXPECT_TRUE(
        std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame(state)));
    tracker.OnGpuFrameRendered(1);
  };

  expect_full_damage_on_both_targets("initial_targets");

  // 1. Toggle `apply_color_conversion` (false -> true) with version unchanged at 0.
  state.apply_color_conversion = true;
  expect_full_damage_on_both_targets("apply_color_conversion_on");

  // 2. Bump `color_conversion_version` (0 -> 1) while `apply_color_conversion` is true.
  state.color_conversion_version = 1;
  expect_full_damage_on_both_targets("color_conversion_version_bump");

  // 3. Toggle `apply_color_conversion` back to false, then bump version (1 -> 2) while false:
  //    the version bump alone must return `SkipRender`.
  state.apply_color_conversion = false;
  expect_full_damage_on_both_targets("apply_color_conversion_off");
  {
    state.color_conversion_version = 2;
    ResolvedLayer l0 = make_layer(/*with_small_damage=*/false);
    state.curr_vmo = 0;
    state.layers = std::span(&l0, 1);
    auto plan = tracker.PrepareGpuFrame(state);
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan).reuse_vmo, 1u);
  }

  // 4. `display_width` change.
  state.display_width = 1200;
  expect_full_damage_on_both_targets("display_width_change");

  // 5. `display_height` change.
  state.display_height = 800;
  expect_full_damage_on_both_targets("display_height_change");

  // 6. `render_in_protected` toggle.
  state.render_in_protected = true;
  expect_full_damage_on_both_targets("render_in_protected_on");

  // 7. `has_debug_overlay = true` forces full damage on every target (including steady-state
  //    frames past `vmo_count` while it stays `true`), and transitioning back to `false` also
  //    forces full damage on both targets to clear baked overlay digits.
  state.has_debug_overlay = true;
  expect_full_damage_on_both_targets("debug_overlay_on");
  {
    SCOPED_TRACE("debug_overlay_steady_state_third_frame");
    ResolvedLayer l0 = make_layer(/*with_small_damage=*/false);
    state.curr_vmo = 0;
    state.layers = std::span(&l0, 1);
    EXPECT_TRUE(
        std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame(state)));
    tracker.OnGpuFrameRendered(0);
  }
  state.has_debug_overlay = false;
  expect_full_damage_on_both_targets("debug_overlay_off");

  // 8. `Reset()` (e.g. direct-to-display transition) invalidates both targets.
  tracker.Reset();
  expect_full_damage_on_both_targets("after_reset");
}

TEST(DisplayDamageTrackerTest, PendingDamageCapFallsBackToFullDamage) {
  const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
  std::vector<types::Rectangle> rects;
  rects.reserve(17);
  for (int32_t i = 0; i < 17; ++i) {
    rects.push_back(types::Rectangle({.x = i * 20, .y = 0, .width = 10, .height = 10}));
  }

  // Accumulating exactly 16 distinct non-overlapping pending rects onto RT[0] stays partial.
  {
    DisplayDamageTracker tracker;
    auto run = [&](uint32_t curr_vmo, uint64_t serial, std::span<const types::Rectangle> dmg) {
      const ResolvedLayer layer =
          MakeImageLayer(kFull, allocation::GlobalImageId(1), serial, dmg, kFull);
      return tracker.PrepareGpuFrame({
          .vmo_count = 2,
          .curr_vmo = curr_vmo,
          .display_width = 1000,
          .display_height = 1000,
          .layers = std::span(&layer, 1),
      });
    };

    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(0, 1, {})));
    tracker.OnGpuFrameRendered(0);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(
        run(1, 2, std::span(rects).subspan(0, 8))));
    tracker.OnGpuFrameRendered(1);

    auto plan = run(0, 3, std::span(rects).subspan(8, 8));
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                testing::ElementsAreArray(std::span(rects).subspan(0, 16)));
    tracker.OnGpuFrameRendered(0);
  }

  // Accumulating 17 distinct non-overlapping pending rects onto RT[0] falls back to `FullDamage`.
  {
    DisplayDamageTracker tracker;
    auto run = [&](uint32_t curr_vmo, uint64_t serial, std::span<const types::Rectangle> dmg) {
      const ResolvedLayer layer =
          MakeImageLayer(kFull, allocation::GlobalImageId(1), serial, dmg, kFull);
      return tracker.PrepareGpuFrame({
          .vmo_count = 2,
          .curr_vmo = curr_vmo,
          .display_width = 1000,
          .display_height = 1000,
          .layers = std::span(&layer, 1),
      });
    };

    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(run(0, 1, {})));
    tracker.OnGpuFrameRendered(0);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(
        run(1, 2, std::span(rects).subspan(0, 9))));
    tracker.OnGpuFrameRendered(1);

    auto plan = run(0, 3, std::span(rects).subspan(9, 8));
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, VmoCountChangeResetsTracker) {
  DisplayDamageTracker tracker;
  const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
  const ResolvedLayer layer = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull);

  // Initialize RT[0] and RT[1] with `vmo_count = 2`.
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 2,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&layer, 1),
  })));
  tracker.OnGpuFrameRendered(0);
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 2,
      .curr_vmo = 1,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&layer, 1),
      .allow_skip_render = false,
  })));
  tracker.OnGpuFrameRendered(1);

  // Resizing `vmo_count` from 2 to 3 resets tracker history and returns `FullDamage`.
  auto plan = tracker.PrepareGpuFrame({
      .vmo_count = 3,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&layer, 1),
  });
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
  tracker.OnGpuFrameRendered(0);
}

TEST(DisplayDamageTrackerTest, DoesNotSkipWhenLastGpuTargetHasPendingOrFullDamage) {
  DisplayDamageTracker tracker;
  const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
  const ResolvedLayer layer = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull);
  const types::Rectangle kDirty({.x = 10, .y = 10, .width = 20, .height = 20});

  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 2,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&layer, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  // If `last_gpu_vmo_` has pending damage, an identical frame must not return `SkipRender`.
  DisplayDamageTrackerTestPeer::SetTargetPendingDamage(tracker, 0, {kDirty});
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 2,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kDirty));
    tracker.OnGpuFrameRendered(0);
  }

  // If `last_gpu_vmo_` has `full_damage == true`, an identical frame must not return `SkipRender`.
  DisplayDamageTrackerTestPeer::SetTargetFullDamage(tracker, 0, true);
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 2,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(0);
  }

  // `allow_skip_render = false` also prevents `SkipRender` when `last_gpu_vmo_` is clean.
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 2,
        .curr_vmo = 1,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
        .allow_skip_render = false,
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(1);
  }

  // Targeting an already-initialized clean `RT[0]` with `allow_skip_render = false` and zero
  // damage returns `FullDamage` (never `PartialDamage` with an empty span).
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 2,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&layer, 1),
        .allow_skip_render = false,
    });
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(plan));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, OutOfCropDamageSkipsRender) {
  DisplayDamageTracker tracker;
  const types::RectangleF kSrc({.x = 50, .y = 50, .width = 100, .height = 100});
  const types::RectangleF kDest({.x = 0, .y = 0, .width = 100, .height = 100});

  const ResolvedLayer f0 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 1, {}, kSrc);
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&f0, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  const std::array<types::Rectangle, 1> kOutOfCrop = {
      types::Rectangle({.x = 0, .y = 0, .width = 20, .height = 20}),
  };
  const ResolvedLayer f1 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 2, kOutOfCrop, kSrc);
  auto plan = tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&f1, 1),
  });
  ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan));
  EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan).reuse_vmo, 0u);
}

TEST(DisplayDamageTrackerTest, SkipRenderAdvancesSerialContinuity) {
  const std::array<types::Rectangle, 1> kNoDamageSentinel = {
      types::Rectangle({.x = 0, .y = 0, .width = 0, .height = 0}),
  };

  // 1. Consecutive `content_serial + 1` frames with `[{0, 0, 0, 0}]` both return `SkipRender`.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
    const ResolvedLayer f0 = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kFull);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    for (uint64_t serial : {2u, 3u}) {
      SCOPED_TRACE(serial);
      const ResolvedLayer layer =
          MakeImageLayer(kFull, allocation::GlobalImageId(1), serial, kNoDamageSentinel, kFull);
      auto plan = tracker.PrepareGpuFrame({
          .vmo_count = 1,
          .curr_vmo = 0,
          .display_width = 1000,
          .display_height = 1000,
          .layers = std::span(&layer, 1),
      });
      ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan));
      EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan).reuse_vmo, 0u);
    }
  }

  // 2. Rebind with `[{0, 0, 0, 0}]` sentinel advances `image_id` and `content_serial` in place so
  //    a subsequent `serial + 1` sub-rect update remains `PartialDamage`.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kSub({.x = 0, .y = 0, .width = 200, .height = 200});
    const ResolvedLayer f0 = MakeImageLayer(kSub, allocation::GlobalImageId(1), 1, {}, kSub);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    const ResolvedLayer f1 =
        MakeImageLayer(kSub, allocation::GlobalImageId(2), 2, kNoDamageSentinel, kSub);
    auto plan1 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan1));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan1).reuse_vmo, 0u);

    // Static repeat frame with `(image_id = 2, content_serial = 2)` and empty `hint_damage_rects`
    // must also skip, verifying `PrepareGpuFrame()`'s `SkipRender` path updated `image_id` in
    // place (otherwise `image_id` mismatch would emit full `dest` damage).
    const ResolvedLayer f1_static = MakeImageLayer(kSub, allocation::GlobalImageId(2), 2, {}, kSub);
    auto plan1_static = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1_static, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan1_static));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan1_static).reuse_vmo, 0u);

    const std::array<types::Rectangle, 1> kSubDamage = {
        types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
    };
    const ResolvedLayer f2 =
        MakeImageLayer(kSub, allocation::GlobalImageId(2), 3, kSubDamage, kSub);
    auto plan2 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f2, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan2));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan2).damage_rects,
                ElementsAre(kSubDamage[0]));
    tracker.OnGpuFrameRendered(0);
  }

  // 3. Out-of-crop hint skip preserves serial continuity for a subsequent in-crop partial update.
  {
    DisplayDamageTracker tracker;
    const types::RectangleF kSrc({.x = 50, .y = 50, .width = 100, .height = 100});
    const types::RectangleF kDest({.x = 0, .y = 0, .width = 100, .height = 100});
    const ResolvedLayer f0 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 1, {}, kSrc);
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    const std::array<types::Rectangle, 1> kOutOfCrop = {
        types::Rectangle({.x = 0, .y = 0, .width = 10, .height = 10}),
    };
    const ResolvedLayer f1 =
        MakeImageLayer(kDest, allocation::GlobalImageId(1), 2, kOutOfCrop, kSrc);
    auto plan1 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::SkipRender>(plan1));
    EXPECT_EQ(std::get<DisplayDamageTracker::SkipRender>(plan1).reuse_vmo, 0u);

    const std::array<types::Rectangle, 1> kInCrop = {
        types::Rectangle({.x = 60, .y = 60, .width = 10, .height = 10}),
    };
    const ResolvedLayer f2 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 3, kInCrop, kSrc);
    auto plan2 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f2, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan2));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan2).damage_rects,
                ElementsAre(types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 10})));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, DefaultLayerHandleNeverMatchesAcrossFrames) {
  const types::RectangleF kDest({.x = 100, .y = 100, .width = 200, .height = 200});
  const types::RectangleF kSrc({.x = 0, .y = 0, .width = 200, .height = 200});
  const types::Rectangle kFullDest({.x = 100, .y = 100, .width = 200, .height = 200});
  const std::array<types::Rectangle, 1> kNoDamageSentinel = {types::Rectangle()};

  DisplayDamageTracker tracker;
  const ResolvedLayer f0 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 1, {}, kSrc,
                                          types::RotateFlip::kIdentity(), LayerHandle());
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&f0, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  // Identical image and serial with default `LayerHandle()` (`0:0`) must not match across frames.
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // `serial + 1` with `kNoDamageSentinel` and default `LayerHandle()` also emits full `dest`.
  const ResolvedLayer f1 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 2, kNoDamageSentinel,
                                          kSrc, types::RotateFlip::kIdentity(), LayerHandle());
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // Solid color layer with default `LayerHandle()` also emits full `dest` across frames.
  const ResolvedLayer solid = MakeSolidColorLayer(kDest, {1.f, 0.f, 0.f, 1.f}, LayerHandle());
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&solid, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&solid, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, ImageDimensionChangeWithEmptySrcEmitsFullDestDamage) {
  const types::RectangleF kDest({.x = 100, .y = 100, .width = 200, .height = 200});
  const types::Rectangle kFullDest({.x = 100, .y = 100, .width = 200, .height = 200});
  const std::array<types::Rectangle, 1> kNoDamageSentinel = {types::Rectangle()};
  const std::array<types::Rectangle, 1> kSubHint = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
  };

  auto make_empty_src_layer = [&](allocation::GlobalImageId id, uint32_t width, uint32_t height,
                                  uint64_t serial, std::span<const types::Rectangle> damage) {
    return ResolvedLayer{
        .geometry = SrcToDest(types::RectangleF(), kDest, types::RotateFlip::kIdentity()),
        .multiply_color = {1.f, 1.f, 1.f, 1.f},
        .blend_mode = types::BlendMode::kReplace(),
        .content = ResolvedLayer::ImageContent{
            .image_id = id,
            .width = width,
            .height = height,
            .content_serial = serial,
            .hint_damage_rects = damage,
        },
        .layer_handle = LayerHandle(1, 1),
    };
  };

  DisplayDamageTracker tracker;
  const ResolvedLayer f0 = make_empty_src_layer(allocation::GlobalImageId(1), 100, 100, 1, {});
  EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
      .vmo_count = 1,
      .curr_vmo = 0,
      .display_width = 1000,
      .display_height = 1000,
      .layers = std::span(&f0, 1),
  })));
  tracker.OnGpuFrameRendered(0);

  // Rebinding from 100x100 to 200x200 with empty `geometry.src` and `kNoDamageSentinel` must emit
  // full `dest` damage instead of skipping.
  const ResolvedLayer f1 =
      make_empty_src_layer(allocation::GlobalImageId(2), 200, 200, 2, kNoDamageSentinel);
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // Changing height alone with a small sub-rect hint also emits full `dest` damage.
  const ResolvedLayer f2 =
      make_empty_src_layer(allocation::GlobalImageId(3), 200, 150, 3, kSubHint);
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f2, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // Changing width alone with a small sub-rect hint or `kNoDamageSentinel` also emits full `dest`
  // damage.
  const ResolvedLayer f3 =
      make_empty_src_layer(allocation::GlobalImageId(4), 150, 150, 4, kSubHint);
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f3, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  const ResolvedLayer f4 =
      make_empty_src_layer(allocation::GlobalImageId(5), 120, 150, 5, kNoDamageSentinel);
  {
    auto plan = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f4, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }
}

TEST(DisplayDamageTrackerTest, FailedGpuImportRebindForcesFullDestDamage) {
  auto make_imported_image = [](uint64_t id, bool gpu_failed) {
    auto coll = std::make_shared<ImportedCollection>(allocation::GlobalBufferCollectionId(id));
    ImageImportTestPeer::SetCollectionState(*coll, ImportedCollection::State::kGpuOnly);
    auto img = std::make_shared<ImportedImage>(
        allocation::ImageMetadata{
            .collection_id = allocation::GlobalBufferCollectionId(id),
            .identifier = allocation::GlobalImageId(id),
            .vmo_index = 0,
            .width = 200,
            .height = 200,
        },
        ImageReadinessPolicy::kWaitForImports, nullptr, nullptr);
    ImageImportTestPeer::SetCollection(*img, coll);
    if (gpu_failed) {
      ImageImportTestPeer::SetGpuFailed(*img, ImportImageError::kGpuImportFailed);
    } else {
      ImageImportTestPeer::SetReadyGpuImage(*img, nullptr);
    }
    return std::pair{std::move(coll), std::move(img)};
  };

  auto [coll_ready, img_ready] = make_imported_image(1, /*gpu_failed=*/false);
  auto [coll_failed1, img_failed1] = make_imported_image(2, /*gpu_failed=*/true);
  auto [coll_failed2, img_failed2] = make_imported_image(3, /*gpu_failed=*/true);

  const std::array<types::Rectangle, 1> kSubHint = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
  };
  const std::array<types::Rectangle, 1> kNoDamageSentinel = {types::Rectangle()};

  // Sub-rect layer: rebinding to a `kFailed` image with a sub-rect hint or `[{0, 0, 0, 0}]`
  // forces full `curr.geometry.dest` damage (never partial sub-rect or `SkipRender`).
  {
    const types::RectangleF kDest({.x = 100, .y = 100, .width = 200, .height = 200});
    const types::RectangleF kSrc({.x = 0, .y = 0, .width = 200, .height = 200});
    const types::Rectangle kFullDest({.x = 100, .y = 100, .width = 200, .height = 200});

    DisplayDamageTracker tracker;
    ResolvedLayer f0 = MakeImageLayer(kDest, allocation::GlobalImageId(1), 1, {}, kSrc);
    std::get<ResolvedLayer::ImageContent>(f0.content).image = img_ready.get();
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    ResolvedLayer f1 = MakeImageLayer(kDest, allocation::GlobalImageId(2), 2, kSubHint, kSrc);
    std::get<ResolvedLayer::ImageContent>(f1.content).image = img_failed1.get();
    auto plan1 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan1));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan1).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);

    ResolvedLayer f2 =
        MakeImageLayer(kDest, allocation::GlobalImageId(3), 3, kNoDamageSentinel, kSrc);
    std::get<ResolvedLayer::ImageContent>(f2.content).image = img_failed2.get();
    auto plan2 = tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f2, 1),
    });
    ASSERT_TRUE(std::holds_alternative<DisplayDamageTracker::PartialDamage>(plan2));
    EXPECT_THAT(std::get<DisplayDamageTracker::PartialDamage>(plan2).damage_rects,
                ElementsAre(kFullDest));
    tracker.OnGpuFrameRendered(0);
  }

  // Fullscreen layer: rebinding to a `kFailed` image with a sub-rect hint or `[{0, 0, 0, 0}]`
  // promotes to `FullDamage`.
  {
    const types::RectangleF kFull({.x = 0, .y = 0, .width = 1000, .height = 1000});
    const types::RectangleF kSrc({.x = 0, .y = 0, .width = 200, .height = 200});

    DisplayDamageTracker tracker;
    ResolvedLayer f0 = MakeImageLayer(kFull, allocation::GlobalImageId(1), 1, {}, kSrc);
    std::get<ResolvedLayer::ImageContent>(f0.content).image = img_ready.get();
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f0, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    ResolvedLayer f1 = MakeImageLayer(kFull, allocation::GlobalImageId(2), 2, kSubHint, kSrc);
    std::get<ResolvedLayer::ImageContent>(f1.content).image = img_failed1.get();
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f1, 1),
    })));
    tracker.OnGpuFrameRendered(0);

    ResolvedLayer f2 =
        MakeImageLayer(kFull, allocation::GlobalImageId(3), 3, kNoDamageSentinel, kSrc);
    std::get<ResolvedLayer::ImageContent>(f2.content).image = img_failed2.get();
    EXPECT_TRUE(std::holds_alternative<DisplayDamageTracker::FullDamage>(tracker.PrepareGpuFrame({
        .vmo_count = 1,
        .curr_vmo = 0,
        .display_width = 1000,
        .display_height = 1000,
        .layers = std::span(&f2, 1),
    })));
    tracker.OnGpuFrameRendered(0);
  }

  ImageImportTestPeer::ClearForDestruction(*img_ready);
  ImageImportTestPeer::ClearCollectionForDestruction(*coll_ready);
  ImageImportTestPeer::ClearForDestruction(*img_failed1);
  ImageImportTestPeer::ClearCollectionForDestruction(*coll_failed1);
  ImageImportTestPeer::ClearForDestruction(*img_failed2);
  ImageImportTestPeer::ClearCollectionForDestruction(*coll_failed2);
}

}  // namespace
}  // namespace flatland::test
