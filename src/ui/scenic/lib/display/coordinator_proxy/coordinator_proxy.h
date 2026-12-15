// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Design: DESIGN.md in this directory. A change that contradicts a rule
// there amends the rule in the same CL, with the reason (DESIGN.md#changing).

#ifndef SRC_UI_SCENIC_LIB_DISPLAY_COORDINATOR_PROXY_COORDINATOR_PROXY_H_
#define SRC_UI_SCENIC_LIB_DISPLAY_COORDINATOR_PROXY_COORDINATOR_PROXY_H_

#include <fidl/fuchsia.hardware.display.types/cpp/wire.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/fit/function.h>
#include <lib/inspect/cpp/inspect.h>

#include <array>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <unordered_map>
#include <unordered_set>
#include <vector>

#include "src/lib/fxl/synchronization/thread_annotations.h"
#include "src/ui/scenic/lib/display/coordinator_proxy/internal/check_config_cache.h"
#include "src/ui/scenic/lib/display/coordinator_proxy/internal/display_equivalence.h"
#include "src/ui/scenic/lib/display/coordinator_proxy/internal/layer.h"
#include "src/ui/scenic/lib/display/fidl_id_types.h"
#include "src/ui/scenic/lib/display/fidl_typedefs.h"
#include "src/ui/scenic/lib/display/typedefs.h"

namespace display {

// CoordinatorProxy is a client-side wrapper around the fuchsia.hardware.display.Coordinator FIDL
// service. It optimizes interactions by batching configuration calls and caching CheckConfig
// results.
//
// Key features:
// - Defers layout and display-list `Set*()` FIDL calls until `ValidateDraftLayout()`, and
//   `SetLayerImage()` FIDL calls until `CommitValidatedConfig()` (both reached from
//   `ApplyConfig()`).
// - Diffs the desired state against the last applied state to send only necessary FIDL commands.
// - Caches the results of CheckConfig() to avoid redundant FIDL round-trips for
//   previously-validated configurations.
// - Provides Inspect properties for monitoring API calls and cache behavior.
//
// Thread-safety: This class is thread-unsafe; concurrent access must be externally synchronized,
// except for `channel_handle()`, `SetOnFidlErrorCallback()`, `current_image_count()`, and
// asynchronous `ImportImage()` error replies on `coordinator_`'s dispatcher, which lock
// internally. User `on_complete` callbacks run on `coordinator_`'s dispatcher without holding any
// internal lock, so any `CoordinatorProxy` access from a callback (other than `channel_handle()`,
// `SetOnFidlErrorCallback()`, or `current_image_count()`) must be externally synchronized.
//
// Key limitations:
// - Although the API appears to support multiple displays, the implementation
//   only supports a single display.  The private method CheckDisplayId() is to
//   guarantee that clients do not try to interact with multiple displays.
class CoordinatorProxy {
 public:
  using ResultCallback = fit::callback<void(zx::result<>)>;

  // Configure which checks are enabled within `HeuristicsSayThatCheckConfigWouldFail()`.
  struct CheckConfigHeuristics {
    // Currently, enabling heuristics is all-or-nothing.
    bool enable_heuristics = false;
  };

  explicit CoordinatorProxy(
      fidl::ClientEnd<fuchsia_hardware_display::Coordinator> coordinator,
      async_dispatcher_t* dispatcher,
      CheckConfigHeuristics check_config_heuristics = {.enable_heuristics = false},
      inspect::Node inspect_node = inspect::Node());

  explicit CoordinatorProxy(
      fidl::WireSharedClient<fuchsia_hardware_display::Coordinator> coordinator,
      CheckConfigHeuristics check_config_heuristics = {.enable_heuristics = false},
      inspect::Node inspect_node = inspect::Node());

  ~CoordinatorProxy();

  // Borrowed channel handle captured when constructed from a `fidl::ClientEnd`, or
  // `ZX_HANDLE_INVALID` when constructed from a pre-bound `WireSharedClient` or after the FIDL
  // binding unbinds. The handle may be used only on the thread that pumps `coordinator_`'s
  // dispatcher, and it becomes `ZX_HANDLE_INVALID` once teardown completes, for any unbind
  // reason, including `AsyncTeardown()`. Callers watching the handle (such as
  // `ImageImporterImpl` arming an `async::Wait` on main when pumping a separate reply loop)
  // must cancel any pending wait before each pump of `coordinator_`'s dispatcher and re-check
  // `channel_handle() != ZX_HANDLE_INVALID` before re-arming, because binding teardown closes the
  // handle before `SetOnFidlErrorCallback()` runs (or without invoking it on `AsyncTeardown()`)
  // (DESIGN.md#threads).
  zx_handle_t channel_handle() const;

  // Registers `callback` to run once when the FIDL binding fails: from
  // `on_fidl_error()` on `coordinator_`'s bound dispatcher, or synchronously on
  // the caller's thread if the binding has already failed. User-initiated
  // `AsyncTeardown()` does not run it. At most one callback may be pending:
  // registering a non-null callback while another is pending is fatal, so clear
  // it first with `nullptr`. Clearing (including in `~CoordinatorProxy()`) does
  // not wait for a callback already running on another thread. A proxy built
  // from a pre-bound `WireSharedClient` has no event handler, so a callback
  // registered on it never runs.
  void SetOnFidlErrorCallback(fit::callback<void(fidl::UnbindInfo)> callback);

  // Corresponds to `fuchsia.hardware.display.Coordinator/ImportImage()`.
  // Two-way FIDL call is sent immediately, and the result is awaited synchronously.
  //
  // Errors are either FIDL transport errors (most commonly ZX_ERR_PEER_CLOSED), or the error status
  // returned by the FIDL method, as documented in `coordinator.fidl`.
  zx::result<> ImportImage(Extent2 image_dimensions, uint32_t image_tiling_type,
                           WireBufferCollectionId buffer_collection_id, uint32_t buffer_index,
                           ImageId image_id);

  // Asynchronous overload of `ImportImage()` (DESIGN.md#threads).
  //
  // Records `image_id` when the request is sent and removes it automatically before invoking
  // `on_complete` if the import fails. `SetLayerImage()` must not be called with `image_id` until
  // `on_complete` has reported `ZX_OK`. Callers must not call `ReleaseImage()` while the
  // async import is outstanding or after it fails, and must call `ReleaseImage()` only after
  // `on_complete` reports `ZX_OK`. `coordinator.fidl` allows releasing an image whose import is
  // outstanding, but this proxy's own bookkeeping does not: it checks that a failed import's
  // `image_id` is still recorded, and that `ReleaseImage()` finds `image_id` recorded.
  //
  // `on_complete` runs on `coordinator_`'s bound dispatcher (or synchronously on the calling thread
  // if that dispatcher has already shut down) and receives `zx::ok()`, `ZX_ERR_PEER_CLOSED` on peer
  // close, `ZX_ERR_CANCELED` on local unbind or dispatcher shutdown (which can arrive after this
  // `CoordinatorProxy` has been destroyed), or the method's own error.
  void ImportImage(Extent2 image_dimensions, uint32_t image_tiling_type,
                   WireBufferCollectionId buffer_collection_id, uint32_t buffer_index,
                   ImageId image_id, ResultCallback on_complete);

  // Corresponds to `fuchsia.hardware.display.Coordinator/ReleaseImage()`.
  // One-way FIDL call is sent immediately. Callers must not call `ReleaseImage()` while an
  // asynchronous `ImportImage()` for `image_id` is still pending or after it fails. Releasing an
  // image unbinds it from any layer it is applied or drafted on, so if that layer remains
  // displayed, `SetLayerImage()` must be called before the next commit.
  void ReleaseImage(const ImageId& image_id);

  // Corresponds to `fuchsia.hardware.display.Coordinator/ImportBufferCollection()`.
  // `on_complete` runs on `coordinator_`'s bound dispatcher (or synchronously on the calling thread
  // if that dispatcher has already shut down) and receives `zx::ok()`, `ZX_ERR_PEER_CLOSED` on peer
  // close, `ZX_ERR_CANCELED` on local unbind or dispatcher shutdown (which can arrive after this
  // `CoordinatorProxy` has been destroyed), or the method's own error.
  void ImportBufferCollection(WireBufferCollectionId buffer_collection_id,
                              fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                              ResultCallback on_complete);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetBufferCollectionConstraints()`.
  // `on_complete` runs on `coordinator_`'s bound dispatcher (or synchronously on the calling thread
  // if that dispatcher has already shut down) and receives `zx::ok()`, `ZX_ERR_PEER_CLOSED` on peer
  // close, `ZX_ERR_CANCELED` on local unbind or dispatcher shutdown (which can arrive after this
  // `CoordinatorProxy` has been destroyed), or the method's own error.
  void SetBufferCollectionConstraints(WireBufferCollectionId buffer_collection_id,
                                      WireImageBufferUsage buffer_usage,
                                      ResultCallback on_complete);

  // Corresponds to `fuchsia.hardware.display.Coordinator/ReleaseBufferCollection()`.
  // One-way FIDL call is sent immediately.
  void ReleaseBufferCollection(WireBufferCollectionId buffer_collection_id);

  // Corresponds to `fuchsia.hardware.display.Coordinator/ImportEvent()`.
  // One-way FIDL call is sent immediately.
  //
  // There are two flavors of `ImportEvent()`:
  // - basic: requires the caller to provide both a (consumed) event and an `EventId`
  // - convenient: generates an `EventId` and duplicates the event, then delegates to basic version
  void ImportEvent(zx::event event, const EventId& event_id);
  EventId ImportEvent(const zx::event& event);

  // Corresponds to `fuchsia.hardware.display.Coordinator/ReleaseEvent()`.
  // One-way FIDL call is sent immediately.
  void ReleaseEvent(const EventId& event_id);

  // Corresponds to `fuchsia.hardware.display.Coordinator/CreateLayer()`.
  // Two-way FIDL call is sent immediately, and the result is awaited synchronously.
  //
  // TODO(https://fxbug.dev/430976567): use one-way FIDL call after change to client-managed IDs.
  LayerId CreateLayer();

  // Corresponds to `fuchsia.hardware.display.Coordinator/DestroyLayer()`.
  // One-way FIDL call is sent immediately. `layer_id` must have been created by `CreateLayer()`
  // and must be absent from both the last committed (applied) and the current draft display layer
  // lists (enforced by `FX_CHECK`).
  void DestroyLayer(const LayerId& layer_id);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetDisplayMode()`.
  // No FIDL call is sent immediately; the diff is deferred until `ValidateDraftLayout()` (also
  // reached from `ApplyConfig()`). Must not be called while `has_validated_layout()` is true
  // (calling while validated is a fatal `FX_CHECK` error).
  //
  // `display_id` must not be `kInvalidDisplayId`.  Each invocation must use the same ID; multiple
  // displays are not supported.
  void SetDisplayMode(const DisplayId& display_id, const DisplayMode& mode);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetDisplayColorConversion()`.
  // No FIDL call is sent immediately; the diff is deferred until `ValidateDraftLayout()` (also
  // reached from `ApplyConfig()`). Must not be called while `has_validated_layout()` is true
  // (calling while validated is a fatal `FX_CHECK` error).
  //
  // `display_id` must not be `kInvalidDisplayId`.  Each invocation must use the same ID; multiple
  // displays are not supported.
  void SetDisplayColorConversion(const DisplayId& display_id,
                                 const std::array<float, 3>& preoffsets,
                                 const std::array<float, 9>& coefficients,
                                 const std::array<float, 3>& postoffsets);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetDisplayLayers()`.
  // No FIDL call is sent immediately; the diff is deferred until `ValidateDraftLayout()` (also
  // reached from `ApplyConfig()`). Must not be called while `has_validated_layout()` is true
  // (calling while validated is a fatal `FX_CHECK` error).
  //
  // `display_id` must not be `kInvalidDisplayId`.  Each invocation must use the same ID; multiple
  // displays are not supported.
  //
  // `layer_ids` must have at most the hardware layer limit elements. Violating this
  // precondition will cause the Display Coordinator to close the FIDL channel.
  void SetDisplayLayers(const DisplayId& display_id, const std::span<const LayerId>& layer_ids);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetLayerPrimaryConfig()`.
  // No FIDL call is sent immediately; the diff is deferred until `ValidateDraftLayout()` (also
  // reached from `ApplyConfig()`). Must not be called while `has_validated_layout()` is true
  // (calling while validated is a fatal `FX_CHECK` error).
  // As `coordinator.fidl` specifies, this resets the layer's position and alpha to their defaults
  // and clears its bound image, so callers that need a non-default position or alpha must call
  // `SetLayerPrimaryPosition()` or `SetLayerPrimaryAlpha()`, and `SetLayerImage()` must be called
  // before the next commit.
  void SetLayerPrimaryConfig(const LayerId& layer_id, const Extent2& image_dimensions,
                             uint32_t image_tiling_type);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetLayerPrimaryPosition()`.
  // No FIDL call is sent immediately; the diff is deferred until `ValidateDraftLayout()` (also
  // reached from `ApplyConfig()`). Must not be called while `has_validated_layout()` is true
  // (calling while validated is a fatal `FX_CHECK` error).
  void SetLayerPrimaryPosition(const LayerId& layer_id, const RotateFlip& transform,
                               const Rectangle& image_source, const Rectangle& display_destination);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetLayerPrimaryAlpha()`.
  // No FIDL call is sent immediately; the diff is deferred until `ValidateDraftLayout()` (also
  // reached from `ApplyConfig()`). Must not be called while `has_validated_layout()` is true
  // (calling while validated is a fatal `FX_CHECK` error).
  void SetLayerPrimaryAlpha(const LayerId& layer_id, const BlendMode& blend_mode,
                            float alpha_value);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetLayerImage2()`.
  // No FIDL call is sent immediately; the diff is deferred until `CommitValidatedConfig()` (also
  // reached from `ApplyConfig()`). `image_id` must not be `kInvalidImageId` (enforced by a fatal
  // `FX_CHECK`) and must name an image whose `ImportImage()` has already succeeded (synchronous
  // overload returned `zx::ok()`, or async `on_complete` reported `ZX_OK`).
  void SetLayerImage(const LayerId& layer_id, const ImageId& image_id,
                     const EventId& wait_event_id);

  // Corresponds to `fuchsia.hardware.display.Coordinator/SetLayerColorConfig()`.
  // No FIDL call is sent immediately; the diff is deferred until `ValidateDraftLayout()` (also
  // reached from `ApplyConfig()`). Must not be called while `has_validated_layout()` is true
  // (calling while validated is a fatal `FX_CHECK` error).
  void SetLayerColorConfig(const LayerId& layer_id, const WireColor& color,
                           const Rectangle& display_destination);

  // Corresponds to `fuchsia.hardware.display.Coordinator/NotifyExpectedPresent`.
  // One-way FIDL call is sent immediately without modifying draft/applied configuration state
  // or `CheckConfig()` equivalence caching.
  void NotifyExpectedPresent(const DisplayId& display_id, zx::time_monotonic expected_present_time,
                             zx::duration frame_interval);

  // Validates the draft layout without requiring or sending layer images (DESIGN.md#frame), so
  // callers can check whether direct-to-display is viable before waiting for display image imports.
  // Repeating `ValidateDraftLayout()` while already validated is a safe no-op. A cached
  // `CheckConfig()` result for the draft's equivalence class is used without a FIDL round trip,
  // even when layout diffs are sent. On failure, discards any layout diffs sent to the coordinator,
  // resets draft state, and returns `ZX_ERR_BAD_STATE`.
  // On success, until the frame is finished with `CommitValidatedConfig()` or
  // `DiscardValidatedLayout()`, calling deferred layout and display-list setters
  // (`SetDisplayMode()`, `SetDisplayColorConversion()`, `SetDisplayLayers()`,
  // `SetLayerPrimaryConfig()`, `SetLayerPrimaryPosition()`, `SetLayerPrimaryAlpha()`,
  // `SetLayerColorConfig()`) is a fatal `FX_CHECK` error; resource calls (`ImportImage()`,
  // `ImportBufferCollection()`, `SetBufferCollectionConstraints()`, `ReleaseBufferCollection()`,
  // `ImportEvent()`, `ReleaseEvent()`, `CreateLayer()`), `NotifyExpectedPresent()`, destroying an
  // undisplayed layer (`DestroyLayer()`, where the layer must be absent from both the committed
  // and the draft display lists, so a layer just removed from the draft list cannot be destroyed
  // until after `CommitValidatedConfig()`), and `SetLayerImage()` (with
  // `image_id != kInvalidImageId` naming an image whose `ImportImage()` has already succeeded) are
  // allowed, and calling `ReleaseImage()` on an image bound to a displayed layer must be followed
  // by a replacement `SetLayerImage()` for that layer before `CommitValidatedConfig()`.
  zx::result<> ValidateDraftLayout();

  // Discards layout diffs sent by a successful `ValidateDraftLayout()` and resets draft state when
  // a frame falls back after layout validation (for example, when a display image import fails).
  // Safe to call in any state: if no layout is validated, this is a no-op.
  void DiscardValidatedLayout();

  // Sends layer image diffs and commits a layout previously validated by `ValidateDraftLayout()`
  // without calling `CheckConfig()` again (calling when not validated is a fatal `FX_CHECK` error).
  // Every displayed image layer must have a valid image set via `SetLayerImage()` when this is
  // called (enforced by `FX_CHECK`).
  void CommitValidatedConfig(const WireConfigStamp& config_stamp);

  // Validates the draft layout and commits it with `config_stamp`. Equivalent to
  // `ValidateDraftLayout()` followed by `CommitValidatedConfig()`. Every displayed image layer
  // must have a valid image set via `SetLayerImage()` when this is called (enforced by `FX_CHECK`).
  //
  // Errors:
  // - `ZX_ERR_BAD_STATE` when `CheckConfig()` fails (or heuristics/cache say it would fail).
  zx::result<> ApplyConfig(const WireConfigStamp& config_stamp);

  // Currently only used for testing, but OK to use for other purposes. (remove this comment before
  // using outside of tests)
  uint64_t api_calls_received() const { return api_calls_received_; }
  uint64_t api_calls_sent() const { return api_calls_sent_; }
  uint64_t apply_config_calls_received() const { return apply_config_calls_received_; }
  uint64_t apply_config_calls_sent() const { return apply_config_calls_sent_; }
  uint64_t check_config_calls_skipped() const { return check_config_calls_skipped_; }
  uint64_t check_config_calls_sent() const { return check_config_calls_sent_; }
  uint64_t import_image_calls_sent() const { return import_image_calls_sent_; }
  // Returns current count of imported images. Includes asynchronous imports that have been sent and
  // have not yet failed.
  uint64_t current_image_count() const;

  // Used for testing and precondition documentation.
  bool has_validated_layout() const { return has_validated_layout_; }

  // TODO(https://fxbug.dev/447416966): Fix call sites to remove the need for this escape hatch, at
  // least in production; maybe some test-only use cases will remain.
  fidl::WireSharedClient<fuchsia_hardware_display::Coordinator>& raw() { return coordinator_; }

  bool is_valid() const { return coordinator_.is_valid(); }

 private:
  // Shared via `std::shared_ptr` (and guarded by `mutex`) with asynchronous reply callbacks on
  // `coordinator_`'s dispatcher that can run on another thread and after `CoordinatorProxy` is
  // destroyed.
  struct SharedState {
    std::mutex mutex;
    zx_handle_t handle FXL_GUARDED_BY(mutex) = ZX_HANDLE_INVALID;
    std::optional<fidl::UnbindInfo> unbind_info FXL_GUARDED_BY(mutex);
    fit::callback<void(fidl::UnbindInfo)> on_fidl_error FXL_GUARDED_BY(mutex);
    // Pending async imports and completed imports share one set on purpose: callers must not call
    // `ReleaseImage()` until `on_complete` reports `ZX_OK`, and a violation is caught in the async
    // `ImportImage()` error reply.
    std::unordered_set<ImageId> images FXL_GUARDED_BY(mutex);
    inspect::UintProperty inspect_current_image_count FXL_GUARDED_BY(mutex);

    void UpdateCurrentImageCountLocked() FXL_EXCLUSIVE_LOCKS_REQUIRED(mutex) {
      inspect_current_image_count.Set(images.size());
    }
  };
  class EventHandler;

  CoordinatorProxy(std::pair<fidl::WireSharedClient<fuchsia_hardware_display::Coordinator>,
                             std::shared_ptr<SharedState>>
                       bound,
                   CheckConfigHeuristics check_config_heuristics, inspect::Node inspect_node);
  CoordinatorProxy(fidl::WireSharedClient<fuchsia_hardware_display::Coordinator> coordinator,
                   std::shared_ptr<SharedState> shared_state,
                   CheckConfigHeuristics check_config_heuristics, inspect::Node inspect_node);

  // Returns layer after checking that it exists.
  internal::Layer& GetLayer(const LayerId& layer_id);

  // Enforces that only one unique `DisplayId` is ever allowed to be used by a `CoordinatorProxy`
  // instance.  It does this by caching the first `DisplayId` that is seen, and checking all
  // subsequent ones against it.
  void CheckDisplayId(const DisplayId& display_id);

  // Resets the draft state to be identical to the currently-applied state, for the display-wide
  // state and for the layers in the draft display list.  Other layers keep their draft state,
  // because their diffs were not sent.
  void ResetDraftState();

  // Replaces the applied state with the draft state, for the display-wide state and for the layers
  // in the display list.  Other layers keep their draft state, because their diffs were not sent.
  void AcceptDraftState();

  // Sends display-wide and displayed-layer layout diffs (`SetLayerPrimaryConfig()`,
  // `SetLayerPrimaryPosition()`, `SetLayerPrimaryAlpha()`, `SetLayerColorConfig()`,
  // `SetDisplayLayers()`, `SetDisplayMode()`, `SetDisplayColorConversion()`) to the coordinator.
  // Layer diffs are sent only for layers in `draft_display_layers_`, because the coordinator
  // commits draft changes only for displayed layers.
  void SendLayoutDiffsToCoordinator();

  // Sends `SetLayerImage2()` diffs for displayed image layers after `ValidateDraftLayout()` has
  // succeeded.
  void SendImageDiffsToCoordinator();

  // Computes a `DisplayEquivalence` that is used by `ValidateDraftLayout()` as the key for
  // finding/caching the result of `FidlCheckConfig()` calls.
  //
  // This is the only method allowed to mutate `temp_display_equivalence_`.
  void UpdateDisplayEquivalence();

  // One-way call to Coordinator FIDL service.
  void FidlApplyConfig(const WireConfigStamp& config_stamp);

  // One-way call to Coordinator FIDL service.
  void FidlDiscardConfig();

  // Calls `fuchsia.hardware.display.Coordinator/CheckConfig()`.
  // Two-way FIDL call is sent immediately, and the result is awaited synchronously.
  //
  // Assumes that `SendLayoutDiffsToCoordinator()` has been sent, so that the local draft layout
  // matches the FIDL server draft layout.
  WireConfigResult FidlCheckConfig();

  // Caches the result of a CheckConfig call.
  void CacheCheckConfigResult(bool success);

  // Used by `ValidateDraftLayout()` to detect invalid configurations, without invoking
  // `CheckConfig()`.
  //
  // The equivalence classes defined by `DisplayEquivalence` and `LayerEquivalence` are based on
  // guarantees made by the `Coordinator` FIDL protocol.  These equivalence classes MAY NOT make use
  // of additional knowledge that is not guaranteed by the FIDL API (as intended/understood by the
  // display team).
  //
  // For example, at the time of writing, all existing driver implementations require full-screen
  // layers.  A heuristic based on this fact allows us to avoid thrashing the cache with
  // almost-identical configs that we cannot put in the same equivalence class.
  //
  // See the implementation for the specific checks that are used.
  bool HeuristicsSayThatCheckConfigWouldFail();

  // Each of these increments a count variable and the corresponding Inspect property.
  void IncrementApiCallsReceived() { inspect_api_calls_received_.Set(++api_calls_received_); }
  void IncrementApiCallsSent(uint64_t count = 1) {
    api_calls_sent_ += count;
    inspect_api_calls_sent_.Set(api_calls_sent_);
  }
  void IncrementApplyConfigCallsReceived() {
    inspect_apply_config_calls_received_.Set(++apply_config_calls_received_);
  }
  void IncrementApplyConfigCallsSent() {
    inspect_apply_config_calls_sent_.Set(++apply_config_calls_sent_);
  }
  void IncrementCheckConfigCallSkipped() {
    inspect_check_config_calls_skipped_.Set(++check_config_calls_skipped_);
  }
  void IncrementCheckConfigCallsSent() {
    inspect_check_config_calls_sent_.Set(++check_config_calls_sent_);
  }
  void IncrementImportImageCallsSent() {
    inspect_import_image_count_.Set(++import_image_calls_sent_);
  }
  void IncrementImportEventCallsSent() {
    inspect_import_event_count_.Set(++import_event_calls_sent_);
  }

  // Updates the Inspect property reflecting the current event count.
  void UpdateCurrentEventCount() { inspect_current_event_count_.Set(events_.size()); }

  // Only one display is supported.  The first `DisplayId` that is seen must be the one that is used
  // forever after; this should be asserted by using `CheckDisplayId()`.
  DisplayId display_id_ = kInvalidDisplayId;

  std::shared_ptr<SharedState> shared_state_;
  fidl::WireSharedClient<fuchsia_hardware_display::Coordinator> coordinator_;

  std::unordered_map<LayerId, internal::Layer> layers_;
  std::unordered_set<EventId> events_;

  std::vector<LayerId> applied_display_layers_;
  std::vector<LayerId> draft_display_layers_;

  DisplayMode applied_display_mode_;
  DisplayMode draft_display_mode_;

  // Default color conversion values match those in the display coordinator.
  // See `display::ColorConversion::kIdentity` in
  // `//src/graphics/display/lib/api-types/cpp/color-conversion.h`
  std::array<float, 3> applied_color_conversion_preoffsets_ = {0.f, 0.f, 0.f};
  std::array<float, 9> applied_color_conversion_coefficients_ = {1.0f, 0.0f, 0.0f, 0.0f, 1.0f,
                                                                 0.0f, 0.0f, 0.0f, 1.0f};
  std::array<float, 3> applied_color_conversion_postoffsets_ = {0.f, 0.f, 0.f};
  std::array<float, 3> draft_color_conversion_preoffsets_ = {0.f, 0.f, 0.f};
  std::array<float, 9> draft_color_conversion_coefficients_ = {1.0f, 0.0f, 0.0f, 0.0f, 1.0f,
                                                               0.0f, 0.0f, 0.0f, 1.0f};
  std::array<float, 3> draft_color_conversion_postoffsets_ = {0.f, 0.f, 0.f};

  // This `DisplayEquivalence` is used as a temporary variable within `ValidateDraftLayout()` to
  // hold a representation of the current draft configuration *relevant for `CheckConfig()`
  // equivalency*. This "spec" is a subset of the total display state, containing only the fields
  // that affect the hardware's ability to display the configuration.
  //
  // It is stored as a member variable to avoid repeated heap allocations for its internal vectors,
  // thereby optimizing performance.
  //
  // It is declared const to prevent accidental modifications in other methods.  However, it is
  // mutated *only* within `UpdateDisplayEquivalence()`, which uses a const_cast for this specific
  // purpose.
  const internal::DisplayEquivalence temp_display_equivalence_ = {};

  // The ID to be assigned to the next layer created by `CreateLayer()`.
  LayerId next_layer_id_ = LayerId(1);

  // Cached `CheckConfig()` results.  If there is no entry in the map, then it means that the
  // config has not been seen before, and a FIDL `CheckConfig()` call is necessary.  Otherwise
  // the stored boolean indicates whether a FIDL `CheckConfig()` call would succeed or fail
  // (true indicates success, and false indicates failure).
  internal::CheckConfigCache check_config_cache_;

  // Specifies which heuristics should be enabled in `HeuristicsSayThatCheckConfigWouldFail()`.
  const CheckConfigHeuristics check_config_heuristics_;

  // True after `ValidateDraftLayout()` succeeds and until `CommitValidatedConfig()` or
  // `DiscardValidatedLayout()` finishes the frame. Layout mutations are disallowed while set
  // because layout diffs have already been sent to the coordinator.
  bool has_validated_layout_ = false;

  // Track the number of state-setting methods called on `CoordinatorProxy`, and the number of
  // corresponding FIDL methods sent to the `fuchsia.hardware.display/Coordinator` service.
  // Layout validation (`ValidateDraftLayout()`) and config commits (`CommitValidatedConfig()`) are
  // tracked separately.
  uint64_t api_calls_received_ = 0;
  uint64_t api_calls_sent_ = 0;
  uint64_t apply_config_calls_received_ = 0;
  uint64_t apply_config_calls_sent_ = 0;
  // Track the number of `CheckConfig()` calls made to the FIDL service, and the number of calls
  // that are skipped because a cached result was found.
  uint64_t check_config_calls_skipped_ = 0;
  uint64_t check_config_calls_sent_ = 0;
  // Track the number of images and events that were imported (the total number, not current count).
  uint64_t import_image_calls_sent_ = 0;
  uint64_t import_event_calls_sent_ = 0;

  // Inspect properties reflect the counts above.
  inspect::Node inspect_node_;
  inspect::UintProperty inspect_api_calls_received_;
  inspect::UintProperty inspect_api_calls_sent_;
  inspect::UintProperty inspect_apply_config_calls_received_;
  inspect::UintProperty inspect_apply_config_calls_sent_;
  inspect::UintProperty inspect_check_config_calls_skipped_;
  inspect::UintProperty inspect_check_config_calls_sent_;
  inspect::UintProperty inspect_check_config_cache_size_;
  inspect::UintProperty inspect_import_image_count_;
  inspect::UintProperty inspect_import_event_count_;
  inspect::UintProperty inspect_current_event_count_;
#ifndef NDEBUG
  inspect::LazyNode inspect_config_cache_dump_;
#endif
};

}  // namespace display

#endif  // SRC_UI_SCENIC_LIB_DISPLAY_COORDINATOR_PROXY_COORDINATOR_PROXY_H_
