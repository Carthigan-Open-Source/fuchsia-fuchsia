// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Design: DESIGN.md in this directory. A change that contradicts a rule
// there amends the rule in the same CL, with the reason (DESIGN.md#changing).

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_IMAGE_IMPORTER_IMPL_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_IMAGE_IMPORTER_IMPL_H_

#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/async/cpp/wait.h>
#include <lib/fit/function.h>
#include <lib/fit/result.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/zx/event.h>
#include <lib/zx/time.h>

#include <array>
#include <atomic>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <utility>
#include <vector>

#include "src/lib/fxl/synchronization/thread_annotations.h"
#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/display/coordinator_proxy/coordinator_proxy.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/image_import/engine_image_importer.h"
#include "src/ui/scenic/lib/flatland/image_import/image_importer.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_collection.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"
#include "src/ui/scenic/lib/flatland/image_import/oplock_participant.h"
#include "src/ui/scenic/lib/flatland/image_import/undisplayed_frame_deferral.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"
#include "src/ui/scenic/lib/scheduling/median_duration_predictor.h"

namespace flatland {

// Scheduling and policy choices on `ImageImporterImpl::Config`
// (DESIGN.md#config).
enum class ImportKinds : uint8_t {
  // Favor the import kind (display or GPU) predicted for the next frame and
  // avoid running display and GPU imports concurrently.
  kPredictedKindFirst,
  // Allow display and GPU imports to run concurrently.
  kConcurrent,
};

enum class OffScreenOrder : uint8_t {
  // Prioritize off-screen images that were shown most recently.
  kMostRecentFirst,
  // Prioritize off-screen images that were shown least recently.
  kLeastRecentFirst,
};

enum class NeverShownImports : uint8_t {
  // Import never-presented images whenever import capacity is free, without
  // waiting for `idle_after`.
  kWhenFree,
  // Import never-presented images once Scenic has been idle for `idle_after`.
  kWhenIdle,
  // Do not run background imports until a `Present()` names the image.
  kNever,
};

// Asynchronous, prioritized Flatland client image importer, implementing both
// the session interface (`ImageImporter`) and the frame interface
// (`EngineImageImporter`). Only `App` holds the concrete type
// (DESIGN.md#ownership).
class alignas(kCacheLineBytes) ImageImporterImpl final
    : public ImageImporter,
      public EngineImageImporter,
      public allocation::BufferCollectionImporter,
      public std::enable_shared_from_this<ImageImporterImpl> {
 public:
  // Defaults match the policy keys listed in
  // `src/ui/scenic/bin/meta/config.shard.cml` (DESIGN.md#config).
  // LINT.IfChange(config)
  struct Config {
    bool enable_direct_to_display = true;
    ImportKinds import_kinds = ImportKinds::kPredictedKindFirst;
    OffScreenOrder off_screen_order = OffScreenOrder::kMostRecentFirst;
    NeverShownImports never_shown_imports = NeverShownImports::kWhenIdle;
    zx::duration idle_after = zx::msec(100);  // Must be non-negative.
    uint32_t display_import_cap = 1;          // Must be at least 1.
    // Number of GPU worker threads. Workers run only GPU imports; display
    // `ImportImage()` calls are always made from main and completed on the
    // reply loop. `0` runs GPU imports on main in its idle window
    // (DESIGN.md#dispatcher).
    uint8_t worker_pool_size = 1;
    bool display_reply_thread = false;
  };
  // LINT.ThenChange(/src/ui/scenic/bin/meta/config.shard.cml:image_import_policy)

  // Main-thread callback returning the frame scheduler's next wakeup time, or
  // `std::nullopt` when idle.
  using NextWakeupFn = fit::function<std::optional<zx::time>()>;

  // Factory method guaranteeing `std::shared_ptr` ownership.
  // Main thread only. The `image_import_policy` keys that set `config` fields,
  // with their values and defaults, are listed in
  // `src/ui/scenic/bin/meta/config.shard.cml`. Requires:
  // - `main_dispatcher` is non-null, `renderer` is non-null;
  // - `config.display_import_cap >= 1`, `config.idle_after >= zx::duration{0}`;
  // - `coordinator` is non-null when `config.enable_direct_to_display` is true, and whenever
  //   non-null is bound to `reply_loop.dispatcher()`;
  // - when `config.display_reply_thread` is false and `coordinator` is non-null, `coordinator`
  //   was built from a `fidl::ClientEnd` (not a pre-bound `WireSharedClient`);
  // - `main_dispatcher` and `reply_loop` outlive all frame calls and `StopOnMain()`,
  //   `reply_loop.dispatcher() != main_dispatcher`, and `reply_loop` is passed with no thread
  //   started (`New()` starts its `"scenic.display-reply"` thread when
  //   `config.display_reply_thread` is true, and pumps it on `main_dispatcher` when
  //   `config.display_reply_thread` is false);
  // - `next_wakeup` is non-null, runs on main, and returns `std::nullopt` when idle;
  //   the importer reads it only from its own posted main-loop tasks;
  // - `inspect_node`'s backing `inspect::Inspector` invokes lazy callbacks on
  //   `main_dispatcher` (the `live_state` callback reads main-thread-only `frame_metrics_`);
  // - `raw_policy` is recorded verbatim to Inspect; `config` is authoritative.
  static std::shared_ptr<ImageImporterImpl> New(
      Config config, async_dispatcher_t* main_dispatcher,
      std::shared_ptr<display::CoordinatorProxy> coordinator, async::Loop& reply_loop,
      std::shared_ptr<Renderer> renderer, NextWakeupFn next_wakeup, inspect::Node inspect_node,
      std::string_view raw_policy);

  // Safe from any thread after `StopOnMain()`. `FX_CHECK`s that `StopOnMain()` ran before
  // destruction.
  ~ImageImporterImpl() override;

  ImageImporterImpl(const ImageImporterImpl&) = delete;
  ImageImporterImpl& operator=(const ImageImporterImpl&) = delete;

  // Main thread only (`FX_CHECK`s `utils::IsOnMainThread()`). Requires
  // `reply_loop` to still be running. Joins workers, drains in-flight display
  // imports, cleans up every live image, and tears down every collection so
  // nothing left alive touches the Vulkan device (DESIGN.md#cleanup-on-main).
  void StopOnMain();

  // `ImageImporter`:
  std::shared_ptr<ImportedImage> ImportImage(
      const allocation::ImageMetadata& metadata, ImageReadinessPolicy policy,
      const std::shared_ptr<utils::DispatcherHolder>& reply_dispatcher,
      FailureCallback on_failure) override;
  void ReleaseImage(const std::shared_ptr<ImportedImage>& image) override;
  zx::event SignalWhenReady(std::span<ImportedImage* const> images) override;

  // `allocation::BufferCollectionImporter` (main thread only, `kClientImage`
  // collections; registered with `allocation::Allocator`). The returned promise
  // completes asynchronously; `sysmem_allocator` must remain alive and bound
  // until the promise settles or is canceled, `ReleaseBufferCollection()` is
  // called, or `StopOnMain()` returns.
  fpromise::promise<> ImportBufferCollection(
      allocation::GlobalBufferCollectionId collection_id,
      fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
      allocation::BufferCollectionUsage usage) override;
  void ReleaseBufferCollection(allocation::GlobalBufferCollectionId collection_id,
                               allocation::BufferCollectionUsage usage) override;

  // `EngineImageImporter`:
  bool SupportsDirectToDisplay() const override { return config_.enable_direct_to_display; }
  void BeginFrame() override;
  FrameOutcome CheckDisplayStates(std::span<ImportedImage* const> images) const override;
  FrameOutcome PrepareForDirectToDisplay(std::span<ImportedImage* const> images) override;
  void PrepareForGpuComposition(std::span<ImportedImage* const> images) override;
  void OnFrameCommitted(const FrameReport& report) override;
  void OnDisplayConfigLatched(display::WireConfigStamp stamp) override;

  // Main thread only, invoked after every rendered or skipped frame. Ends
  // `undisplayed_frame_deferral_` on a skipped frame and calls
  // `ScheduleDispatcher()` when eligible jobs are queued (DESIGN.md#dispatcher).
  void OnCpuWorkDone();

 private:
  friend class ImageImporterImplTestPeer;

  // Private so every instance is owned by a `std::shared_ptr` (via `New()`), which
  // `weak_from_this()` in posted tasks and reply callbacks requires.
  ImageImporterImpl(Config config, async_dispatcher_t* main_dispatcher,
                    std::shared_ptr<display::CoordinatorProxy> coordinator, async::Loop& reply_loop,
                    std::shared_ptr<Renderer> renderer, NextWakeupFn next_wakeup,
                    inspect::Node inspect_node, std::string_view raw_policy);

  enum class JobKind : uint8_t { kDisplay, kGpu };

  enum class JobClass : uint8_t {
    kNamedByPresent = 1,
    kUsed = 2,
    kNeverNamed = 3,
  };

  struct JobPriority {
    JobClass cls = JobClass::kNeverNamed;
    bool optimistic = false;
    uint64_t frame_num = 0;
    uint64_t image_id = 0;
  };

  // Argument to `EnqueueLocked()`; not stored. `image`'s collection has
  // finished allocating, so it always gets a GPU job.
  struct ImageToEnqueue {
    std::shared_ptr<ImportedImage> image;
    // Whether sysmem kept the display branch of `image`'s collection
    // (`kDisplayCapable`), so `image` also gets a display job. The display
    // import can still fail (DESIGN.md#gpu-readable).
    bool display_capable = false;
  };

  struct WaitItem {
    ImportedImage* image = nullptr;
    bool sent_by_frame = false;
  };

  struct PendingRegistration {
    // Phase-1 async sysmem `Sync()` state (cleared or consumed in `OnSysmemSyncCompleteOnMain()`):
    // - `sync_token` holds `child0` (later `display_token`) when `enable_direct_to_display` is
    //   true, and the root `token` when false (leaving `parent_token` and `display_check_token`
    //   empty).
    // - `sysmem_allocator` is a non-owning pointer used only in `OnSysmemSyncCompleteOnMain()`.
    fidl::WireClient<fuchsia_sysmem2::BufferCollectionToken> sync_token;
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> parent_token;
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> gpu_token;
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> display_check_token;
    fidl::WireClient<fuchsia_sysmem2::Allocator>* sysmem_allocator = nullptr;

    // Phase-2 coordinator collection import and constraint setup state:
    std::unique_ptr<ImportedCollection::GpuCollection> gpu_collection;
    fidl::Client<fuchsia_sysmem2::BufferCollection> allocation_participant;
    fidl::Client<fuchsia_sysmem2::BufferCollection> display_participant;
    bool coordinator_import_in_flight = false;
    bool coordinator_imported_collection = false;

    // Shared across both phases:
    bool released_by_allocator = false;
    fpromise::completer<> completer;
  };

  struct ChannelWatchState {
    std::atomic<bool> channel_closed{false};
    async::Wait readable_wait;
  };

  struct ValidationFailure {
    ImportImageError error;
    std::optional<ImageConstraintViolation> violation;
  };

  void OnSysmemSyncCompleteOnMain(allocation::GlobalBufferCollectionId collection_id,
                                  zx_status_t sync_status);

  void FinishCoordinatorCollectionImportOnMain(allocation::GlobalBufferCollectionId collection_id,
                                               display::WireBufferCollectionId wire_collection_id,
                                               zx::result<> import_res);

  // Atomically updates `image.word_` with a compare-and-swap loop; safe from any
  // thread and takes no locks (DESIGN.md#one-word).
  //
  // `mutate` receives a copy of the current word and either edits it and returns
  // true to store it, or returns false to leave `word_` unchanged. It is re-run
  // on a fresh copy whenever another thread changes `word_` first, so it must
  // decide from its argument alone and have no side effects beyond values it
  // fully overwrites on every call.
  //
  // Returns `{old, new}` if the store happened, or `std::nullopt` if `mutate`
  // returned false. The thread that gets a value back owns any side effect of
  // the transition (DESIGN.md#owner-acts). The store has release ordering, so
  // fields written before it (such as `gpu_image_` or `gpu_error_`) are visible
  // to any thread that later reads `word_` with acquire ordering.
  static std::optional<std::pair<ImportWord, ImportWord>> Transition(
      ImportedImage& image, fit::function<bool(ImportWord&)> mutate);

  void AbandonRegistration(allocation::GlobalBufferCollectionId collection_id,
                           PendingRegistration& pending);
  void FinishCollectionRegistrationOnMain(allocation::GlobalBufferCollectionId collection_id,
                                          bool coordinator_succeeded);
  void StartCollectionAllocationWaits(const std::shared_ptr<ImportedCollection>& collection);
  void MaybeFinishCollectionAllocation(const std::shared_ptr<ImportedCollection>& collection);

  // Checks `image`'s `vmo_index` and size against `collection`, which has
  // finished allocating. Reads only collection fields fixed before the
  // collection leaves `kRegistered` and performs pure non-logging arithmetic,
  // so it is safe to call while holding `collections_mutex_`. Returns
  // `std::nullopt` if valid, or the `ImportImageError` (and any sysmem
  // `ImageConstraintViolation` for the caller to log outside any mutex).
  static std::optional<ValidationFailure> ValidateImageForCollection(
      const ImportedImage& image, const ImportedCollection& collection);
  // Marks `image` as allocated once its collection has finished allocating, and
  // moves its import states from `kNotStarted` to `kQueued`: GPU always, and
  // display only if `display_capable` (otherwise display becomes
  // `kUnsupported`). The caller must still push the image onto the queues with
  // `EnqueueLocked()`. Returns false, changing nothing, if `image` is already
  // released (DESIGN.md#gpu-readable).
  static bool MarkImageAllocated(ImportedImage& image, bool display_capable);
  static void PostFailureCallback(FailureCallback on_failure,
                                  const std::shared_ptr<utils::DispatcherHolder>& reply_dispatcher,
                                  allocation::GlobalImageId id, ImportImageError code);
  void FailImage(ImportedImage& image, ImportImageError code);
  // Pushes `images` and returns `RefreshGpuCanStartLocked()`.
  bool EnqueueLocked(std::span<ImageToEnqueue> images) FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Re-evaluates whether the best queued GPU job may start now, returns that
  // answer, and stores the negation in `gpu_jobs_deferred_`. Call after anything that can
  // change GPU job eligibility without enqueuing (a present stamping images,
  // display imports draining, or the importer going idle).
  bool RefreshGpuCanStartLocked() FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Starts whatever runs GPU jobs: notifies `gpu_workers_`, or schedules
  // `RunDispatcher()` on main when `worker_pool_size == 0`. Call without
  // `queue_mutex_` held, after `RefreshGpuCanStartLocked()` returns true.
  void WakeGpuRunner();

  void SendDisplayImport(std::shared_ptr<ImportedImage> image);
  void OnDisplayImportComplete(std::shared_ptr<ImportedImage> image, zx::time sent_at,
                               zx::result<> result);
  void OnReplyChannelReadable(async_dispatcher_t* dispatcher, async::Wait* wait, zx_status_t status,
                              const zx_packet_signal_t* signal);
  // Main thread only (`!config_.display_reply_thread`). Re-arms `readable_wait`
  // on `main_dispatcher_` if the coordinator channel is still open; otherwise
  // marks `watch_state_->channel_closed`.
  void RearmReplyChannelWait();

  JobKind PredictedNextKind() const;
  JobKind PredictedNextKind(bool gpu_only_image_presented) const;
  bool NeverShownEligibleLocked() const FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  JobPriority ComputeJobPriority(const ImportedImage& image, JobKind kind, uint64_t frames_composed,
                                 JobKind predicted_kind) const;
  bool IsJobBetter(const JobPriority& a, const JobPriority& b, uint64_t frames_composed) const;
  std::shared_ptr<ImportedImage> PopQueueAtLocked(JobKind kind, size_t index)
      FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Worker threads only. Pops the best eligible GPU job and counts it in
  // `gpu_jobs_running_`, or returns null if no GPU job is eligible.
  std::shared_ptr<ImportedImage> PopBestGpuJobForWorkerLocked()
      FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Whether `image` is still waiting in `kind`'s queue: not released, and not yet
  // claimed by another thread (still `kQueued` for `kind`). Queue readers skip
  // stale entries; callers erase them via `EraseStaleQueueEntriesLocked()` or
  // `PruneStaleQueueEntriesLocked()`.
  static bool IsQueuedJob(JobKind kind, const ImportedImage& image);
  size_t EraseStaleQueueEntriesLocked() FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  void PruneStaleQueueEntriesLocked() FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  size_t QueuedJobCountLocked(JobKind kind) const FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Scans `kind`'s queue linearly for the best eligible job.
  std::optional<std::pair<size_t, JobPriority>> FindBestEligibleJobLocked(JobKind kind) const
      FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Checks whether `kind` has an eligible job allowed to start next under
  // `config_.import_kinds` and returns its index in `kind`'s queue, or
  // `std::nullopt` if none may start. Checks O(1) mutual-exclusion guards
  // before scanning either queue.
  std::optional<size_t> FindStartableJobLocked(JobKind kind) const
      FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  bool CanStartKindNextLocked(JobKind kind) const FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  bool HasQueuedStampZeroJobLocked() const FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Lock-free check for whether any queued job is currently eligible to run
  // (accounting for `never_shown_imports` and `idle_`). Pass `seq_cst` when
  // forming a Dekker store-load barrier after writing a flag that gates
  // eligibility; `acquire` suffices elsewhere.
  bool HasEligibleQueuedJobs(std::memory_order order) const;
  // Emits the `ImageImporter::Queues` trace counter lazily (no queue scan when
  // `"gfx"` tracing is disabled).
  void EmitQueueTraceCounterLocked() const FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);
  // Synchronizes `queued_jobs_` and `named_queued_jobs_` (with `seq_cst`
  // ordering for Dekker barriers with `idle_` and `gpu_only_image_presented_`)
  // and emits the `ImageImporter::Queues` trace counter. Call after mutating
  // either queue or stamping already-queued images.
  void SyncQueueCountsAndTraceLocked() FXL_EXCLUSIVE_LOCKS_REQUIRED(queue_mutex_);

  // Safe from any thread. Posts one `RunDispatcher()` task to main unless one is
  // already pending, no queued job is currently eligible, or `StopOnMain()` has
  // begun; callers use this instead of calling `RunDispatcher()`
  // (DESIGN.md#dispatcher).
  void ScheduleDispatcher();

  // Main thread only. No-ops unless `NeverShownImports::kWhenIdle`; armed
  // lazily from `OnFrameCommitted()` so a 120 Hz frame does not cancel and
  // repost `idle_timer_task_` on every commit.
  void ArmIdleTimer();
  void OnIdleTimer(zx::time_monotonic now);

  // Main thread only, and runs only as the task `ScheduleDispatcher()` posts,
  // never directly: `next_wakeup_()` is accurate only between main-loop tasks,
  // and presents posted meanwhile must run first (DESIGN.md#dispatcher). Starts
  // eligible display imports that fit before the wakeup, wakes GPU workers, or
  // with `worker_pool_size == 0` runs at most one GPU import inline and posts
  // itself again if more work is eligible. A job deferred only because it does
  // not fit before the wakeup is retried when that wakeup passes.
  void RunDispatcher();
  // Main thread only. Destroys an unsampled `GpuImage` off main: queues it on
  // `reaper_queue_`, which `gpu_workers_` drain when no GPU job is eligible
  // (the reaper currently aliases the GPU workers). Destroys it inline when
  // there are no workers or `StopOnMain()` has begun (DESIGN.md#cleanup-on-main).
  void ReapGpuImage(std::unique_ptr<ImportedImage::GpuImage> gpu_image);
  // Body of each `gpu_workers_` thread: waits on `gpu_queue_nonempty_`, then
  // pops and runs GPU jobs from `gpu_queue_` until none is eligible, and
  // destroys `reaper_queue_` entries when no GPU job is eligible. Never touches
  // `display_queue_`.
  void GpuWorkerLoop(uint32_t worker_index);
  // Attempts a non-blocking lock on `image.gpu_run_mutex_`, transitions GPU
  // `kQueued -> kImporting`, and runs `ExecuteGpuImport()`. Returns true if
  // this call claimed and executed the GPU import.
  bool TryClaimAndExecuteGpuImport(ImportedImage& image);
  // `gpu_lock` must hold `image.gpu_run_mutex_` on entry and is unlocked before return.
  void ExecuteGpuImport(ImportedImage& image, std::unique_lock<std::mutex>& gpu_lock);
  // If `image` now satisfies readiness (including after `kReleased` in
  // `CleanUp()`), drains `image.pending_` under `pending_signal_mutex_`, then
  // outside `pending_signal_mutex_` (DESIGN.md#lock-order,
  // DESIGN.md#no-blocking-under-locks):
  // - records Inspect histograms
  // - signals completed waiters
  // - updates GPU scheduling if `gpu_only_image_presented_` newly transitioned to true
  void ResolvePendingEntries(ImportedImage& image);
  void OnGpuOnlyImagePresented();
  void PostCleanUp(allocation::GlobalImageId id);
  void CleanUpById(allocation::GlobalImageId id);
  static uint64_t SafeCollectionBufferBytes(const ImportedCollection* collection);
  void CleanUp(const std::shared_ptr<ImportedImage>& image);
  void TearDown(ImportedCollection& collection);
  void InitInspect(std::string_view raw_policy);

  // Leaf gate guarding off-main `async::PostTask()` onto `main_dispatcher_`;
  // `StopOnMain()` nulls `dispatcher` under `mutex` so late callbacks or
  // session threads never touch a destroyed main loop (DESIGN.md#lock-order).
  struct MainDispatcherGate {
    explicit MainDispatcherGate(async_dispatcher_t* d) : dispatcher(d) {}

    bool Post(fit::closure task) {
      std::scoped_lock lock(mutex);
      if (dispatcher == nullptr) {
        return false;
      }
      return async::PostTask(dispatcher, std::move(task)) == ZX_OK;
    }

    std::mutex mutex;
    async_dispatcher_t* dispatcher FXL_GUARDED_BY(mutex);
  };

  // Plain-memory exponential histogram matching `inspect::ExponentialUintHistogram`
  // (`floor = 0`, `initial_step = 50 us`, `step_multiplier = 2`, `buckets = 16`).
  // Main-thread-only so 120 Hz `OnFrameCommitted()` updates take zero Inspect locks
  // and touch no VMO memory; materialized into an Inspect VMO only when snapshots are
  // read via `CreateLazyValues()` (DESIGN.md#metrics).
  class LocalFrameWaitHistogram {
   public:
    static constexpr uint64_t kFloorUs = 0;
    static constexpr uint64_t kInitialStepUs = 50;
    static constexpr uint64_t kStepMultiplier = 2;
    static constexpr size_t kBuckets = 16;
    // `kBuckets` finite buckets (`[0, 50)`, `[50, 100)`, ..., `[819200, 1638400)`)
    // plus overflow (`[1638400, +inf)`); `kFloorUs == 0` with `uint64_t` has no
    // underflow slot.
    static constexpr size_t kTotalSlots = kBuckets + 1;

    void Insert(uint64_t value_us);
    void RecordInto(inspect::Inspector& inspector, std::string_view name) const;

   private:
    std::array<uint64_t, kTotalSlots> slots_{};
  };

  // Main-thread-only per-frame counters and wait histograms published atomically in
  // `inspect_live_metrics_` instead of acquiring Inspect's global mutex via
  // `Node::AtomicUpdate()` on every 120 Hz frame.
  struct FrameMetrics {
    uint64_t frames_direct = 0;
    uint64_t frames_gpu_forced = 0;
    uint64_t frames_fallback_too_many_layers = 0;
    uint64_t frames_fallback_config_rejected = 0;
    uint64_t frames_fallback_gpu_only_image = 0;
    uint64_t frames_fallback_display_import_failed = 0;
    uint64_t frames_skipped = 0;
    uint64_t predictions_correct = 0;
    uint64_t predictions_wrong = 0;
    uint64_t predictions_from_present_hint = 0;
    uint64_t predictions_from_present_hint_correct = 0;
    LocalFrameWaitHistogram frame_blocked_total_us;
    LocalFrameWaitHistogram frame_blocked_display_sent_us;
    LocalFrameWaitHistogram frame_blocked_display_in_flight_us;
    LocalFrameWaitHistogram frame_blocked_gpu_us;
  };

  // Group 0: immutable configuration and main-thread-only state
  // (DESIGN.md#lock-order).
  const Config config_;
  async_dispatcher_t* const main_dispatcher_;
  internal::UndisplayedFrameDeferral undisplayed_frame_deferral_;

  // Set at construction and cleared in `StopOnMain()` after workers join and
  // teardown completes (`renderer_` is read lock-free by GPU workers while they
  // run; `coordinator_` and `next_wakeup_` are main-thread-only).
  std::shared_ptr<display::CoordinatorProxy> coordinator_;
  std::shared_ptr<Renderer> renderer_;
  NextWakeupFn next_wakeup_;

  async::Loop& reply_loop_;
  const std::shared_ptr<ChannelWatchState> watch_state_;
  std::optional<zx::time> pending_channel_readable_timestamp_;
  zx::time_monotonic last_frame_time_{0};
  bool frame_composed_since_last_cpu_done_ = false;
  bool stopped_ = false;
  zx::duration current_frame_display_sent_wait_{0};
  zx::duration current_frame_display_inflight_wait_{0};
  zx::duration current_frame_gpu_wait_{0};
  // Whether the last `ImageImporter::FrameBlockedUs` trace counter sample was nonzero, so
  // `OnDisplayConfigLatched()` zeroes it (DESIGN.md#metrics).
  bool frame_blocked_counter_nonzero_ = false;
  std::unordered_map<allocation::GlobalBufferCollectionId, std::unique_ptr<PendingRegistration>>
      pending_registrations_;
  // Main-thread-only revocation token for sysmem constraints oplocks, reset in `StopOnMain()`.
  // `ImageImporterImpl` opts in the nodes it binds or releases (`token`, `group_client_end`,
  // `empty_child`, `display_check_token`), while downstream owners opt in `gpu_token`
  // (`VkRenderer`) and `child0` (display coordinator/driver). Callers that attach a speculative
  // oplock to a Flatland token must still register allocated collections with Flatland (e.g., via
  // post-allocation `BufferCollection.AttachToken`).
  OplockParticipant oplock_participant_;
  std::vector<WaitItem> waiters_scratch_;
  async::TaskClosure wakeup_retry_task_;
  async::TaskClosure idle_timer_task_;
  FrameMetrics frame_metrics_;
  uint64_t reply_channel_readable_calls_for_test_ = 0;
  std::function<void()> stop_drain_entered_hook_for_test_;

  // Group 1: cross-thread lock-free atomics (DESIGN.md#lock-order).
  // Raw entry count (`display_queue_.size() + gpu_queue_.size()`), intentionally
  // including stale entries so queue pruning still runs while vectors retain
  // `shared_ptr`s. Stored with `seq_cst` to form Dekker store-load barriers with
  // `idle_` (in `OnIdleTimer()` / `ImportImage()`) and
  // `gpu_only_image_presented_` (in `SignalWhenReady()` / `PredictedNextKind()`).
  alignas(kCacheLineBytes) std::atomic<uint32_t> queued_jobs_{0};
  // Number of queued jobs across `display_queue_` and `gpu_queue_` whose
  // `frame_stamp_` is non-zero (Class 1 or Class 2). Updated with `seq_cst` in
  // `SyncQueueCountsAndTraceLocked()` so active frames stay lock-free when only
  // unpresented (`frame_stamp == 0`) images sit queued under `kWhenIdle` or
  // `kNever`.
  std::atomic<uint32_t> named_queued_jobs_{0};
  // Incremented on `SendDisplayImport()` and decremented at entry of `OnDisplayImportComplete()`
  // for cap and kind-switching checks.
  std::atomic<uint32_t> display_imports_in_flight_{0};
  // Incremented on `SendDisplayImport()` and decremented at exit of `OnDisplayImportComplete()`
  // so `StopOnMain()` drains the entire callback (in `display_reply_thread` mode, the paired
  // `display_import_done_.notify_all()` also wakes `PrepareForDirectToDisplay()`).
  std::atomic<uint32_t> display_imports_outstanding_{0};
  std::atomic<uint64_t> frames_composed_{0};
  std::atomic<FrameOutcome> last_outcome_{FrameOutcome::kDirect};
  // True if a present since the last committed frame named a GPU-only image and
  // finished waiting for its imports. Reset on main in `OnFrameCommitted()`.
  // Synchronized with `queued_jobs_` and `named_queued_jobs_` via `seq_cst`
  // store-load ordering on ARM64.
  std::atomic<bool> gpu_only_image_presented_{false};
  std::atomic<bool> dispatch_posted_{false};
  // `collections_mutex_` fences `ImportImage()`'s registry insertion and `queue_mutex_` fences the
  // `gpu_queue_nonempty_.wait()` predicate before `notify_all()`.
  std::atomic<bool> stopping_{false};
  // True once `config_.idle_after` has elapsed since the last composed frame
  // (observed via `idle_timer_task_`) until the next `OnFrameCommitted()`.
  // Maintained only for `NeverShownImports::kWhenIdle`, where it lets
  // never-named (Class 3) imports run (DESIGN.md#priority).
  // Tracks frames, not imports. Written only on main; synchronized with
  // `queued_jobs_` via `seq_cst` store-load ordering on ARM64.
  std::atomic<bool> idle_{false};

  // Group 2: collection and live-image registries. Acquired before
  // `queue_mutex_` and `pending_signal_mutex_`, never after them; critical
  // sections never block on FIDL or events (DESIGN.md#lock-order,
  // DESIGN.md#no-blocking-under-locks).
  alignas(kCacheLineBytes) std::mutex collections_mutex_;
  std::unordered_map<allocation::GlobalBufferCollectionId, std::shared_ptr<ImportedCollection>>
      collections_ FXL_GUARDED_BY(collections_mutex_);
  // Holds `shared_ptr` until main-thread `CleanUp()` erases the entry so
  // `~ImportedImage()` never runs on a session thread before main clears
  // `gpu_image_` and `pending_` (DESIGN.md#cleanup-on-main).
  std::unordered_map<allocation::GlobalImageId, std::shared_ptr<ImportedImage>> live_images_by_id_
      FXL_GUARDED_BY(collections_mutex_);

  // Group 3: unordered job queues, worker state, and duration predictors.
  // Acquired after `collections_mutex_` and before `pending_signal_mutex_`,
  // never in reverse; critical sections never block and scan `O(queued jobs)`
  // on push and pop (DESIGN.md#lock-order, DESIGN.md#no-blocking-under-locks).
  alignas(kCacheLineBytes) std::mutex queue_mutex_;
  std::vector<std::shared_ptr<ImportedImage>> display_queue_ FXL_GUARDED_BY(queue_mutex_);
  std::vector<std::shared_ptr<ImportedImage>> gpu_queue_ FXL_GUARDED_BY(queue_mutex_);
  // Unsampled `GpuImage`s awaiting destruction by `ReapGpuImage()`.
  std::vector<std::unique_ptr<ImportedImage::GpuImage>> reaper_queue_ FXL_GUARDED_BY(queue_mutex_);
  // True while GPU workers are held off from claiming queued GPU jobs (either because no GPU job
  // is currently eligible or to let main-thread `RunDispatcher()` start a waiting display job
  // first). Updated by `RefreshGpuCanStartLocked()`, `RunDispatcher()`, and `GpuWorkerLoop()`.
  bool gpu_jobs_deferred_ FXL_GUARDED_BY(queue_mutex_) = false;
  // GPU jobs executing on `gpu_workers_`. Inline GPU jobs that `RunDispatcher()`
  // runs on main when `worker_pool_size == 0` are not counted.
  uint32_t gpu_jobs_running_ FXL_GUARDED_BY(queue_mutex_) = 0;
  // Conservative cold-import seed duration before real samples arrive (DESIGN.md#dispatcher).
  static constexpr zx::duration kInitialImportDurationSeed = zx::msec(3);
  scheduling::MedianDurationPredictor display_import_duration_ FXL_GUARDED_BY(queue_mutex_){
      kInitialImportDurationSeed};
  scheduling::MedianDurationPredictor first_gpu_import_duration_ FXL_GUARDED_BY(queue_mutex_){
      kInitialImportDurationSeed};
  scheduling::MedianDurationPredictor later_gpu_import_duration_ FXL_GUARDED_BY(queue_mutex_){
      kInitialImportDurationSeed};
  std::condition_variable gpu_queue_nonempty_;
  std::vector<std::thread> gpu_workers_;

  // Group 4: `ImportedImage::pending_`, `PendingSignal::countdown`,
  // `PendingSignal::has_gpu_only_image`, `PendingSignal::has_wait_for_imports`, and the condition
  // variable used when `display_reply_thread` is true. Leaf lock in the hierarchy; never acquires
  // `collections_mutex_` or `queue_mutex_` (DESIGN.md#lock-order).
  alignas(kCacheLineBytes) std::mutex pending_signal_mutex_;
  std::condition_variable display_import_done_;
  std::function<void()> post_display_decrement_hook_for_test_ FXL_GUARDED_BY(pending_signal_mutex_);

  // Leaf gate for posting to `main_dispatcher_` from off-main threads; never
  // nested with Groups 2-4 (DESIGN.md#lock-order).
  const std::shared_ptr<MainDispatcherGate> main_dispatcher_gate_;

  // Inspect nodes, counters, and histograms (DESIGN.md#metrics).
  inspect::Node inspect_node_;
  inspect::Node inspect_config_node_;
  inspect::LazyNode inspect_live_metrics_;
  inspect::UintProperty inspect_image_imports_rejected_;
  inspect::UintProperty inspect_display_imports_failed_;
  inspect::UintProperty inspect_gpu_imports_failed_;
  inspect::UintProperty inspect_collection_allocations_failed_;
  inspect::UintProperty inspect_prepare_for_gpu_ns_;
  inspect::UintProperty inspect_wasted_display_imports_;
  inspect::UintProperty inspect_wasted_gpu_imports_;
  inspect::UintProperty inspect_worker_wakeups_;
  inspect::UintProperty inspect_worker_jobs_completed_;
  inspect::ExponentialUintHistogram inspect_image_wait_display_us_;
  inspect::ExponentialUintHistogram inspect_image_wait_gpu_us_;
  inspect::ExponentialUintHistogram inspect_display_reply_handling_delay_us_;
  inspect::ExponentialUintHistogram inspect_present_delay_wait_for_imports_us_;
  inspect::ExponentialUintHistogram inspect_present_delay_optimistic_us_;
  inspect::ExponentialUintHistogram inspect_worker_jobs_per_wakeup_;
};

// Parses comma-separated `key=value` overrides from `image_import_policy` into
// `config`, returning an error naming the problem on unknown or duplicate keys,
// leading zeros on multi-digit `uint32` values, or malformed values (validated
// at build time by assembly). Keys and values:
// `src/ui/scenic/bin/meta/config.shard.cml`.
fit::result<std::string> TryParseImageImportPolicy(std::string_view policy,
                                                   ImageImporterImpl::Config& config);

// Like `TryParseImageImportPolicy()`, `FX_CHECK`-failing with its error message
// when `policy` is invalid.
void ParseImageImportPolicy(std::string_view policy, ImageImporterImpl::Config& config);

// Formats the resolved policy fields of `config` in canonical `key=value` order
// for startup logging and diagnostics.
std::string FormatImageImportPolicy(const ImageImporterImpl::Config& config);

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_IMAGE_IMPORTER_IMPL_H_
