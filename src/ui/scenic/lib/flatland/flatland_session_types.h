// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_FLATLAND_SESSION_TYPES_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_FLATLAND_SESSION_TYPES_H_

#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/fit/result.h>
#include <lib/zx/counter.h>
#include <lib/zx/event.h>
#include <lib/zx/handle.h>
#include <zircon/status.h>

#include <variant>
#include <vector>

#include "src/ui/scenic/lib/flatland/flatland_types.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"
#include "src/ui/scenic/lib/flatland/uber_struct.h"
#include "src/ui/scenic/lib/types/id_type.h"
#include "src/ui/scenic/lib/types/rectangle.h"

namespace flatland {

namespace internal {
using ContentIdTraits =
    types::DefaultIdTypeTraitsForNaturalFidl<uint64_t, fuchsia_ui_composition::ContentId>;
using TransformIdTraits =
    types::DefaultIdTypeTraitsForNaturalFidl<uint64_t, fuchsia_ui_composition::TransformId>;
using LayerIdTraits =
    types::DefaultIdTypeTraitsForNaturalFidl<uint64_t, fuchsia_ui_composition::LayerId>;
using LayerStackIdTraits =
    types::DefaultIdTypeTraitsForNaturalFidl<uint64_t, fuchsia_ui_composition::LayerStackId>;
using ImageIdTraits =
    types::DefaultIdTypeTraitsForNaturalFidl<uint64_t, fuchsia_ui_composition::ImageId>;
using ViewportIdTraits =
    types::DefaultIdTypeTraitsForNaturalFidl<uint64_t, fuchsia_ui_composition::ViewportId>;
}  // namespace internal

using ContentId = types::IdType<::flatland::internal::ContentIdTraits>;
using TransformId = types::IdType<::flatland::internal::TransformIdTraits>;
using LayerId = types::IdType<::flatland::internal::LayerIdTraits>;
using LayerStackId = types::IdType<::flatland::internal::LayerStackIdTraits>;
using ImageId = types::IdType<::flatland::internal::ImageIdTraits>;
using ViewportId = types::IdType<::flatland::internal::ViewportIdTraits>;

constexpr ContentId kInvalidContentId = ContentId(0);
constexpr TransformId kInvalidTransformId = TransformId(0);
constexpr LayerId kInvalidLayerId = LayerId(0);
constexpr LayerStackId kInvalidLayerStackId = LayerStackId(0);
constexpr ImageId kInvalidImageId = ImageId(0);
constexpr ViewportId kInvalidViewportId = ViewportId(0);

// Session-side shape of fuchsia.ui.composition.WaitFence: a fence Scenic waits on.
class WaitFence {
 public:
  WaitFence() = default;
  ~WaitFence() = default;
  WaitFence(WaitFence&&) noexcept = default;
  WaitFence& operator=(WaitFence&&) noexcept = default;
  WaitFence(const WaitFence&) = delete;
  WaitFence& operator=(const WaitFence&) = delete;

  // Validates `fence`'s object type and rights (ZX_INFO_HANDLE_BASIC) and takes ownership of the
  // handle.  Errors:
  //   ZX_ERR_BAD_HANDLE     `fence` carries an invalid handle
  //   ZX_ERR_WRONG_TYPE     `basic` is not an EVENT or EVENTPAIR, or `timestamp` not a COUNTER
  //   ZX_ERR_ACCESS_DENIED  a required right is missing: ZX_RIGHT_WAIT
  [[nodiscard]] static fit::result<zx_status_t, WaitFence> From(
      fuchsia_ui_composition::wire::WaitFence fence);

  bool is_valid() const;

  zx::handle TakeHandle();

 private:
  std::variant<std::monostate, zx::event, zx::counter> fence_;
};

// Session-side shape of fuchsia.ui.composition.SignalFence: a fence Scenic signals,
// writing the timestamp into it first if it is a counter.
class SignalFence {
 public:
  SignalFence() = default;
  ~SignalFence() = default;
  SignalFence(SignalFence&&) noexcept = default;
  SignalFence& operator=(SignalFence&&) noexcept = default;
  SignalFence(const SignalFence&) = delete;
  SignalFence& operator=(const SignalFence&) = delete;

  // As WaitFence::From(). The required rights differ per arm, matching what
  // signaling does (`utils::SignalCounterFences()`: `write()`, then `signal()`):
  //   `basic` (EVENT):        ZX_RIGHT_SIGNAL
  //   `timestamp` (COUNTER):  ZX_RIGHT_WRITE | ZX_RIGHT_SIGNAL
  [[nodiscard]] static fit::result<zx_status_t, SignalFence> From(
      fuchsia_ui_composition::wire::SignalFence fence);

  bool is_valid() const;

  // Appends the fence to the classic release leg (`PresentArgs.release_fences` /
  // `release_counters`), leaving this invalid.
  void MoveInto(std::vector<zx::event>& events, std::vector<zx::counter>& counters);

 private:
  std::variant<std::monostate, zx::event, zx::counter> fence_;
};

// The session-side state of a single Flatland2 layer.
//
// Unlike the snapshot type (`UberStructLayer`), which carries only the active composition
// mode's properties, a `LayerObject` holds the properties of every mode simultaneously,
// plus a `mode` discriminant saying which of them is in effect.  This is deliberate:
// layer properties are sticky.  Switching a layer from image mode to solid-color mode and
// back loses nothing; `image_mode` keeps its values while `solid_color_mode` is in
// effect, and vice versa.  The shape mirrors the Flatland2 FIDL API (a single
// `LayerProperties` table holding the union of every mode's fields) and the Composer3
// HAL's `LayerCommand`, whose property bag likewise persists across composition-type
// changes.
//
// Which fields are in effect is determined by `mode` alone:
//   - `common` is always in effect.
//   - `image_mode` is in effect only when `mode == kImage`.
//   - `solid_color_mode` is in effect only when `mode == kSolidColor`.
//   - a `kInvisible` layer has no content: it keeps its place in any layer stack that
//     references it, but contributes nothing to the frame.  (This is a property of the
//     layer itself; a layer in any mode can also contribute nothing via a zero-sized
//     `common.display_rect` or zero opacity.)
//
// At `Present()`, `common` and the active mode's properties are copied into an
// `UberStructLayer`; inactive-mode properties and session-lifetime state (`ref_count`)
// stay behind.
struct LayerObject {
  enum class Mode : uint8_t { kInvisible, kImage, kSolidColor };

  UberStructLayer::CommonProperties common;
  // `image_mode.hint_damage_rects` holds the committed damage rectangles corresponding to
  // `image_mode.content_serial` (distinct from `LayerObject::hint_damage_rects` below).
  UberStructLayer::ImageModeProperties image_mode;
  UberStructLayer::SolidColorModeProperties solid_color_mode;
  Mode mode = Mode::kInvisible;

  // When true, `image_mode.sample_rect` automatically tracks the bound image's
  // full dimensions. Cleared when a custom non-zero `sample_rect` is set.
  bool sample_rect_is_full_image = true;

  // Client's stored sticky FIDL `LayerProperties.hint_damage_rects` value (including any
  // unpresented sentinel), kept separate from `image_mode.hint_damage_rects` so a no-damage
  // sentinel without `SetLayerImage()` (or damage set with no bound image) does not overwrite the
  // committed damage rectangles for `image_mode.content_serial` across `Present()` cycles,
  // preserving them if an earlier `Present()` is squashed.
  std::vector<types::Rectangle> hint_damage_rects;
  // Stored `LayerProperties.hint_visible_rects` optimization hint.
  std::vector<types::Rectangle> hint_visible_rects;

  // Per-`Present()` tracking so `SetLayerImage()` applies the layer's sticky `hint_damage_rects`
  // regardless of call order within the same `Present()` cycle, untouched static layers keep
  // their `content_serial`, and committing an unbound state after a presented image advances
  // `content_serial` once to break `prev + 1` contiguity across squashed presents.
  bool image_set_this_present = false;
  bool damage_set_this_present = false;
  bool image_unbound_this_present = false;

  // Set by `SetLayerImage()`. Moved into the `fence_queue_` wait set by the
  // first `Present()` that publishes this layer in `Mode::kImage`, or dropped
  // un-waited if the binding is replaced first (`SetLayerImage()`, `ResetLayer()`,
  // `ResetLayerImage()`, `UnbindLayerImage()`). Valid only while an image is bound.
  WaitFence pending_acquire_fence;

  // The current binding's release fence.  No `Present()` consumes it (unlike
  // `pending_acquire`): it stays with the binding for its entire displayed
  // lifetime (possibly forever).  On supersession it joins the *next*
  // `Present()`'s release fences and rides the classic leg from there.
  SignalFence binding_release_fence;

  // The number of references to this layer: one for the client's LayerId binding
  // (Flatland2 sessions; the facade holds none) and one per layer-stack membership.
  // Maintained manually by the few ref/unref sites (`CreateLayer()`,
  // `CreateLayerStackData()`, `ReleaseLayerObject()`, stack teardown); the layer is
  // destroyed when it reaches zero.
  int32_t ref_count = 0;
};

// A GPU/display image imported through `ImageImporter`, as a session-owned
// resource. Keyed in `Flatland::image_objects_` by its never-reused
// `GlobalImageId`.
struct ImageObject {
  std::shared_ptr<ImportedImage> image;
  // Number of live LayerObjects whose image_mode binds this image, plus one
  // while a Flatland2 client ImageId refers to it (client ids arrive with
  // CreateImage2; the Flatland1 facade holds none, so its images have exactly
  // one ref, the layer binding).  Born at zero; every increment has a visible
  // owner with a matching decrement in ReleaseImageObject(), which destroys
  // the object when the count reaches zero.
  uint32_t ref_count = 0;
};

struct LayerStackData {
  std::pmr::vector<LayerHandle> layers;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_FLATLAND_SESSION_TYPES_H_
