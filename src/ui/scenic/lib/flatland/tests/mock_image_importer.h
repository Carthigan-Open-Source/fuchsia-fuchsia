// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_TESTS_MOCK_IMAGE_IMPORTER_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_TESTS_MOCK_IMAGE_IMPORTER_H_

#include <lib/async/cpp/executor.h>
#include <lib/async/cpp/task.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/event.h>
#include <zircon/assert.h>

#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

#include <gmock/gmock.h>

#include "src/lib/fxl/synchronization/thread_annotations.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/image_import/image_importer.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"
#include "src/ui/scenic/lib/flatland/image_import/testing/image_import_test_peer.h"

namespace flatland {

// GMock `ImageImporter` double for `Flatland` session unit tests.
class MockImageImporter : public ImageImporter {
 public:
  explicit MockImageImporter(async_dispatcher_t* dispatcher)
      : state_(std::make_shared<SharedState>()), executor_(dispatcher) {
    ON_CALL(*this, ImportImageMock(::testing::_, ::testing::_))
        .WillByDefault(
            ::testing::Invoke([](const allocation::ImageMetadata&, ImageReadinessPolicy) {
              return fpromise::make_ok_promise();
            }));
  }

  MOCK_METHOD(fpromise::promise<>, ImportImageMock,
              (const allocation::ImageMetadata& metadata, ImageReadinessPolicy policy));
  MOCK_METHOD(void, ReleaseImageMock, (allocation::GlobalImageId image_id));

  std::optional<ImageReadinessPolicy> last_policy() const {
    std::lock_guard lock(state_->mutex);
    return state_->last_policy;
  }

  std::vector<allocation::GlobalImageId> last_signal_image_ids() const {
    std::lock_guard lock(state_->mutex);
    return state_->last_signal_image_ids;
  }

  // Controls whether newly imported images start with `allocated = true` (the default).
  // Calling `SetCollectionsAllocated(true)` or `CompleteAllocation()` marks all unallocated
  // entries as allocated and signals any `kOptimistic` wait groups gated on allocation.
  void SetCollectionsAllocated(bool allocated) {
    std::vector<zx::event> events;
    {
      std::lock_guard lock(state_->mutex);
      state_->collections_allocated = allocated;
      if (allocated) {
        CompleteUnallocatedEntriesLocked(events);
      }
    }
    for (auto& ev : events) {
      ev.signal(0, ZX_EVENT_SIGNALED);
    }
  }

  void CompleteAllocation() { SetCollectionsAllocated(true); }

  // Sets the `ImportImageError` reported when an `ImportImageMock()` promise completes with error.
  // Defaults to `kCollectionFailed` (a fatal client-contract error); tests exercising non-fatal
  // backend GPU import failures can pass `ImportImageError::kGpuImportFailed`.
  void SetFailureError(ImportImageError error) {
    std::lock_guard lock(state_->mutex);
    state_->failure_error = error;
  }

  // When true, a failed import still marks the image `kFailed` and signals its readiness waiters,
  // but holds `on_failure` until `PostDeferredFailureCallbacks()`. This models the window in which
  // a session sees a `kFailed` image before its posted `on_failure` task runs.
  void SetDeferFailureCallbacks(bool defer) {
    std::lock_guard lock(state_->mutex);
    state_->defer_failure_callbacks = defer;
  }

  // Posts every held `on_failure` to its reply dispatcher.
  void PostDeferredFailureCallbacks() {
    std::vector<fit::closure> posts;
    {
      std::lock_guard lock(state_->mutex);
      posts = std::move(state_->deferred_failure_posts);
      state_->deferred_failure_posts.clear();
    }
    for (auto& post : posts) {
      post();
    }
  }

  std::shared_ptr<ImportedImage> ImportImage(
      const allocation::ImageMetadata& metadata, ImageReadinessPolicy policy,
      const std::shared_ptr<utils::DispatcherHolder>& reply_dispatcher,
      FailureCallback on_failure) override {
    FX_CHECK(metadata.identifier == allocation::kInvalidImageId);

    allocation::ImageMetadata assigned = metadata;
    assigned.identifier = allocation::GenerateUniqueImageId();
    auto image =
        std::make_shared<ImportedImage>(assigned, policy, reply_dispatcher, FailureCallback{});

    auto entry = std::make_shared<Entry>();
    entry->image = image;
    entry->policy = policy;
    entry->reply_dispatcher = reply_dispatcher;
    entry->on_failure = std::move(on_failure);
    {
      std::lock_guard lock(state_->mutex);
      state_->last_policy = policy;
      entry->allocated = state_->collections_allocated;
      if (entry->allocated) {
        ImportWord init = image->word();
        init.allocated = true;
        ImageImportTestPeer::SetWord(*image, init);
      }
      state_->entries[assigned.identifier] = entry;
    }

    fpromise::promise<> promise = ImportImageMock(assigned, policy);
    if (!promise) {
      promise = fpromise::promise<>(fpromise::make_ok_promise());
    }
    executor_.schedule_task(
        promise.then([state = state_, entry, id = assigned.identifier](fpromise::result<>& result) {
          std::vector<zx::event> events;
          std::shared_ptr<utils::DispatcherHolder> reply;
          FailureCallback cb;
          bool defer = false;
          ImportImageError failure_error = ImportImageError::kCollectionFailed;
          {
            std::lock_guard lock(state->mutex);
            defer = state->defer_failure_callbacks;
            failure_error = state->failure_error;
            if (result.is_error()) {
              ImageImportTestPeer::SetGpuFailed(*entry->image, failure_error);
              reply = entry->reply_dispatcher.lock();
            } else {
              ImportWord next = entry->image->word();
              next.gpu = ImportState::kReady;
              next.allocated = true;
              ImageImportTestPeer::SetWord(*entry->image, next);
            }
            entry->resolved = true;
            entry->SignalWaitGroupsLocked(events);
            cb = std::move(entry->on_failure);
          }
          for (auto& ev : events) {
            ev.signal(0, ZX_EVENT_SIGNALED);
          }
          if (cb && reply) {
            fit::closure post = [dispatcher = reply->dispatcher(), id, failure_error,
                                 cb = std::move(cb)]() mutable {
              async::PostTask(dispatcher, [id, failure_error, cb = std::move(cb)]() mutable {
                cb(id, failure_error);
              });
            };
            if (defer) {
              std::lock_guard lock(state->mutex);
              state->deferred_failure_posts.push_back(std::move(post));
            } else {
              post();
            }
          }
        }));
    return image;
  }

  void ReleaseImage(const std::shared_ptr<ImportedImage>& image) override {
    FX_DCHECK(image);
    ReleaseImageMock(image->id());
    std::vector<zx::event> events;
    {
      std::lock_guard lock(state_->mutex);
      ImportWord next = image->word();
      next.released = true;
      ImageImportTestPeer::SetWord(*image, next);
      if (auto it = state_->entries.find(image->id()); it != state_->entries.end()) {
        auto& entry = it->second;
        entry->released = true;
        entry->SignalWaitGroupsLocked(events);
      }
    }
    for (auto& ev : events) {
      ev.signal(0, ZX_EVENT_SIGNALED);
    }
  }

  zx::event SignalWhenReady(std::span<ImportedImage* const> images) override {
    std::lock_guard lock(state_->mutex);
    state_->last_signal_image_ids.clear();
    std::vector<std::shared_ptr<Entry>> pending_entries;
    std::unordered_set<allocation::GlobalImageId> seen;
    for (ImportedImage* img : images) {
      if (!img || !seen.insert(img->id()).second) {
        continue;
      }
      state_->last_signal_image_ids.push_back(img->id());
      auto it = state_->entries.find(img->id());
      if (it == state_->entries.end()) {
        continue;
      }
      const auto& entry = it->second;
      if (entry->resolved || entry->released) {
        continue;
      }
      if (entry->policy == ImageReadinessPolicy::kOptimistic && entry->allocated) {
        continue;
      }
      pending_entries.push_back(entry);
    }
    if (pending_entries.empty()) {
      return {};
    }
    zx::event caller_event;
    zx::event signal_event;
    ZX_ASSERT(zx::event::create(0, &caller_event) == ZX_OK);
    ZX_ASSERT(caller_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &signal_event) == ZX_OK);
    auto wg = std::make_shared<WaitGroup>();
    wg->event = std::move(signal_event);
    wg->remaining = pending_entries.size();
    for (const auto& entry : pending_entries) {
      entry->wait_groups.push_back(wg);
    }
    return caller_event;
  }

 private:
  struct WaitGroup {
    zx::event event;
    size_t remaining = 0;
  };

  struct Entry {
    std::shared_ptr<ImportedImage> image;
    ImageReadinessPolicy policy = ImageReadinessPolicy::kWaitForImports;
    bool allocated = true;
    bool resolved = false;
    bool released = false;
    std::vector<std::shared_ptr<WaitGroup>> wait_groups;
    std::weak_ptr<utils::DispatcherHolder> reply_dispatcher;
    FailureCallback on_failure;

    void SignalWaitGroupsLocked(std::vector<zx::event>& out_events) {
      for (auto& wg : wait_groups) {
        if (--wg->remaining == 0) {
          out_events.push_back(std::move(wg->event));
        }
      }
      wait_groups.clear();
    }
  };

  struct SharedState {
    std::mutex mutex;
    bool collections_allocated FXL_GUARDED_BY(mutex) = true;
    std::unordered_map<allocation::GlobalImageId, std::shared_ptr<Entry>> entries
        FXL_GUARDED_BY(mutex);
    std::optional<ImageReadinessPolicy> last_policy FXL_GUARDED_BY(mutex);
    std::vector<allocation::GlobalImageId> last_signal_image_ids FXL_GUARDED_BY(mutex);
    bool defer_failure_callbacks FXL_GUARDED_BY(mutex) = false;
    ImportImageError failure_error FXL_GUARDED_BY(mutex) = ImportImageError::kCollectionFailed;
    std::vector<fit::closure> deferred_failure_posts FXL_GUARDED_BY(mutex);
  };

  void CompleteUnallocatedEntriesLocked(std::vector<zx::event>& out_events)
      FXL_EXCLUSIVE_LOCKS_REQUIRED(state_->mutex) {
    for (auto& [id, entry] : state_->entries) {
      if (!entry->allocated) {
        entry->allocated = true;
        ImportWord next = entry->image->word();
        next.allocated = true;
        ImageImportTestPeer::SetWord(*entry->image, next);
        if (entry->policy == ImageReadinessPolicy::kOptimistic) {
          entry->SignalWaitGroupsLocked(out_events);
        }
      }
    }
  }

  std::shared_ptr<SharedState> state_;
  async::Executor executor_;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_TESTS_MOCK_IMAGE_IMPORTER_H_
