// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Design: DESIGN.md in this directory. A change that contradicts a rule
// there amends the rule in the same CL, with the reason (DESIGN.md#changing).

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_UNDISPLAYED_FRAME_DEFERRAL_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_UNDISPLAYED_FRAME_DEFERRAL_H_

#include <lib/async/cpp/task.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/zx/time.h>

#include <optional>

#include "src/ui/scenic/lib/display/fidl_typedefs.h"

namespace flatland::internal {

// Defers idle-window display `ImportImage()` calls from when a frame's display
// config is committed until `OnDisplayConfigLatched()` reports it displayed.
// The display coordinator runs engine imports, render-fence waits, and config
// latch delivery on one dispatcher, so an import in that window can delay a
// GPU-composited frame's `SubmitConfig()` or the `OnDisplayConfigLatched()`
// that signals clients' release fences (DESIGN.md#dispatcher). Main thread
// only.
class UndisplayedFrameDeferral {
 public:
  // `main_dispatcher` must be non-null.
  UndisplayedFrameDeferral(async_dispatcher_t* main_dispatcher, fit::closure on_deadline);

  // Cancels any pending timeout and starts (or replaces) the deferral for `stamp`
  // until `deadline`. If `stamp` is `kInvalidConfigStampValue`, clears any active
  // deferral without starting a new one.
  void OnFrameCommitted(display::WireConfigStamp stamp, zx::time_monotonic deadline);

  // Ends the deferral if `displayed` is valid and >= the deferred stamp.
  // Returns true if an active deferral was ended (DESIGN.md#dispatcher).
  bool OnStampDisplayed(display::WireConfigStamp displayed);

  // Ends any active deferral at once because the frame was skipped.
  void OnFrameSkipped();

  // Returns whether a deferral is active. Lazily ends it if `now >= deadline`
  // so a dark display cannot defer calls forever.
  bool IsDeferred(zx::time_monotonic now);

  // Arms the fallback timeout task if a deferral is active, no timeout is already
  // pending, and `deadline > 0`. Armed lazily when `RunDispatcher()` actually
  // defers a queued display import rather than eagerly on every commit, avoiding
  // per-frame `async::Task` post/cancel overhead in steady scenes.
  void ArmTimeout();

  // Ends any active deferral and cancels any pending timeout (used on
  // non-deferring commits and during `StopOnMain()`).
  void Clear();

 private:
  void OnDeadlineReached();

  async_dispatcher_t* main_dispatcher_ = nullptr;
  fit::closure on_deadline_;
  std::optional<display::WireConfigStamp> stamp_;
  zx::time_monotonic deadline_{0};
  async::TaskClosure timeout_task_;
};

}  // namespace flatland::internal

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_UNDISPLAYED_FRAME_DEFERRAL_H_
