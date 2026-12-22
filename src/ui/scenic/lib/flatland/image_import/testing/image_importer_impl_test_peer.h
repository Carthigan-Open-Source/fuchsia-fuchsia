// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Design: ../DESIGN.md. A change that contradicts a rule there amends the rule
// in the same CL, with the reason (../DESIGN.md#changing).

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_TESTING_IMAGE_IMPORTER_IMPL_TEST_PEER_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_TESTING_IMAGE_IMPORTER_IMPL_TEST_PEER_H_

#include <lib/syslog/cpp/macros.h>
#include <lib/zx/time.h>

#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <mutex>
#include <utility>

#include "src/lib/fxl/synchronization/thread_annotations.h"
#include "src/ui/scenic/lib/flatland/image_import/image_importer_impl.h"

namespace flatland {

// Test-only friend granting unit tests direct access to `ImageImporterImpl`
// internals (../DESIGN.md#ownership).
class ImageImporterImplTestPeer {
 public:
  static void SetPostDisplayDecrementHook(ImageImporterImpl& importer, std::function<void()> hook) {
    std::scoped_lock lock(importer.pending_signal_mutex_);
    importer.post_display_decrement_hook_for_test_ = std::move(hook);
  }

  static void SetStopDrainEnteredHook(ImageImporterImpl& importer, std::function<void()> hook) {
    importer.stop_drain_entered_hook_for_test_ = std::move(hook);
  }

  static size_t LiveImagesCount(ImageImporterImpl& importer) {
    std::scoped_lock lock(importer.collections_mutex_);
    return importer.live_images_by_id_.size();
  }

  static bool GpuJobsDeferred(ImageImporterImpl& importer) {
    std::scoped_lock lock(importer.queue_mutex_);
    return importer.gpu_jobs_deferred_;
  }

  static zx::duration DisplayImportDurationPrediction(ImageImporterImpl& importer) {
    std::scoped_lock lock(importer.queue_mutex_);
    return importer.display_import_duration_.GetPrediction();
  }

  static zx::duration FirstGpuImportDurationPrediction(ImageImporterImpl& importer) {
    std::scoped_lock lock(importer.queue_mutex_);
    return importer.first_gpu_import_duration_.GetPrediction();
  }

  static void SeedFirstGpuImportDurationForTest(ImageImporterImpl& importer, zx::duration d) {
    std::scoped_lock lock(importer.queue_mutex_);
    for (int i = 0; i < 3; ++i) {
      importer.first_gpu_import_duration_.InsertNewMeasurement(d);
    }
  }

  static zx::duration LaterGpuImportDurationPrediction(ImageImporterImpl& importer) {
    std::scoped_lock lock(importer.queue_mutex_);
    return importer.later_gpu_import_duration_.GetPrediction();
  }

  static bool PredictedNextKindIsGpu(const ImageImporterImpl& importer) {
    return importer.PredictedNextKind() == ImageImporterImpl::JobKind::kGpu;
  }

  static std::unique_lock<std::mutex> LockCollectionsMutex(ImageImporterImpl& importer)
      FXL_NO_THREAD_SAFETY_ANALYSIS {
    return std::unique_lock<std::mutex>(importer.collections_mutex_);
  }

  static std::unique_lock<std::mutex> LockQueueMutex(ImageImporterImpl& importer)
      FXL_NO_THREAD_SAFETY_ANALYSIS {
    return std::unique_lock<std::mutex>(importer.queue_mutex_);
  }

  static std::unique_lock<std::mutex> TryLockQueueMutex(ImageImporterImpl& importer)
      FXL_NO_THREAD_SAFETY_ANALYSIS {
    return std::unique_lock<std::mutex>(importer.queue_mutex_, std::try_to_lock);
  }

  static bool IsStopping(const ImageImporterImpl& importer) {
    return importer.stopping_.load(std::memory_order_relaxed);
  }

  // Exercises `ScheduleDispatcher()` and `PostCleanUp()` against a closed
  // `MainDispatcherGate` (after `StopOnMain()` nulled `dispatcher` and the main
  // loop was destroyed), simulating a thread preempted past the `stopping_`
  // check before `StopOnMain()` ran.
  static void ExerciseClosedMainDispatcherGate(ImageImporterImpl& importer,
                                               allocation::GlobalImageId id) {
    importer.stopping_.store(false, std::memory_order_relaxed);
    importer.queued_jobs_.store(1, std::memory_order_release);
    importer.named_queued_jobs_.store(1, std::memory_order_release);
    FX_CHECK(importer.HasEligibleQueuedJobs(std::memory_order_acquire));
    importer.ScheduleDispatcher();
    importer.PostCleanUp(id);
    importer.named_queued_jobs_.store(0, std::memory_order_release);
    importer.queued_jobs_.store(0, std::memory_order_release);
    importer.stopping_.store(true, std::memory_order_relaxed);
  }

  static bool DispatchPosted(const ImageImporterImpl& importer) {
    return importer.dispatch_posted_.load(std::memory_order_acquire);
  }

  static void OnGpuOnlyImagePresented(ImageImporterImpl& importer) {
    importer.OnGpuOnlyImagePresented();
  }

  static std::unique_lock<std::mutex> LockPendingSignalMutex(ImageImporterImpl& importer)
      FXL_NO_THREAD_SAFETY_ANALYSIS {
    return std::unique_lock<std::mutex>(importer.pending_signal_mutex_);
  }

  static std::unique_lock<std::mutex> LockMainDispatcherGateMutex(ImageImporterImpl& importer)
      FXL_NO_THREAD_SAFETY_ANALYSIS {
    return std::unique_lock<std::mutex>(importer.main_dispatcher_gate_->mutex);
  }

  static void SendDisplayImportForTest(ImageImporterImpl& importer,
                                       std::shared_ptr<ImportedImage> image) {
    auto swapped = ImageImporterImpl::Transition(*image, [](ImportWord& w) {
      if (w.released || w.display != ImportState::kQueued) {
        return false;
      }
      w.display = ImportState::kImporting;
      return true;
    });
    if (swapped.has_value()) {
      importer.SendDisplayImport(std::move(image));
    }
  }

  static uint64_t ReplyChannelReadableCalls(const ImageImporterImpl& importer) {
    return importer.reply_channel_readable_calls_for_test_;
  }

  static zx::duration CurrentFrameGpuWait(const ImageImporterImpl& importer) {
    return importer.current_frame_gpu_wait_;
  }

  static zx::duration CurrentFrameDisplaySentWait(const ImageImporterImpl& importer) {
    return importer.current_frame_display_sent_wait_;
  }

  static zx::duration CurrentFrameDisplayInflightWait(const ImageImporterImpl& importer) {
    return importer.current_frame_display_inflight_wait_;
  }

  static void SetCurrentFrameWaits(ImageImporterImpl& importer, zx::duration gpu,
                                   zx::duration display_sent, zx::duration display_inflight) {
    importer.current_frame_gpu_wait_ = gpu;
    importer.current_frame_display_sent_wait_ = display_sent;
    importer.current_frame_display_inflight_wait_ = display_inflight;
  }

  static void RunIdleTimer(ImageImporterImpl& importer, zx::time_monotonic now) {
    importer.idle_timer_task_.Cancel();
    importer.OnIdleTimer(now);
  }

  static bool IsIdleTimerPending(const ImageImporterImpl& importer) {
    return importer.idle_timer_task_.is_pending();
  }

  static zx::time_monotonic IdleTimerDeadline(const ImageImporterImpl& importer) {
    return importer.idle_timer_task_.last_deadline();
  }

  static bool IsIdle(const ImageImporterImpl& importer) {
    return importer.idle_.load(std::memory_order_acquire);
  }

  static zx::time_monotonic LastFrameTime(const ImageImporterImpl& importer) {
    return importer.last_frame_time_;
  }

  static void SetLastFrameTime(ImageImporterImpl& importer, zx::time_monotonic t) {
    importer.last_frame_time_ = t;
  }
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_TESTING_IMAGE_IMPORTER_IMPL_TEST_PEER_H_
