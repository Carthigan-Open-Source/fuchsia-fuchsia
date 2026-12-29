// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Design: ../DESIGN.md. A change that contradicts a rule there amends the rule
// in the same CL, with the reason (../DESIGN.md#changing).

#include "src/ui/scenic/lib/flatland/image_import/image_importer_impl.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/cpp/task.h>
#include <lib/async/cpp/time.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/clock.h>
#include <lib/zx/event.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/object.h>

#include <array>
#include <atomic>
#include <cstdint>
#include <functional>
#include <memory>
#include <memory_resource>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/fsl/handles/object_info.h"
#include "src/lib/fxl/synchronization/thread_annotations.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/display/coordinator_proxy/coordinator_proxy.h"
#include "src/ui/scenic/lib/display/tests/mock_display_coordinator.h"
#include "src/ui/scenic/lib/flatland/image_import/testing/image_import_test_peer.h"
#include "src/ui/scenic/lib/flatland/image_import/testing/image_importer_impl_test_peer.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"
#include "src/ui/scenic/lib/utils/check_is_on_thread.h"
#include "src/ui/scenic/lib/utils/dispatcher_holder.h"
#include "src/ui/scenic/lib/utils/pmr_stack_arena.h"

namespace flatland {

namespace {

enum class TokenBranch : uint8_t {
  kRoot,
  kGroupChild0,
  kGroupChild1,
};

struct CollectionSpec {
  bool auto_allocate = true;
  bool allocation_succeeds = true;
  bool display_branch_succeeds = true;
  uint32_t buffer_count = 4;
  // Logical buffer byte size (`buffer_settings.size_bytes`). Defaults to 16 KiB so default 64x64
  // RGBA test images fit without overriding.
  uint64_t size_bytes = 16384;
  // Backing VMO byte size (`buffer_settings.raw_vmo_size`). When unset, defaults to
  // `size_bytes` rounded up to the system page size (matching real Sysmem VMOs).
  std::optional<uint64_t> raw_vmo_size;
  fuchsia_images2::PixelFormat pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;
  fuchsia_images2::PixelFormatModifier modifier = fuchsia_images2::PixelFormatModifier::kLinear;
  fuchsia_math::SizeU min_size{1, 1};
  fuchsia_math::SizeU max_size{4096, 4096};
  uint32_t bytes_per_row_divisor = 1;
  // Optional hook invoked on the built `BufferCollectionInfo` before replying to
  // `WaitForAllBuffersAllocated()`, used to inject malformed settings or real `VmoBuffer` handles.
  std::function<void(fuchsia_sysmem2::BufferCollectionInfo&)> customize_info;
};

// In-process `fuchsia.sysmem2` test server running on its own loop thread for
// async `Duplicate()`, `CreateChild()`, and `Sync()` calls; keeping it on a
// dedicated thread keeps blocking `SetSyncGate()` waits and helper completions
// off the main thread.
class FakeSysmem final {
 public:
  explicit FakeSysmem(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  fidl::WireClient<fuchsia_sysmem2::Allocator> ConnectAllocator(
      async_dispatcher_t* client_dispatcher) {
    auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
    libsync::Completion bound;
    async::PostTask(dispatcher_, [this, server_end = std::move(server_end), &bound]() mutable {
      allocator_bindings_.AddBinding(dispatcher_, std::move(server_end), &allocator_server_,
                                     fidl::kIgnoreBindingClosure);
      bound.Signal();
    });
    bound.Wait();
    return fidl::WireClient<fuchsia_sysmem2::Allocator>(std::move(client_end), client_dispatcher);
  }

  std::pair<uint64_t, fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>> CreateRootToken(
      CollectionSpec spec = {}) {
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    const zx_koid_t server_koid = fsl::GetKoid(server_end.channel().get());

    uint64_t index = 0;
    {
      std::scoped_lock lock(mutex_);
      index = ++next_index_;
      auto state = std::make_shared<CollectionState>();
      state->spec = spec;
      collections_.emplace(index, std::move(state));
      token_routes_.emplace(server_koid, TokenRoute{.index = index, .branch = TokenBranch::kRoot});
    }

    libsync::Completion bound;
    async::PostTask(dispatcher_,
                    [this, index, server_end = std::move(server_end), &bound]() mutable {
                      BindTokenOnServerThread(index, TokenBranch::kRoot, std::move(server_end));
                      bound.Signal();
                    });
    bound.Wait();
    return {index, std::move(client_end)};
  }

  void CompleteAllocation(uint64_t index) {
    libsync::Completion done;
    async::PostTask(dispatcher_, [this, index, &done] {
      std::vector<PendingWait> waits;
      CollectionSpec spec;
      {
        std::scoped_lock lock(mutex_);
        auto it = collections_.find(index);
        if (it != collections_.end()) {
          it->second->spec.auto_allocate = true;
          spec = it->second->spec;
          waits = std::move(it->second->pending_waits);
          it->second->pending_waits.clear();
        }
      }
      for (auto& w : waits) {
        ReplyWaitOnServerThread(spec, w.branch, w.completer);
      }
      done.Signal();
    });
    done.Wait();
  }

  struct Stats {
    uint32_t token_groups_created = 0;
    uint32_t root_collections_bound = 0;
    uint32_t display_collections_bound = 0;
    uint32_t root_releases = 0;
    uint32_t display_releases = 0;
    uint32_t token_releases = 0;
    uint32_t root_syncs = 0;
    uint32_t display_syncs = 0;
    uint32_t root_oplock_opt_ins = 0;
    uint32_t root_dup_oplock_opt_ins = 0;
    uint32_t group_oplock_opt_ins = 0;
    uint32_t group_opt_in_before_all_children_present = 0;
    uint32_t group_opt_in_before_release = 0;
    uint32_t child0_oplock_opt_ins = 0;
    uint32_t child0_dup_oplock_opt_ins = 0;
    uint32_t empty_child_oplock_opt_ins = 0;
    uint32_t empty_child_opt_in_before_release = 0;
    uint32_t empty_child_releases = 0;
  };

  void SetFailSyncIndex(int index) {
    fail_sync_index_ = index;
    sync_count_ = 0;
  }
  void SetSyncGate(libsync::Completion* entered, libsync::Completion* allow_reply) {
    std::scoped_lock lock(mutex_);
    sync_entered_ = entered;
    allow_sync_reply_ = allow_reply;
  }
  void ResetFailureInjections() {
    fail_sync_index_ = -1;
    sync_count_ = 0;
    {
      std::scoped_lock lock(mutex_);
      sync_entered_ = nullptr;
      allow_sync_reply_ = nullptr;
    }
  }

  Stats GetStats(uint64_t index) const {
    std::scoped_lock lock(mutex_);
    auto it = collections_.find(index);
    if (it == collections_.end()) {
      return {};
    }
    return it->second->stats;
  }

  void FlushServerThread() {
    libsync::Completion done;
    async::PostTask(dispatcher_, [&done] { done.Signal(); });
    done.Wait();
  }

  std::vector<zx::eventpair> TakeOplockPeers(uint64_t index) {
    std::scoped_lock lock(mutex_);
    auto it = collections_.find(index);
    if (it == collections_.end()) {
      return {};
    }
    std::vector<zx::eventpair> peers = std::move(it->second->oplock_peers);
    it->second->oplock_peers.clear();
    return peers;
  }

 private:
  struct TokenRoute {
    uint64_t index = 0;
    TokenBranch branch = TokenBranch::kRoot;
  };

  struct PendingWait {
    TokenBranch branch = TokenBranch::kRoot;
    fidl::Server<fuchsia_sysmem2::BufferCollection>::WaitForAllBuffersAllocatedCompleter::Async
        completer;
  };

  struct CollectionState {
    CollectionSpec spec;
    Stats stats;
    std::vector<PendingWait> pending_waits;
    std::vector<zx::eventpair> oplock_peers;
  };

  static fuchsia_sysmem2::BufferCollectionInfo BuildCollectionInfo(const CollectionSpec& spec) {
    fuchsia_sysmem2::BufferCollectionInfo info;
    std::vector<fuchsia_sysmem2::VmoBuffer> buffers(spec.buffer_count);
    info.buffers(std::move(buffers));

    const uint64_t page_size = zx_system_get_page_size();
    const uint64_t default_raw_vmo_size =
        spec.size_bytes == 0 ? 0u : ((spec.size_bytes + page_size - 1) / page_size) * page_size;
    fuchsia_sysmem2::BufferMemorySettings mem_settings;
    mem_settings.size_bytes(spec.size_bytes);
    mem_settings.raw_vmo_size(spec.raw_vmo_size.value_or(default_raw_vmo_size));

    fuchsia_sysmem2::ImageFormatConstraints img_constraints;
    img_constraints.pixel_format(spec.pixel_format);
    img_constraints.pixel_format_modifier(spec.modifier);
    img_constraints.min_size(spec.min_size);
    img_constraints.max_size(spec.max_size);
    img_constraints.size_alignment(fuchsia_math::SizeU{1, 1});
    img_constraints.max_width_times_height(UINT32_MAX);
    img_constraints.min_bytes_per_row(0);
    img_constraints.max_bytes_per_row(UINT32_MAX);
    img_constraints.bytes_per_row_divisor(spec.bytes_per_row_divisor);

    fuchsia_sysmem2::SingleBufferSettings settings;
    settings.buffer_settings(std::move(mem_settings));
    settings.image_format_constraints(std::move(img_constraints));
    info.settings(std::move(settings));
    if (spec.customize_info) {
      spec.customize_info(info);
    }
    return info;
  }

  static void ReplyWaitOnServerThread(
      const CollectionSpec& spec, TokenBranch branch,
      fidl::Server<fuchsia_sysmem2::BufferCollection>::WaitForAllBuffersAllocatedCompleter::Async&
          completer) {
    const bool ok = spec.allocation_succeeds &&
                    (branch != TokenBranch::kGroupChild0 || spec.display_branch_succeeds);
    if (!ok) {
      completer.Reply(fit::error(fuchsia_sysmem2::Error::kNoMemory));
      return;
    }
    fuchsia_sysmem2::BufferCollectionWaitForAllBuffersAllocatedResponse resp;
    resp.buffer_collection_info(BuildCollectionInfo(spec));
    completer.Reply(fit::ok(std::move(resp)));
  }

  class TokenServer final : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollectionToken> {
   public:
    TokenServer(FakeSysmem& parent, uint64_t index, TokenBranch branch, bool is_duplicate)
        : parent_(parent), index_(index), branch_(branch), is_duplicate_(is_duplicate) {}

    void NotImplemented_(const std::string& /*name*/, fidl::CompleterBase& /*completer*/) override {
    }
    void handle_unknown_method(
        fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollectionToken> /*metadata*/,
        fidl::UnknownMethodCompleter::Sync& /*completer*/) override {}

    void OptInToConstraintsOplock(OptInToConstraintsOplockRequest& request,
                                  OptInToConstraintsOplockCompleter::Sync& /*completer*/) override {
      EXPECT_TRUE(request.server_end().has_value() && request.server_end()->is_valid());
      std::scoped_lock lock(parent_.mutex_);
      if (auto it = parent_.collections_.find(index_); it != parent_.collections_.end()) {
        auto& stats = it->second->stats;
        if (branch_ == TokenBranch::kRoot) {
          if (is_duplicate_) {
            ++stats.root_dup_oplock_opt_ins;
          } else {
            ++stats.root_oplock_opt_ins;
          }
        } else if (branch_ == TokenBranch::kGroupChild0) {
          if (is_duplicate_) {
            ++stats.child0_dup_oplock_opt_ins;
          } else {
            ++stats.child0_oplock_opt_ins;
          }
        } else if (branch_ == TokenBranch::kGroupChild1) {
          ++stats.empty_child_oplock_opt_ins;
          if (!saw_release_) {
            ++stats.empty_child_opt_in_before_release;
          }
        }
        if (request.server_end().has_value() && request.server_end()->is_valid()) {
          it->second->oplock_peers.push_back(std::move(*request.server_end()));
        }
      }
    }

    void Sync(SyncCompleter::Sync& completer) override {
      EXPECT_TRUE(saw_duplicate_);
      {
        std::scoped_lock lock(parent_.mutex_);
        if (auto it = parent_.collections_.find(index_); it != parent_.collections_.end()) {
          if (branch_ == TokenBranch::kGroupChild0) {
            ++it->second->stats.display_syncs;
          } else if (branch_ == TokenBranch::kRoot) {
            ++it->second->stats.root_syncs;
          }
        }
      }
      libsync::Completion* entered = nullptr;
      libsync::Completion* allow_reply = nullptr;
      {
        std::scoped_lock lock(parent_.mutex_);
        entered = parent_.sync_entered_;
        allow_reply = parent_.allow_sync_reply_;
      }
      if (entered) {
        entered->Signal();
      }
      if (allow_reply) {
        allow_reply->Wait();
      }
      if (parent_.sync_count_.fetch_add(1) == parent_.fail_sync_index_.load()) {
        completer.Close(ZX_ERR_INTERNAL);
        return;
      }
      completer.Reply();
    }

    void Release(ReleaseCompleter::Sync& completer) override {
      saw_release_ = true;
      {
        std::scoped_lock lock(parent_.mutex_);
        if (auto it = parent_.collections_.find(index_); it != parent_.collections_.end()) {
          ++it->second->stats.token_releases;
          if (branch_ == TokenBranch::kGroupChild1) {
            ++it->second->stats.empty_child_releases;
          }
        }
      }
      completer.Close(ZX_OK);
    }

    void Duplicate(DuplicateRequest& request, DuplicateCompleter::Sync& /*completer*/) override {
      EXPECT_TRUE(request.rights_attenuation_mask().has_value());
      if (request.rights_attenuation_mask().has_value()) {
        EXPECT_EQ(request.rights_attenuation_mask().value(), ZX_RIGHT_SAME_RIGHTS);
      }
      if (!request.token_request().has_value()) {
        return;
      }
      saw_duplicate_ = true;
      auto server_end = std::move(request.token_request().value());
      const zx_koid_t server_koid = fsl::GetKoid(server_end.channel().get());
      {
        std::scoped_lock lock(parent_.mutex_);
        parent_.token_routes_.emplace(server_koid, TokenRoute{.index = index_, .branch = branch_});
      }
      parent_.BindTokenOnServerThread(index_, branch_, std::move(server_end),
                                      /*is_duplicate=*/true);
    }

    void CreateBufferCollectionTokenGroup(
        CreateBufferCollectionTokenGroupRequest& request,
        CreateBufferCollectionTokenGroupCompleter::Sync& /*completer*/) override {
      if (!request.group_request().has_value()) {
        return;
      }
      {
        std::scoped_lock lock(parent_.mutex_);
        if (auto it = parent_.collections_.find(index_); it != parent_.collections_.end()) {
          ++it->second->stats.token_groups_created;
        }
      }
      parent_.BindGroupOnServerThread(index_, std::move(request.group_request().value()));
    }

   private:
    FakeSysmem& parent_;
    const uint64_t index_;
    const TokenBranch branch_;
    const bool is_duplicate_;
    bool saw_duplicate_ = false;
    bool saw_release_ = false;
  };

  class GroupServer final
      : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollectionTokenGroup> {
   public:
    GroupServer(FakeSysmem& parent, uint64_t index) : parent_(parent), index_(index) {}

    void NotImplemented_(const std::string& /*name*/, fidl::CompleterBase& /*completer*/) override {
    }
    void handle_unknown_method(
        fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollectionTokenGroup> /*metadata*/,
        fidl::UnknownMethodCompleter::Sync& /*completer*/) override {}

    void OptInToConstraintsOplock(OptInToConstraintsOplockRequest& request,
                                  OptInToConstraintsOplockCompleter::Sync& /*completer*/) override {
      EXPECT_TRUE(request.server_end().has_value() && request.server_end()->is_valid());
      std::scoped_lock lock(parent_.mutex_);
      if (auto it = parent_.collections_.find(index_); it != parent_.collections_.end()) {
        ++it->second->stats.group_oplock_opt_ins;
        if (!saw_all_children_present_) {
          ++it->second->stats.group_opt_in_before_all_children_present;
        }
        if (!saw_release_) {
          ++it->second->stats.group_opt_in_before_release;
        }
        if (request.server_end().has_value() && request.server_end()->is_valid()) {
          it->second->oplock_peers.push_back(std::move(*request.server_end()));
        }
      }
    }

    void Sync(SyncCompleter::Sync& completer) override { completer.Reply(); }
    void AllChildrenPresent(AllChildrenPresentCompleter::Sync& /*completer*/) override {
      saw_all_children_present_ = true;
    }
    void Release(ReleaseCompleter::Sync& completer) override {
      saw_release_ = true;
      completer.Close(ZX_OK);
    }

    void CreateChild(CreateChildRequest& request,
                     CreateChildCompleter::Sync& /*completer*/) override {
      EXPECT_TRUE(request.rights_attenuation_mask().has_value());
      if (request.rights_attenuation_mask().has_value()) {
        EXPECT_EQ(request.rights_attenuation_mask().value(), ZX_RIGHT_SAME_RIGHTS);
      }
      if (!request.token_request().has_value()) {
        return;
      }
      const TokenBranch branch =
          (next_child_index_++ == 0) ? TokenBranch::kGroupChild0 : TokenBranch::kGroupChild1;
      auto server_end = std::move(request.token_request().value());
      const zx_koid_t server_koid = fsl::GetKoid(server_end.channel().get());
      {
        std::scoped_lock lock(parent_.mutex_);
        parent_.token_routes_.emplace(server_koid, TokenRoute{.index = index_, .branch = branch});
      }
      parent_.BindTokenOnServerThread(index_, branch, std::move(server_end));
    }

   private:
    FakeSysmem& parent_;
    const uint64_t index_;
    size_t next_child_index_ = 0;
    bool saw_all_children_present_ = false;
    bool saw_release_ = false;
  };

  class CollectionServer final : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollection> {
   public:
    CollectionServer(FakeSysmem& parent, uint64_t index, TokenBranch branch)
        : parent_(parent), index_(index), branch_(branch) {}

    void NotImplemented_(const std::string& /*name*/, fidl::CompleterBase& /*completer*/) override {
    }
    void handle_unknown_method(
        fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollection> /*metadata*/,
        fidl::UnknownMethodCompleter::Sync& /*completer*/) override {}

    void SetConstraints(SetConstraintsRequest& /*request*/,
                        SetConstraintsCompleter::Sync& /*completer*/) override {}

    void Release(ReleaseCompleter::Sync& completer) override {
      {
        std::scoped_lock lock(parent_.mutex_);
        if (auto it = parent_.collections_.find(index_); it != parent_.collections_.end()) {
          if (branch_ == TokenBranch::kGroupChild0) {
            ++it->second->stats.display_releases;
          } else {
            ++it->second->stats.root_releases;
          }
        }
      }
      completer.Close(ZX_OK);
    }

    void WaitForAllBuffersAllocated(WaitForAllBuffersAllocatedCompleter::Sync& completer) override {
      auto async_completer = completer.ToAsync();
      CollectionSpec spec;
      bool reply_now = false;
      {
        std::scoped_lock lock(parent_.mutex_);
        auto it = parent_.collections_.find(index_);
        if (it == parent_.collections_.end()) {
          async_completer.Reply(fit::error(fuchsia_sysmem2::Error::kProtocolDeviation));
          return;
        }
        spec = it->second->spec;
        if (spec.auto_allocate) {
          reply_now = true;
        } else {
          it->second->pending_waits.push_back(
              PendingWait{.branch = branch_, .completer = std::move(async_completer)});
        }
      }
      if (reply_now) {
        ReplyWaitOnServerThread(spec, branch_, async_completer);
      }
    }

   private:
    FakeSysmem& parent_;
    const uint64_t index_;
    const TokenBranch branch_;
  };

  class AllocatorServer final : public fidl::testing::TestBase<fuchsia_sysmem2::Allocator> {
   public:
    explicit AllocatorServer(FakeSysmem& parent) : parent_(parent) {}

    void NotImplemented_(const std::string& /*name*/, fidl::CompleterBase& /*completer*/) override {
    }
    void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_sysmem2::Allocator> /*metadata*/,
                               fidl::UnknownMethodCompleter::Sync& /*completer*/) override {}

    void BindSharedCollection(BindSharedCollectionRequest& request,
                              BindSharedCollectionCompleter::Sync& /*completer*/) override {
      if (!request.token().has_value() || !request.buffer_collection_request().has_value()) {
        return;
      }
      const zx_koid_t server_koid = fsl::GetRelatedKoid(request.token()->channel().get());
      TokenRoute route;
      {
        std::scoped_lock lock(parent_.mutex_);
        auto it = parent_.token_routes_.find(server_koid);
        if (it == parent_.token_routes_.end()) {
          return;
        }
        route = it->second;
        if (auto cit = parent_.collections_.find(route.index); cit != parent_.collections_.end()) {
          if (route.branch == TokenBranch::kGroupChild0) {
            ++cit->second->stats.display_collections_bound;
          } else {
            ++cit->second->stats.root_collections_bound;
          }
        }
      }
      parent_.BindCollectionOnServerThread(route.index, route.branch,
                                           std::move(request.buffer_collection_request().value()));
    }

   private:
    FakeSysmem& parent_;
  };

  void BindTokenOnServerThread(uint64_t index, TokenBranch branch,
                               fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> server_end,
                               bool is_duplicate = false) {
    auto impl = std::make_unique<TokenServer>(*this, index, branch, is_duplicate);
    auto* raw = impl.get();
    token_servers_.push_back(std::move(impl));
    token_bindings_.AddBinding(dispatcher_, std::move(server_end), raw,
                               fidl::kIgnoreBindingClosure);
  }

  void BindGroupOnServerThread(
      uint64_t index, fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionTokenGroup> server_end) {
    auto impl = std::make_unique<GroupServer>(*this, index);
    auto* raw = impl.get();
    group_servers_.push_back(std::move(impl));
    group_bindings_.AddBinding(dispatcher_, std::move(server_end), raw,
                               fidl::kIgnoreBindingClosure);
  }

  void BindCollectionOnServerThread(uint64_t index, TokenBranch branch,
                                    fidl::ServerEnd<fuchsia_sysmem2::BufferCollection> server_end) {
    auto impl = std::make_unique<CollectionServer>(*this, index, branch);
    auto* raw = impl.get();
    collection_servers_.push_back(std::move(impl));
    collection_bindings_.AddBinding(dispatcher_, std::move(server_end), raw,
                                    fidl::kIgnoreBindingClosure);
  }

  async_dispatcher_t* const dispatcher_;
  std::atomic<int> fail_sync_index_{-1};
  std::atomic<int> sync_count_{0};
  mutable std::mutex mutex_;
  libsync::Completion* sync_entered_ FXL_GUARDED_BY(mutex_) = nullptr;
  libsync::Completion* allow_sync_reply_ FXL_GUARDED_BY(mutex_) = nullptr;
  uint64_t next_index_ FXL_GUARDED_BY(mutex_) = 0;
  std::unordered_map<uint64_t, std::shared_ptr<CollectionState>> collections_
      FXL_GUARDED_BY(mutex_);
  std::unordered_map<zx_koid_t, TokenRoute> token_routes_ FXL_GUARDED_BY(mutex_);

  AllocatorServer allocator_server_{*this};
  fidl::ServerBindingGroup<fuchsia_sysmem2::Allocator> allocator_bindings_;
  std::vector<std::unique_ptr<TokenServer>> token_servers_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollectionToken> token_bindings_;
  std::vector<std::unique_ptr<GroupServer>> group_servers_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollectionTokenGroup> group_bindings_;
  std::vector<std::unique_ptr<CollectionServer>> collection_servers_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollection> collection_bindings_;
};

// Controllable `Renderer` test double that verifies main-thread destruction of
// `GpuCollection` and `GpuImage` slots and supports gating or failing
// `CreateGpuImage()` on worker threads.
class ControllableRenderer final : public Renderer {
 public:
  class TrackedGpuCollection final : public GpuCollection {
   public:
    explicit TrackedGpuCollection(ControllableRenderer& owner) : owner_(owner) {
      owner_.live_gpu_collections_.fetch_add(1, std::memory_order_relaxed);
    }
    ~TrackedGpuCollection() override {
      if (!utils::IsOnMainThread()) {
        owner_.off_main_destructions_.fetch_add(1, std::memory_order_relaxed);
      }
      owner_.live_gpu_collections_.fetch_sub(1, std::memory_order_relaxed);
    }

   private:
    ControllableRenderer& owner_;
  };

  class TrackedGpuImage final : public GpuImage {
   public:
    TrackedGpuImage(ControllableRenderer& owner, allocation::GlobalImageId id, bool sampled)
        : owner_(owner), id_(id), sampled_(sampled) {
      owner_.live_gpu_images_.fetch_add(1, std::memory_order_relaxed);
    }
    ~TrackedGpuImage() override {
      // Only sampled slots must be destroyed on main (../DESIGN.md#renderer-contract).
      if (!utils::IsOnMainThread()) {
        (sampled_ ? owner_.off_main_destructions_ : owner_.unsampled_off_main_destructions_)
            .fetch_add(1, std::memory_order_relaxed);
      }
      owner_.live_gpu_images_.fetch_sub(1, std::memory_order_relaxed);
    }

    bool WasSampled() const override { return sampled_; }
    allocation::GlobalImageId id() const { return id_; }

   private:
    ControllableRenderer& owner_;
    const allocation::GlobalImageId id_;
    const bool sampled_;
  };

  using CreateGpuImageHook = std::function<fit::result<ImportImageError, std::unique_ptr<GpuImage>>(
      ControllableRenderer&, const allocation::ImageMetadata&, uint64_t)>;

  void set_fail_create_collection(bool fail) { fail_create_collection_ = fail; }
  void set_default_sampled(bool sampled) { default_sampled_.store(sampled); }

  void SetCreateGpuImageHook(CreateGpuImageHook hook) {
    std::scoped_lock lock(mutex_);
    hook_ = std::move(hook);
  }

  std::vector<uint64_t> TakeCreatedImageOrder() {
    std::scoped_lock lock(mutex_);
    auto out = std::move(created_image_order_);
    created_image_order_.clear();
    return out;
  }

  uint32_t live_gpu_collections() const { return live_gpu_collections_.load(); }
  uint32_t live_gpu_images() const { return live_gpu_images_.load(); }
  // Collections or sampled images destroyed off main; must stay zero.
  uint32_t off_main_destructions() const { return off_main_destructions_.load(); }
  uint32_t unsampled_off_main_destructions() const {
    return unsampled_off_main_destructions_.load();
  }
  uint32_t create_gpu_collection_calls() const { return create_gpu_collection_calls_.load(); }
  uint32_t create_gpu_image_calls() const { return create_gpu_image_calls_.load(); }

  fit::result<ImportImageError, std::unique_ptr<GpuCollection>> CreateGpuCollection(
      allocation::GlobalBufferCollectionId /*collection_id*/,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) override {
    EXPECT_TRUE(utils::IsOnMainThread());
    create_gpu_collection_calls_.fetch_add(1, std::memory_order_relaxed);
    if (token.is_valid()) {
      auto st = fidl::WireCall(token)->Release();
      (void)st;
    }
    if (fail_create_collection_) {
      return fit::error(ImportImageError::kCollectionFailed);
    }
    return fit::ok(std::make_unique<TrackedGpuCollection>(*this));
  }

  fit::result<ImportImageError, std::unique_ptr<GpuImage>> CreateGpuImage(
      const allocation::ImageMetadata& metadata, GpuCollection& /*collection*/,
      uint64_t per_buffer_bytes) override {
    create_gpu_image_calls_.fetch_add(1, std::memory_order_relaxed);
    CreateGpuImageHook hook;
    {
      std::scoped_lock lock(mutex_);
      created_image_order_.push_back(metadata.identifier.value());
      hook = hook_;
    }
    if (hook) {
      return hook(*this, metadata, per_buffer_bytes);
    }
    return MakeTrackedImage(metadata.identifier);
  }

  fit::result<ImportImageError, std::unique_ptr<GpuImage>> MakeTrackedImage(
      allocation::GlobalImageId id) {
    return fit::ok(std::make_unique<TrackedGpuImage>(*this, id, default_sampled_.load()));
  }

  // Unused `Renderer` methods:
  fpromise::promise<> ImportBufferCollection(
      allocation::GlobalBufferCollectionId, fidl::WireClient<fuchsia_sysmem2::Allocator>&,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>, allocation::BufferCollectionUsage,
      std::optional<fuchsia_math::SizeU>) override {
    return fpromise::make_ok_promise();
  }
  void ReleaseBufferCollection(allocation::GlobalBufferCollectionId,
                               allocation::BufferCollectionUsage) override {}
  fpromise::promise<> ImportBufferImage(const allocation::ImageMetadata&,
                                        allocation::BufferCollectionUsage) override {
    return fpromise::make_ok_promise();
  }
  void ReleaseBufferImage(allocation::GlobalImageId) override {}
  void Render(const allocation::ImageMetadata&, std::span<const ResolvedLayer>,
              const RenderArgs&) override {}
  void SetColorConversionValues(const fidl::Array<float, 9>&, const fidl::Array<float, 3>&,
                                const fidl::Array<float, 3>&) override {}
  fuchsia_images2::PixelFormat ChoosePreferredRenderTargetFormat(
      const std::vector<fuchsia_images2::PixelFormat>&) const override {
    return fuchsia_images2::PixelFormat::kR8G8B8A8;
  }
  bool SupportsRenderInProtected() const override { return false; }
  bool RequiresRenderInProtected(std::span<const ResolvedLayer>) const override { return false; }

 private:
  bool fail_create_collection_ = false;
  std::atomic<bool> default_sampled_{false};
  std::atomic<uint32_t> live_gpu_collections_{0};
  std::atomic<uint32_t> live_gpu_images_{0};
  std::atomic<uint32_t> off_main_destructions_{0};
  std::atomic<uint32_t> unsampled_off_main_destructions_{0};
  std::atomic<uint32_t> create_gpu_collection_calls_{0};
  std::atomic<uint32_t> create_gpu_image_calls_{0};
  std::mutex mutex_;
  std::vector<uint64_t> created_image_order_ FXL_GUARDED_BY(mutex_);
  CreateGpuImageHook hook_ FXL_GUARDED_BY(mutex_);
};

class ImageImporterImplTest : public gtest::RealLoopFixture {
 protected:
  static constexpr std::array<display::WireDisplayMode, 1> kDisplayModes = {
      fuchsia_hardware_display_types::wire::Mode{
          .active_area = {.width = 1080, .height = 2400},
          .refresh_rate_millihertz = 60000,
          .flags = {},
      },
  };

  void SetUp() override {
    gtest::RealLoopFixture::SetUp();
    main_setter_.emplace(dispatcher(), dispatcher());
    reply_holder_ = std::make_shared<utils::UnownedDispatcherHolder>(dispatcher());

    sysmem_loop_.StartThread("fake-sysmem-loop");
    fake_sysmem_ = std::make_unique<FakeSysmem>(sysmem_loop_.dispatcher());
    sysmem_allocator_ = fake_sysmem_->ConnectAllocator(dispatcher());

    renderer_ = std::make_shared<ControllableRenderer>();
  }

  void TearDown() override {
    if (importer_) {
      importer_->StopOnMain();
      importer_.reset();
    }
    coordinator_.reset();

    if (reply_loop_) {
      reply_loop_->Quit();
      reply_loop_->JoinThreads();
      reply_loop_.reset();
    }

    // Shut down `coord_loop_` before destroying `mock_coordinator_` so `AsyncServerBinding`
    // teardown completes while the server object is still alive.
    if (coord_loop_) {
      coord_loop_->Shutdown();
      coord_loop_.reset();
    }
    if (mock_coordinator_) {
      EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    }
    mock_coordinator_.reset();

    sysmem_allocator_ = {};
    if (fake_sysmem_) {
      libsync::Completion destroyed;
      async::PostTask(sysmem_loop_.dispatcher(), [this, &destroyed] {
        fake_sysmem_.reset();
        destroyed.Signal();
      });
      destroyed.Wait();
    }
    sysmem_loop_.Quit();
    sysmem_loop_.JoinThreads();

    EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
    EXPECT_EQ(renderer_->live_gpu_images(), 0u);
    EXPECT_EQ(renderer_->off_main_destructions(), 0u);
    main_setter_.reset();
    gtest::RealLoopFixture::TearDown();
  }

  void CreateImporter(ImageImporterImpl::Config config = {}, std::string_view raw_policy = "") {
    if (importer_) {
      importer_->StopOnMain();
      importer_.reset();
    }
    coordinator_.reset();
    if (reply_loop_) {
      reply_loop_->Quit();
      reply_loop_->JoinThreads();
      reply_loop_.reset();
    }
    if (coord_loop_) {
      coord_loop_->Shutdown();
      coord_loop_.reset();
    }
    if (mock_coordinator_) {
      EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    }
    mock_coordinator_.reset();

    reply_loop_ = std::make_unique<async::Loop>(&kAsyncLoopConfigNoAttachToCurrentThread);

    if (config.enable_direct_to_display) {
      coord_loop_ = std::make_unique<async::Loop>(&kAsyncLoopConfigNoAttachToCurrentThread);
      coord_loop_->StartThread("mock-coordinator-loop");

      auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_display::Coordinator>();
      ASSERT_TRUE(endpoints.is_ok());
      auto [client_end, server_end] = std::move(endpoints).value();

      fuchsia_hardware_display::wire::Info info = {
          .modes = fidl::VectorView<fuchsia_hardware_display_types::wire::Mode>::FromExternal(
              const_cast<display::WireDisplayMode*>(kDisplayModes.data()), kDisplayModes.size()),
          .max_layer_count = 4,
      };
      mock_coordinator_ = std::make_unique<display::test::MockDisplayCoordinator>(info);
      mock_coordinator_->set_import_buffer_collection_fn(
          [](display::WireBufferCollectionId,
             fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
            if (token.is_valid()) {
              auto st = fidl::WireCall(token)->Release();
              (void)st;
            }
          });

      libsync::Completion bound;
      async::PostTask(
          coord_loop_->dispatcher(), [this, server_end = std::move(server_end), &bound]() mutable {
            mock_coordinator_->Bind(std::move(server_end), {}, coord_loop_->dispatcher());
            bound.Signal();
          });
      bound.Wait();

      coordinator_ = std::make_shared<display::CoordinatorProxy>(std::move(client_end),
                                                                 reply_loop_->dispatcher());
    }

    next_wakeup_time_.reset();
    next_wakeup_from_now_.reset();
    inspector_ = inspect::Inspector();
    importer_ = ImageImporterImpl::New(
        config, dispatcher(), coordinator_, *reply_loop_, renderer_,
        [this]() -> std::optional<zx::time> {
          if (next_wakeup_from_now_.has_value()) {
            return zx::clock::get_monotonic() + *next_wakeup_from_now_;
          }
          return next_wakeup_time_;
        },
        inspector_.GetRoot().CreateChild("image_import"), raw_policy);
  }

  void RunWhileHoldingAllImporterMutexes(fit::closure fn) {
    libsync::Completion helper_locked;
    libsync::Completion main_done;
    std::atomic<bool> timed_out{false};
    std::thread helper([&] {
      auto coll_lock = ImageImporterImplTestPeer::LockCollectionsMutex(*importer_);
      auto qlock = ImageImporterImplTestPeer::LockQueueMutex(*importer_);
      auto plock = ImageImporterImplTestPeer::LockPendingSignalMutex(*importer_);
      auto glock = ImageImporterImplTestPeer::LockMainDispatcherGateMutex(*importer_);
      helper_locked.Signal();
      if (main_done.Wait(zx::sec(5)) != ZX_OK) {
        timed_out.store(true, std::memory_order_relaxed);
      }
    });
    helper_locked.Wait();
    fn();
    main_done.Signal();
    helper.join();
    EXPECT_FALSE(timed_out.load(std::memory_order_relaxed));
  }

  struct RegisteredCollection {
    allocation::GlobalBufferCollectionId id = 0;
    uint64_t sysmem_index = 0;
    bool registered_ok = false;
  };

  RegisteredCollection RegisterCollection(
      CollectionSpec spec = {},
      std::optional<allocation::GlobalBufferCollectionId> explicit_id = std::nullopt) {
    const auto collection_id = explicit_id.value_or(allocation::GenerateUniqueBufferCollectionId());
    auto [sysmem_index, root_token] = fake_sysmem_->CreateRootToken(spec);

    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    auto promise =
        importer_->ImportBufferCollection(collection_id, sysmem_allocator_, std::move(root_token),
                                          allocation::BufferCollectionUsage::kClientImage);
    exec.schedule_task(promise.then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));
    RunLoopUntil([&] { return ok.has_value(); });
    RunLoopUntilIdle();
    if (*ok && spec.auto_allocate) {
      const bool expect_display_release = importer_->SupportsDirectToDisplay();
      RunLoopUntil([&] {
        const auto stats = fake_sysmem_->GetStats(sysmem_index);
        return stats.root_releases == 1u &&
               (!expect_display_release || stats.display_releases == 1u);
      });
    }
    return RegisteredCollection{
        .id = collection_id,
        .sysmem_index = sysmem_index,
        .registered_ok = *ok,
    };
  }

  allocation::ImageMetadata MakeMetadata(allocation::GlobalBufferCollectionId collection_id,
                                         uint32_t vmo_index = 0, uint32_t width = 64,
                                         uint32_t height = 64) {
    return allocation::ImageMetadata{
        .collection_id = collection_id,
        .identifier = allocation::kInvalidImageId,
        .vmo_index = vmo_index,
        .width = width,
        .height = height,
    };
  }

  inspect::Hierarchy ReadInspectRoot() {
    auto res = fpromise::run_single_threaded(inspect::ReadFromInspector(inspector_));
    FX_CHECK(res.is_ok());
    return res.take_value();
  }

  static uint64_t GetInspectUint(const inspect::Hierarchy& node, const std::string& name) {
    const auto* prop = node.node().get_property<inspect::UintPropertyValue>(name);
    FX_CHECK(prop) << "Missing uint property: " << name;
    return prop->value();
  }

  static std::string GetInspectString(const inspect::Hierarchy& node, const std::string& name) {
    const auto* prop = node.node().get_property<inspect::StringPropertyValue>(name);
    FX_CHECK(prop) << "Missing string property: " << name;
    return prop->value();
  }

  static bool GetInspectBool(const inspect::Hierarchy& node, const std::string& name) {
    const auto* prop = node.node().get_property<inspect::BoolPropertyValue>(name);
    FX_CHECK(prop) << "Missing bool property: " << name;
    return prop->value();
  }

  static uint64_t GetInspectHistogramCount(const inspect::Hierarchy& node,
                                           const std::string& name) {
    const auto* prop = node.node().get_property<inspect::UintArrayValue>(name);
    FX_CHECK(prop) << "Missing histogram property: " << name;
    uint64_t total = 0;
    for (const auto& bucket : prop->GetBuckets()) {
      total += bucket.count;
    }
    return total;
  }

  static uint64_t GetInspectHistogramNonZeroCount(const inspect::Hierarchy& node,
                                                  const std::string& name) {
    const auto* prop = node.node().get_property<inspect::UintArrayValue>(name);
    FX_CHECK(prop) << "Missing histogram property: " << name;
    uint64_t total = 0;
    for (const auto& bucket : prop->GetBuckets()) {
      if (bucket.floor > 0) {
        total += bucket.count;
      }
    }
    return total;
  }

  std::optional<utils::ScopedThreadDispatcherSetter> main_setter_;
  std::shared_ptr<utils::DispatcherHolder> reply_holder_;
  async::Loop sysmem_loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  std::unique_ptr<FakeSysmem> fake_sysmem_;
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;

  std::unique_ptr<async::Loop> coord_loop_;
  std::unique_ptr<display::test::MockDisplayCoordinator> mock_coordinator_;
  std::unique_ptr<async::Loop> reply_loop_;
  std::shared_ptr<display::CoordinatorProxy> coordinator_;
  std::shared_ptr<ControllableRenderer> renderer_;
  std::optional<zx::time> next_wakeup_time_;
  std::optional<zx::duration> next_wakeup_from_now_;
  inspect::Inspector inspector_;
  std::shared_ptr<ImageImporterImpl> importer_;
};

// Each `policy` here must also appear in assembly's inline cases in `ui.rs`, which check that
// product assembly formats the matching `ImageImportConfig` to exactly that string.
// LINT.IfChange(policy_test_cases)
struct PolicyTestCase {
  const char* policy;
  ImportKinds kinds;
  OffScreenOrder off_screen;
  NeverShownImports never_shown;
  uint32_t idle_ms;
  uint32_t display_cap;
  bool reply_thread;
  // `FormatImageImportPolicy()` of the parsed `Config`.
  const char* formatted;
};

constexpr PolicyTestCase kPolicyTestCases[] = {
    {
        .policy = "",
        .kinds = ImportKinds::kPredictedKindFirst,
        .off_screen = OffScreenOrder::kMostRecentFirst,
        .never_shown = NeverShownImports::kWhenIdle,
        .idle_ms = 100,
        .display_cap = 1,
        .reply_thread = false,
        .formatted =
            "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=when_idle,"
            "idle_ms=100,display_cap=1,reply_thread=false",
    },
    {
        .policy = "kinds=concurrent,off_screen=least_recent_first,never_shown=when_free,"
                  "idle_ms=250,display_cap=3,reply_thread=true",
        .kinds = ImportKinds::kConcurrent,
        .off_screen = OffScreenOrder::kLeastRecentFirst,
        .never_shown = NeverShownImports::kWhenFree,
        .idle_ms = 250,
        .display_cap = 3,
        .reply_thread = true,
        .formatted = "kinds=concurrent,off_screen=least_recent_first,never_shown=when_free,"
                     "idle_ms=250,display_cap=3,reply_thread=true",
    },
    {
        .policy = "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=never,"
                  "reply_thread=false",
        .kinds = ImportKinds::kPredictedKindFirst,
        .off_screen = OffScreenOrder::kMostRecentFirst,
        .never_shown = NeverShownImports::kNever,
        .idle_ms = 100,
        .display_cap = 1,
        .reply_thread = false,
        .formatted = "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=never,"
                     "idle_ms=100,display_cap=1,reply_thread=false",
    },
    {
        .policy = "never_shown=when_idle",
        .kinds = ImportKinds::kPredictedKindFirst,
        .off_screen = OffScreenOrder::kMostRecentFirst,
        .never_shown = NeverShownImports::kWhenIdle,
        .idle_ms = 100,
        .display_cap = 1,
        .reply_thread = false,
        .formatted =
            "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=when_idle,"
            "idle_ms=100,display_cap=1,reply_thread=false",
    },
    {
        .policy = "idle_ms=0",
        .kinds = ImportKinds::kPredictedKindFirst,
        .off_screen = OffScreenOrder::kMostRecentFirst,
        .never_shown = NeverShownImports::kWhenIdle,
        .idle_ms = 0,
        .display_cap = 1,
        .reply_thread = false,
        .formatted =
            "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=when_idle,"
            "idle_ms=0,display_cap=1,reply_thread=false",
    },
    {
        .policy = "idle_ms=4294967295,display_cap=1",
        .kinds = ImportKinds::kPredictedKindFirst,
        .off_screen = OffScreenOrder::kMostRecentFirst,
        .never_shown = NeverShownImports::kWhenIdle,
        .idle_ms = 4294967295,
        .display_cap = 1,
        .reply_thread = false,
        .formatted =
            "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=when_idle,"
            "idle_ms=4294967295,display_cap=1,reply_thread=false",
    },
    {
        .policy = "kinds=predicted_kind_first,off_screen=least_recent_first,never_shown=when_idle,"
                  "idle_ms=4294967295,display_cap=4294967295,reply_thread=false",
        .kinds = ImportKinds::kPredictedKindFirst,
        .off_screen = OffScreenOrder::kLeastRecentFirst,
        .never_shown = NeverShownImports::kWhenIdle,
        .idle_ms = 4294967295,
        .display_cap = 4294967295,
        .reply_thread = false,
        .formatted =
            "kinds=predicted_kind_first,off_screen=least_recent_first,never_shown=when_idle,"
            "idle_ms=4294967295,display_cap=4294967295,reply_thread=false",
    },
};
// LINT.ThenChange(/src/lib/assembly/platform_configuration/src/subsystems/ui.rs:policy_test_cases)

TEST(ParseImageImportPolicyTest, ParsesAllSupportedOverrides) {
  for (const PolicyTestCase& test_case : kPolicyTestCases) {
    SCOPED_TRACE(test_case.policy);

    ImageImporterImpl::Config cfg;
    ParseImageImportPolicy(test_case.policy, cfg);
    EXPECT_EQ(cfg.import_kinds, test_case.kinds);
    EXPECT_EQ(cfg.off_screen_order, test_case.off_screen);
    EXPECT_EQ(cfg.never_shown_imports, test_case.never_shown);
    EXPECT_EQ(cfg.idle_after, zx::msec(test_case.idle_ms));
    EXPECT_EQ(cfg.display_import_cap, test_case.display_cap);
    EXPECT_EQ(cfg.display_reply_thread, test_case.reply_thread);

    const std::string formatted = FormatImageImportPolicy(cfg);
    EXPECT_EQ(formatted, test_case.formatted);

    ImageImporterImpl::Config round_trip;
    ParseImageImportPolicy(formatted, round_trip);
    EXPECT_EQ(FormatImageImportPolicy(round_trip), formatted);
  }

  // Also check partial overrides onto a non-default `Config` and non-canonical key order.
  ImageImporterImpl::Config cfg;
  ParseImageImportPolicy(
      "kinds=concurrent,off_screen=least_recent_first,never_shown=when_free,"
      "idle_ms=250,display_cap=3,reply_thread=true",
      cfg);
  ParseImageImportPolicy(
      "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=never,"
      "idle_ms=0,reply_thread=false",
      cfg);
  EXPECT_EQ(FormatImageImportPolicy(cfg),
            "kinds=predicted_kind_first,off_screen=most_recent_first,never_shown=never,"
            "idle_ms=0,display_cap=3,reply_thread=false");

  ParseImageImportPolicy("display_cap=1,idle_ms=4294967295", cfg);
  EXPECT_EQ(cfg.display_import_cap, 1u);
  EXPECT_EQ(cfg.idle_after, zx::msec(4294967295));
}

TEST(ParseImageImportPolicyTest, RejectsMalformedOrUnknownOverrides) {
  struct InvalidCase {
    std::string_view policy;
    std::string_view error;
  };
  static constexpr InvalidCase kInvalidCases[] = {
      {.policy = "timing=eager", .error = "Unknown key"},
      {.policy = "kinds=x", .error = "Unknown kinds"},
      {.policy = "kinds=bogus", .error = "Unknown kinds"},
      {.policy = "off_screen=x", .error = "Unknown off_screen"},
      {.policy = "off_screen=bogus", .error = "Unknown off_screen"},
      {.policy = "never_shown=x", .error = "Unknown never_shown"},
      {.policy = "never_shown=bogus", .error = "Unknown never_shown"},
      {.policy = "predictor=last_frame_content", .error = "Unknown key"},
      {.policy = "reply_thread=x", .error = "Unknown reply_thread"},
      {.policy = "reply_thread=bogus", .error = "Unknown reply_thread"},
      {.policy = "display_cap=0", .error = "must be >= 1"},
      {.policy = "idle_ms=+5", .error = "Invalid uint32"},
      {.policy = "idle_ms=abc", .error = "Invalid uint32"},
      {.policy = "idle_ms=4294967296", .error = "Invalid uint32"},
      {.policy = "display_cap=4294967296", .error = "Invalid uint32"},
      {.policy = "kinds=concurrent,", .error = "Empty token in image_import_policy:"},
      {.policy = "kinds", .error = "Malformed"},
      {.policy = "=concurrent", .error = "Malformed"},
      {.policy = "kinds=", .error = "Malformed"},
      {.policy = "unknown_key=1", .error = "Unknown key"},
      {.policy = "kinds=concurrent,kinds=concurrent", .error = "Duplicate key"},
      {.policy = "idle_ms=01", .error = "Invalid uint32"},
      {.policy = "idle_ms=10ms", .error = "Invalid uint32"},
  };

  for (const auto& tc : kInvalidCases) {
    SCOPED_TRACE(tc.policy);
    ImageImporterImpl::Config cfg;
    auto r = TryParseImageImportPolicy(tc.policy, cfg);
    ASSERT_TRUE(r.is_error());
    EXPECT_THAT(r.error_value(), testing::HasSubstr(tc.error));
  }
}

TEST(ParseImageImportPolicyDeathTest, AbortsOnInvalidPolicy) {
  ImageImporterImpl::Config cfg;
  EXPECT_DEATH(ParseImageImportPolicy("kinds=bogus", cfg), "Unknown kinds");
}

TEST_F(ImageImporterImplTest, PerBufferBytesPropagatesSysmemRawVmoSize) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  // Sysmem's `raw_vmo_size` can exceed `size_bytes` both from page rounding (e.g. 64-byte 1x1 RGBA
  // image backed by a full page) and from driver `pad_*` padding (such as Lavapipe's block
  // padding). Both `ImportedCollection::per_buffer_bytes()` and `Renderer::CreateGpuImage()` must
  // receive `raw_vmo_size` directly.
  std::atomic<uint64_t> renderer_per_buffer_bytes{0};
  renderer_->SetCreateGpuImageHook([&](ControllableRenderer& r,
                                       const allocation::ImageMetadata& meta,
                                       uint64_t per_buffer_bytes) {
    renderer_per_buffer_bytes.store(per_buffer_bytes);
    return r.MakeTrackedImage(meta.identifier);
  });

  const uint64_t page_size = zx_system_get_page_size();
  for (const uint64_t raw_vmo_size : {page_size, 4 * page_size}) {
    SCOPED_TRACE(raw_vmo_size);
    renderer_per_buffer_bytes.store(0);
    auto coll = RegisterCollection(CollectionSpec{
        .display_branch_succeeds = false,
        .buffer_count = 1,
        .size_bytes = 64,
        .raw_vmo_size = raw_vmo_size,
    });
    ASSERT_TRUE(coll.registered_ok);
    auto img =
        importer_->ImportImage(MakeMetadata(coll.id, /*vmo_index=*/0, 1, 1),
                               ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    ASSERT_NE(img, nullptr);
    RunLoopUntil([&] { return img->gpu_state() == ImportState::kReady; });
    EXPECT_EQ(img->collection()->per_buffer_bytes(), raw_vmo_size);
    EXPECT_EQ(renderer_per_buffer_bytes.load(), raw_vmo_size);
  }

  renderer_->SetCreateGpuImageHook(nullptr);
}

TEST_F(ImageImporterImplTest, InvalidAllocatedSysmemSettingsFailsCollection) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  // Representative malformed allocation reply (missing `raw_vmo_size`); individual field
  // permutations are exhaustively covered in `flatland_buffers_unittests`.
  auto coll = RegisterCollection(CollectionSpec{
      .auto_allocate = false,
      .customize_info = [](fuchsia_sysmem2::BufferCollectionInfo& info) {
        info.settings()->buffer_settings()->raw_vmo_size().reset();
      },
  });
  ASSERT_TRUE(coll.registered_ok);

  // Pre-allocation image fails with `kCollectionFailed` once malformed sysmem info arrives.
  std::optional<ImportImageError> pre_err;
  auto pre_img = importer_->ImportImage(
      MakeMetadata(coll.id, 0, 32, 32), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId, ImportImageError e) { pre_err = e; });
  fake_sysmem_->CompleteAllocation(coll.sysmem_index);
  RunLoopUntil([&] { return pre_err.has_value(); });
  EXPECT_EQ(*pre_err, ImportImageError::kCollectionFailed);
  EXPECT_EQ(pre_img->display_state(), ImportState::kFailed);
  EXPECT_EQ(pre_img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(pre_img->gpu_error(), ImportImageError::kCollectionFailed);
  ASSERT_NE(pre_img->collection(), nullptr);
  EXPECT_EQ(pre_img->collection()->state(), ImportedCollection::State::kFailed);

  // Post-allocation image on the same collection immediately fails with `kCollectionFailed`.
  std::optional<ImportImageError> post_err;
  auto post_img = importer_->ImportImage(
      MakeMetadata(coll.id, 0, 32, 32), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId, ImportImageError e) { post_err = e; });
  RunLoopUntil([&] { return post_err.has_value(); });
  EXPECT_EQ(*post_err, ImportImageError::kCollectionFailed);
  EXPECT_EQ(post_img->display_state(), ImportState::kFailed);
  EXPECT_EQ(post_img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(post_img->gpu_error(), ImportImageError::kCollectionFailed);

  const auto root = ReadInspectRoot();
  const auto* node = root.GetByPath({"image_import"});
  ASSERT_NE(node, nullptr);
  EXPECT_EQ(GetInspectUint(*node, "collection_allocations_failed"), 1u);
  EXPECT_EQ(GetInspectUint(*node, "image_imports_rejected"), 2u);
}

TEST_F(ImageImporterImplTest, ValidateImageEnforcesSysmemConstraintsAndSizeBytes) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  const uint64_t page_size = zx_system_get_page_size();

  // 1. Dimensions that fit within `max_size` and page-rounded `raw_vmo_size` (4096) but exceed
  // `buffer_settings.size_bytes` (1024) are rejected on both post-allocation and pre-allocation
  // paths, while dimensions fitting in `size_bytes` succeed.
  {
    auto coll = RegisterCollection(CollectionSpec{
        .buffer_count = 2,
        .size_bytes = 1024,
        .raw_vmo_size = page_size,
        .max_size = {64, 64},
    });
    ASSERT_TRUE(coll.registered_ok);

    // 32x32 RGBA = 4096 bytes <= `raw_vmo_size`, but > `size_bytes` (1024).
    std::optional<ImportImageError> err;
    auto oversized = importer_->ImportImage(
        MakeMetadata(coll.id, 0, 32, 32), ImageReadinessPolicy::kWaitForImports, reply_holder_,
        [&](allocation::GlobalImageId, ImportImageError e) { err = e; });
    RunLoopUntil([&] { return err.has_value(); });
    EXPECT_EQ(*err, ImportImageError::kImageTooLarge);
    EXPECT_EQ(oversized->gpu_error(), ImportImageError::kImageTooLarge);

    // Out-of-bounds `vmo_index` takes precedence over `kImageTooLarge`.
    std::optional<ImportImageError> vmo_err;
    auto bad_vmo = importer_->ImportImage(
        MakeMetadata(coll.id, /*vmo_index=*/2, 32, 32), ImageReadinessPolicy::kWaitForImports,
        reply_holder_, [&](allocation::GlobalImageId, ImportImageError e) { vmo_err = e; });
    RunLoopUntil([&] { return vmo_err.has_value(); });
    EXPECT_EQ(*vmo_err, ImportImageError::kInvalidVmoIndex);
    EXPECT_EQ(bad_vmo->gpu_error(), ImportImageError::kInvalidVmoIndex);

    // Out-of-bounds `vmo_index` also takes precedence over zero dimensions (`kZeroDimensions`).
    std::optional<ImportImageError> zero_dim_vmo_err;
    auto bad_vmo_zero_dim = importer_->ImportImage(
        MakeMetadata(coll.id, /*vmo_index=*/2, 0, 32), ImageReadinessPolicy::kWaitForImports,
        reply_holder_,
        [&](allocation::GlobalImageId, ImportImageError e) { zero_dim_vmo_err = e; });
    RunLoopUntil([&] { return zero_dim_vmo_err.has_value(); });
    EXPECT_EQ(*zero_dim_vmo_err, ImportImageError::kInvalidVmoIndex);
    EXPECT_EQ(bad_vmo_zero_dim->gpu_error(), ImportImageError::kInvalidVmoIndex);

    // 16x16 RGBA = 1024 bytes <= `size_bytes` succeeds.
    auto ok_img =
        importer_->ImportImage(MakeMetadata(coll.id, 0, 16, 16),
                               ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntil([&] { return ok_img->gpu_state() == ImportState::kReady; });
  }

  // Same `size_bytes` check on the pre-allocation path.
  {
    auto pre_coll = RegisterCollection(CollectionSpec{
        .auto_allocate = false,
        .buffer_count = 1,
        .size_bytes = 1024,
        .raw_vmo_size = page_size,
        .max_size = {64, 64},
    });
    ASSERT_TRUE(pre_coll.registered_ok);
    std::optional<ImportImageError> pre_err;
    auto pre_oversized = importer_->ImportImage(
        MakeMetadata(pre_coll.id, 0, 32, 32), ImageReadinessPolicy::kWaitForImports, reply_holder_,
        [&](allocation::GlobalImageId, ImportImageError e) { pre_err = e; });
    fake_sysmem_->CompleteAllocation(pre_coll.sysmem_index);
    RunLoopUntil([&] { return pre_err.has_value(); });
    EXPECT_EQ(*pre_err, ImportImageError::kImageTooLarge);
    EXPECT_EQ(pre_oversized->gpu_error(), ImportImageError::kImageTooLarge);
  }

  // 2. Unsupported pixel format fails collection allocation and rejects image import with
  // `kCollectionFailed`.
  {
    auto coll = RegisterCollection(CollectionSpec{
        .display_branch_succeeds = false,
        .size_bytes = 65536,
        .pixel_format = fuchsia_images2::PixelFormat::kMjpeg,
    });
    ASSERT_TRUE(coll.registered_ok);
    std::optional<ImportImageError> err;
    auto bad = importer_->ImportImage(
        MakeMetadata(coll.id, 0, 16, 16), ImageReadinessPolicy::kWaitForImports, reply_holder_,
        [&](allocation::GlobalImageId, ImportImageError e) { err = e; });
    RunLoopUntil([&] { return err.has_value(); });
    EXPECT_EQ(*err, ImportImageError::kCollectionFailed);
    EXPECT_EQ(bad->gpu_error(), ImportImageError::kCollectionFailed);
    ASSERT_NE(bad->collection(), nullptr);
    EXPECT_EQ(bad->collection()->state(), ImportedCollection::State::kFailed);
  }
}

TEST_F(ImageImporterImplTest, AllocationReplyClosesVmoBufferHandlesImmediately) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  constexpr uint32_t kBufferCount = 2;
  const uint64_t page_size = zx_system_get_page_size();
  struct SentHandles {
    std::array<zx::vmo, kBufferCount> child_vmos;
    std::array<zx::eventpair, kBufferCount> peer_eps;
  };
  auto sent = std::make_shared<SentHandles>();
  std::array<zx::vmo, kBufferCount> parent_vmos;
  std::array<zx::eventpair, kBufferCount> local_eps;
  for (uint32_t i = 0; i < kBufferCount; ++i) {
    ASSERT_EQ(zx::vmo::create(page_size, 0, &parent_vmos[i]), ZX_OK);
    ASSERT_EQ(parent_vmos[i].create_child(ZX_VMO_CHILD_SLICE, 0, page_size, &sent->child_vmos[i]),
              ZX_OK);
    ASSERT_EQ(zx::eventpair::create(0, &local_eps[i], &sent->peer_eps[i]), ZX_OK);
  }

  auto coll = RegisterCollection(CollectionSpec{
      .display_branch_succeeds = false,
      .buffer_count = kBufferCount,
      .size_bytes = page_size,
      .raw_vmo_size = page_size,
      .customize_info = [sent, kBufferCount](fuchsia_sysmem2::BufferCollectionInfo& info) {
        ASSERT_EQ(info.buffers()->size(), kBufferCount);
        for (uint32_t i = 0; i < kBufferCount; ++i) {
          info.buffers()->at(i).vmo(std::move(sent->child_vmos[i]));
          info.buffers()->at(i).close_weak_asap(std::move(sent->peer_eps[i]));
        }
      },
  });
  ASSERT_TRUE(coll.registered_ok);

  // Keep the collection and an imported image alive while verifying that both `vmo` and
  // `close_weak_asap` handles across every buffer entry were closed immediately upon reply.
  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0, 16, 16),
                                    ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ASSERT_NE(img, nullptr);
  RunLoopUntil([&] { return img->gpu_state() == ImportState::kReady; });

  for (uint32_t i = 0; i < kBufferCount; ++i) {
    SCOPED_TRACE(::testing::Message() << "buffer_index=" << i);
    EXPECT_EQ(local_eps[i].wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), nullptr),
              ZX_OK);
    EXPECT_EQ(parent_vmos[i].wait_one(ZX_VMO_ZERO_CHILDREN, zx::time::infinite_past(), nullptr),
              ZX_OK);
  }
}

TEST_F(ImageImporterImplTest, CollectionRegistrationAllocationAndSysmemReleaseMatrix) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);
  EXPECT_TRUE(importer_->SupportsDirectToDisplay());

  // 1. Display-capable collection with Y-tiled modifier -> tiling 2, both sysmem clients released.
  constexpr uint64_t kDispCollBytes = 512u * 512u * 4u;
  auto disp_coll = RegisterCollection(CollectionSpec{
      .buffer_count = 3,
      .size_bytes = kDispCollBytes,
      .modifier = fuchsia_images2::PixelFormatModifier::kIntelI915YTiled,
      .min_size = {16, 16},
      .max_size = {512, 512},
      .bytes_per_row_divisor = 128,
  });
  ASSERT_TRUE(disp_coll.registered_ok);
  const auto disp_stats = fake_sysmem_->GetStats(disp_coll.sysmem_index);
  EXPECT_EQ(disp_stats.token_groups_created, 1u);
  EXPECT_EQ(disp_stats.root_collections_bound, 1u);
  EXPECT_EQ(disp_stats.display_collections_bound, 1u);
  EXPECT_EQ(disp_stats.display_syncs, 1u);
  EXPECT_EQ(disp_stats.root_syncs, 0u);

  auto img = importer_->ImportImage(MakeMetadata(disp_coll.id, /*vmo_index=*/1, 64, 64),
                                    ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ASSERT_NE(img, nullptr);
  ASSERT_NE(img->collection(), nullptr);
  EXPECT_EQ(img->collection()->state(), ImportedCollection::State::kDisplayCapable);
  EXPECT_EQ(img->collection()->tiling_type(), 2u);
  EXPECT_EQ(img->collection()->per_buffer_bytes(), kDispCollBytes);
  RunLoopUntil([&] {
    return img->display_state() == ImportState::kReady && img->gpu_state() == ImportState::kReady;
  });
  EXPECT_EQ(img->tiling_type(), 2u);

  // 2. Display branch pruned -> `kGpuOnly` (`ImportState::kUnsupported` on display).
  auto gpu_only_coll = RegisterCollection(CollectionSpec{
      .display_branch_succeeds = false,
      .buffer_count = 2,
      .size_bytes = 4096,
  });
  ASSERT_TRUE(gpu_only_coll.registered_ok);

  auto gpu_img =
      importer_->ImportImage(MakeMetadata(gpu_only_coll.id, 0, 32, 32),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] { return gpu_img->gpu_state() == ImportState::kReady; });
  EXPECT_EQ(gpu_img->display_state(), ImportState::kUnsupported);
  EXPECT_EQ(gpu_img->collection()->state(), ImportedCollection::State::kGpuOnly);

  // 3. Sysmem allocation failure -> `kFailed` and `on_failure(kCollectionFailed)`.
  auto failed_coll = RegisterCollection(CollectionSpec{
      .auto_allocate = false,
      .allocation_succeeds = false,
  });
  ASSERT_TRUE(failed_coll.registered_ok);
  std::optional<allocation::GlobalImageId> pre_alloc_got_id;
  std::optional<ImportImageError> pre_alloc_err;
  auto waiting_img = importer_->ImportImage(
      MakeMetadata(failed_coll.id, 0, 32, 32), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId got_id, ImportImageError e) {
        pre_alloc_got_id = got_id;
        pre_alloc_err = e;
      });
  ImportedImage* wait_arr[] = {waiting_img.get()};
  zx::event wait_ev = importer_->SignalWhenReady(wait_arr);
  ASSERT_TRUE(wait_ev.is_valid());

  fake_sysmem_->CompleteAllocation(failed_coll.sysmem_index);
  RunLoopUntil([&] { return pre_alloc_err.has_value(); });
  ASSERT_TRUE(pre_alloc_got_id.has_value());
  EXPECT_NE(*pre_alloc_got_id, allocation::kInvalidImageId);
  EXPECT_EQ(*pre_alloc_got_id, waiting_img->id());
  EXPECT_EQ(*pre_alloc_err, ImportImageError::kCollectionFailed);
  EXPECT_EQ(waiting_img->display_state(), ImportState::kFailed);
  EXPECT_EQ(waiting_img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(wait_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);

  // Importing onto a collection whose allocation already failed immediately fails with
  // `kCollectionFailed`.
  std::optional<allocation::GlobalImageId> post_fail_got_id;
  std::optional<ImportImageError> post_fail_coll_err;
  auto post_fail_img = importer_->ImportImage(
      MakeMetadata(failed_coll.id, 0, 32, 32), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId got_id, ImportImageError e) {
        post_fail_got_id = got_id;
        post_fail_coll_err = e;
      });
  RunLoopUntil([&] { return post_fail_coll_err.has_value(); });
  ASSERT_TRUE(post_fail_got_id.has_value());
  EXPECT_NE(*post_fail_got_id, allocation::kInvalidImageId);
  EXPECT_EQ(*post_fail_got_id, post_fail_img->id());
  EXPECT_EQ(*post_fail_coll_err, ImportImageError::kCollectionFailed);
  EXPECT_EQ(post_fail_img->display_state(), ImportState::kFailed);
  EXPECT_EQ(post_fail_img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(post_fail_img->gpu_error(), ImportImageError::kCollectionFailed);

  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "collection_allocations_failed"), 1u);
    EXPECT_EQ(GetInspectUint(*node, "image_imports_rejected"), 2u);
  }

  // 4. Validation failures (`kUnknownCollection`, `kInvalidVmoIndex`, all 6 `kImageTooLarge`
  // dimension clauses, boundary acceptance at `min_size` / `max_size`, and pre-allocation bounds
  // failure).
  std::optional<ImportImageError> unknown_err;
  auto bad_coll_img = importer_->ImportImage(
      MakeMetadata(999999, 0, 32, 32), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId, ImportImageError e) { unknown_err = e; });
  RunLoopUntil([&] { return unknown_err.has_value(); });
  EXPECT_EQ(*unknown_err, ImportImageError::kUnknownCollection);
  (void)bad_coll_img;

  std::optional<ImportImageError> vmo_err;
  auto bad_vmo_img = importer_->ImportImage(
      MakeMetadata(disp_coll.id, /*vmo_index=*/3, 32, 32), ImageReadinessPolicy::kWaitForImports,
      reply_holder_, [&](allocation::GlobalImageId, ImportImageError e) { vmo_err = e; });
  RunLoopUntil([&] { return vmo_err.has_value(); });
  EXPECT_EQ(*vmo_err, ImportImageError::kInvalidVmoIndex);
  (void)bad_vmo_img;

  const std::pair<uint32_t, uint32_t> rejected_sizes[] = {
      {0, 64},     // zero width
      {64, 0},     // zero height
      {8, 64},     // width below `min_size` (16)
      {64, 8},     // height below `min_size` (16)
      {1024, 64},  // width above `max_size` (512)
      {64, 1024},  // height above `max_size` (512)
  };
  for (const auto& [w, h] : rejected_sizes) {
    SCOPED_TRACE(::testing::Message() << "size=" << w << "x" << h);
    std::optional<ImportImageError> bounds_err;
    auto bad_size_img = importer_->ImportImage(
        MakeMetadata(disp_coll.id, 0, w, h), ImageReadinessPolicy::kWaitForImports, reply_holder_,
        [&](allocation::GlobalImageId, ImportImageError e) { bounds_err = e; });
    RunLoopUntil([&] { return bounds_err.has_value(); });
    EXPECT_EQ(*bounds_err, ImportImageError::kImageTooLarge);
    EXPECT_EQ(bad_size_img->gpu_error(), ImportImageError::kImageTooLarge);
  }

  for (const auto& [w, h] : std::array<std::pair<uint32_t, uint32_t>, 2>{{{16, 16}, {512, 512}}}) {
    SCOPED_TRACE(::testing::Message() << "boundary_size=" << w << "x" << h);
    auto ok_img =
        importer_->ImportImage(MakeMetadata(disp_coll.id, 0, w, h),
                               ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntil([&] {
      return ok_img->display_state() == ImportState::kReady &&
             ok_img->gpu_state() == ImportState::kReady;
    });
  }

  auto pre_bounds_coll = RegisterCollection(CollectionSpec{
      .auto_allocate = false,
      .min_size = {16, 16},
      .max_size = {512, 512},
  });
  ASSERT_TRUE(pre_bounds_coll.registered_ok);
  std::optional<ImportImageError> pre_bounds_err;
  auto pre_bounds_img = importer_->ImportImage(
      MakeMetadata(pre_bounds_coll.id, 0, /*width=*/1024, /*height=*/64),
      ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId, ImportImageError e) { pre_bounds_err = e; });
  fake_sysmem_->CompleteAllocation(pre_bounds_coll.sysmem_index);
  RunLoopUntil([&] { return pre_bounds_err.has_value(); });
  EXPECT_EQ(*pre_bounds_err, ImportImageError::kImageTooLarge);
  EXPECT_EQ(pre_bounds_img->gpu_error(), ImportImageError::kImageTooLarge);

  // Dimensions exceeding `INT32_MAX` (both width and height) are rejected with `kImageTooLarge`
  // even when sysmem `max_size`, `max_width_times_height`, `max_bytes_per_row`, and `size_bytes`
  // would all accept the image.
  auto huge_max_coll = RegisterCollection(CollectionSpec{
      .size_bytes = uint64_t{0x80000000u},
      .pixel_format = fuchsia_images2::PixelFormat::kR8,
      .min_size = {1, 1},
      .max_size = {UINT32_MAX, UINT32_MAX},
  });
  ASSERT_TRUE(huge_max_coll.registered_ok);
  for (const auto& [w, h] :
       std::array<std::pair<uint32_t, uint32_t>, 2>{{{0x80000000u, 1}, {1, 0x80000000u}}}) {
    SCOPED_TRACE(::testing::Message() << "int32_overflow=" << w << "x" << h);
    std::optional<ImportImageError> int32_overflow_err;
    auto int32_overflow_img = importer_->ImportImage(
        MakeMetadata(huge_max_coll.id, 0, w, h), ImageReadinessPolicy::kWaitForImports,
        reply_holder_,
        [&](allocation::GlobalImageId, ImportImageError e) { int32_overflow_err = e; });
    RunLoopUntil([&] { return int32_overflow_err.has_value(); });
    EXPECT_EQ(*int32_overflow_err, ImportImageError::kImageTooLarge);
    EXPECT_EQ(int32_overflow_img->gpu_error(), ImportImageError::kImageTooLarge);
  }
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "image_imports_rejected"), 13u);
  }

  // 5. Tearing down an unallocated (`kRegistered`) collection sends sysmem `Release()`.
  auto unallocated_coll = RegisterCollection(CollectionSpec{.auto_allocate = false});
  ASSERT_TRUE(unallocated_coll.registered_ok);
  importer_->ReleaseBufferCollection(unallocated_coll.id,
                                     allocation::BufferCollectionUsage::kClientImage);
  RunLoopUntil([&] {
    const auto s = fake_sysmem_->GetStats(unallocated_coll.sysmem_index);
    return s.root_releases == 1u && s.display_releases == 1u;
  });
}

TEST_F(ImageImporterImplTest, CollectionRegistrationErrorAndCancelPaths) {
  // 1. `CreateGpuCollection()` failure with `enable_direct_to_display == false`.
  {
    ImageImporterImpl::Config no_disp_cfg;
    no_disp_cfg.enable_direct_to_display = false;
    CreateImporter(no_disp_cfg);
    renderer_->set_fail_create_collection(true);

    auto res = RegisterCollection();
    EXPECT_FALSE(res.registered_ok);
    EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
    RunLoopUntil([&] { return fake_sysmem_->GetStats(res.sysmem_index).root_releases == 1u; });
    renderer_->set_fail_create_collection(false);
  }

  ImageImporterImpl::Config cfg;
  CreateImporter(cfg);

  // 2. `CreateGpuCollection()` failure with `enable_direct_to_display == true`: the promise stays
  // pending until the coordinator's `ImportBufferCollection()` replies, releases the coordinator
  // collection, and leaves the `collection_id` reusable.
  const auto reused_id = allocation::GenerateUniqueBufferCollectionId();
  {
    renderer_->set_fail_create_collection(true);
    libsync::Completion import_coll_entered;
    libsync::Completion allow_import_coll_reply;
    mock_coordinator_->set_import_buffer_collection_fn(
        [&](display::WireBufferCollectionId,
            fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
          if (token.is_valid()) {
            auto st = fidl::WireCall(token)->Release();
            (void)st;
          }
          import_coll_entered.Signal();
          allow_import_coll_reply.Wait();
        });

    auto [sysmem_idx, token] = fake_sysmem_->CreateRootToken();
    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(reused_id, sysmem_allocator_, std::move(token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));

    RunLoopUntil([&] { return import_coll_entered.signaled(); });
    RunLoopUntilIdle();
    EXPECT_FALSE(ok.has_value());

    allow_import_coll_reply.Signal();
    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(sysmem_idx);
      return s.root_releases == 1u && s.display_releases == 1u &&
             mock_coordinator_->release_buffer_collection_count() == 1u;
    });
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);

    mock_coordinator_->set_import_buffer_collection_fn(
        [](display::WireBufferCollectionId,
           fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> tok) {
          if (tok.is_valid()) {
            auto st = fidl::WireCall(tok)->Release();
            (void)st;
          }
        });
    renderer_->set_fail_create_collection(false);

    auto re_reg = RegisterCollection(CollectionSpec{}, reused_id);
    EXPECT_TRUE(re_reg.registered_ok);
  }

  // 3. Coordinator `ImportBufferCollection()` error rejects without `ReleaseBufferCollection()`.
  {
    const uint32_t rel_before = mock_coordinator_->release_buffer_collection_count();
    mock_coordinator_->set_import_buffer_collection_result(ZX_ERR_NO_MEMORY);
    auto res = RegisterCollection();
    EXPECT_FALSE(res.registered_ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(res.sysmem_index);
      return s.root_releases == 1u && s.display_releases == 1u;
    });
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), rel_before);
    mock_coordinator_->set_import_buffer_collection_result(ZX_OK);
  }

  // 4. Coordinator `SetBufferCollectionConstraints()` error releases the coordinator collection.
  {
    const uint32_t rel_before = mock_coordinator_->release_buffer_collection_count();
    mock_coordinator_->set_set_buffer_collection_constraints_result(ZX_ERR_NOT_SUPPORTED);
    auto res = RegisterCollection();
    EXPECT_FALSE(res.registered_ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(res.sysmem_index);
      return s.root_releases == 1u && s.display_releases == 1u &&
             mock_coordinator_->release_buffer_collection_count() == rel_before + 1u;
    });
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    mock_coordinator_->set_set_buffer_collection_constraints_result(ZX_OK);
  }

  // 5. Invalid token and duplicate `collection_id` are rejected immediately.
  {
    std::optional<bool> invalid_tok_ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(
                               allocation::GenerateUniqueBufferCollectionId(), sysmem_allocator_,
                               fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>{},
                               allocation::BufferCollectionUsage::kClientImage)
                           .then([&](fpromise::result<>& res) { invalid_tok_ok = res.is_ok(); }));
    RunLoopUntil([&] { return invalid_tok_ok.has_value(); });
    EXPECT_FALSE(*invalid_tok_ok);

    auto dup_res = RegisterCollection(CollectionSpec{}, reused_id);
    EXPECT_FALSE(dup_res.registered_ok);

    // Release `reused_id` (registered in subcase 2) so that subcase 7's `StopOnMain()` does not
    // also tear it down and send an extra coordinator `ReleaseBufferCollection()`.
    const uint32_t rel_before = mock_coordinator_->release_buffer_collection_count();
    importer_->ReleaseBufferCollection(reused_id, allocation::BufferCollectionUsage::kClientImage);
    RunLoopUntil(
        [&] { return mock_coordinator_->release_buffer_collection_count() == rel_before + 1u; });
  }

  // 6. `ReleaseBufferCollection()` while coordinator registration is pending cancels cleanly.
  {
    const uint32_t rel_before = mock_coordinator_->release_buffer_collection_count();
    libsync::Completion import_coll_entered;
    libsync::Completion allow_import_coll_reply;
    mock_coordinator_->set_import_buffer_collection_fn(
        [&](display::WireBufferCollectionId,
            fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
          if (token.is_valid()) {
            auto st = fidl::WireCall(token)->Release();
            (void)st;
          }
          import_coll_entered.Signal();
          allow_import_coll_reply.Wait();
        });

    const auto cancel_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, token] = fake_sysmem_->CreateRootToken();
    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(cancel_id, sysmem_allocator_, std::move(token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));

    RunLoopUntil([&] { return import_coll_entered.signaled(); });

    // A duplicate `collection_id` while the first registration is still pending in
    // `pending_registrations_` is rejected immediately, releases its token, and leaves the first
    // registration undisturbed.
    auto [dup_sysmem_idx, dup_token] = fake_sysmem_->CreateRootToken();
    std::optional<bool> dup_ok;
    exec.schedule_task(importer_
                           ->ImportBufferCollection(cancel_id, sysmem_allocator_,
                                                    std::move(dup_token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&dup_ok](fpromise::result<>& res) { dup_ok = res.is_ok(); }));
    RunLoopUntil([&] { return dup_ok.has_value(); });
    EXPECT_FALSE(*dup_ok);
    EXPECT_FALSE(ok.has_value());
    RunLoopUntil([&] { return fake_sysmem_->GetStats(dup_sysmem_idx).token_releases == 1u; });

    importer_->ReleaseBufferCollection(cancel_id, allocation::BufferCollectionUsage::kClientImage);
    allow_import_coll_reply.Signal();

    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(sysmem_idx);
      return s.root_releases == 1u && s.display_releases == 1u &&
             mock_coordinator_->release_buffer_collection_count() == rel_before + 1u;
    });
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
  }

  // 7. `StopOnMain()` while coordinator registration is pending resolves the promise as failed and
  // releases sysmem participants and the in-flight coordinator collection.
  {
    const uint32_t rel_before = mock_coordinator_->release_buffer_collection_count();
    libsync::Completion import_coll_entered;
    libsync::Completion allow_import_coll_reply;
    mock_coordinator_->set_import_buffer_collection_fn(
        [&](display::WireBufferCollectionId,
            fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
          if (token.is_valid()) {
            auto st = fidl::WireCall(token)->Release();
            (void)st;
          }
          import_coll_entered.Signal();
          allow_import_coll_reply.Wait();
        });

    const auto stop_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, token] = fake_sysmem_->CreateRootToken();
    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(stop_id, sysmem_allocator_, std::move(token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));

    RunLoopUntil([&] { return import_coll_entered.signaled(); });
    importer_->StopOnMain();
    allow_import_coll_reply.Signal();

    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(sysmem_idx);
      return s.root_releases == 1u && s.display_releases == 1u &&
             mock_coordinator_->release_buffer_collection_count() == rel_before + 1u;
    });
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
  }

  // Recreate a live importer after subcase 7's `StopOnMain()` so subcases 8-11 exercise
  // active registration failure paths.
  CreateImporter(cfg);

  auto sync_coord_loop = [&] {
    if (coord_loop_) {
      libsync::Completion synced;
      async::PostTask(coord_loop_->dispatcher(), [&synced] { synced.Signal(); });
      synced.Wait();
    }
  };

  // 8. Async `Sync()` failure with `enable_direct_to_display == true` releases `empty_child`,
  // `parent_token`, `gpu_token`, and `display_check_token`, rejects without calling the renderer
  // or display coordinator, and leaves `collection_id` reusable.
  {
    sync_coord_loop();
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();
    const uint32_t coord_imports_before = mock_coordinator_->import_buffer_collection_count();
    const uint32_t coord_releases_before = mock_coordinator_->release_buffer_collection_count();

    fake_sysmem_->SetFailSyncIndex(0);
    auto res = RegisterCollection();
    EXPECT_FALSE(res.registered_ok);
    RunLoopUntil([&] { return fake_sysmem_->GetStats(res.sysmem_index).token_releases == 4u; });
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
    sync_coord_loop();
    EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
    EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    fake_sysmem_->ResetFailureInjections();

    // Abandoned `collection_id` must be erased from `pending_registrations_` and remain reusable.
    auto re_reg = RegisterCollection(CollectionSpec{}, res.id);
    EXPECT_TRUE(re_reg.registered_ok);
  }

  // 9. Async `Sync()` failure with `enable_direct_to_display == false` releases `gpu_token` and
  // rejects without calling the renderer.
  {
    ImageImporterImpl::Config no_disp_cfg;
    no_disp_cfg.enable_direct_to_display = false;
    CreateImporter(no_disp_cfg);
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();

    fake_sysmem_->SetFailSyncIndex(0);
    auto res = RegisterCollection();
    EXPECT_FALSE(res.registered_ok);
    RunLoopUntil([&] { return fake_sysmem_->GetStats(res.sysmem_index).token_releases == 1u; });
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
    fake_sysmem_->ResetFailureInjections();
    CreateImporter(cfg);
  }

  // 10. Synchronous `BindEmptyConstraintsParticipant()` failure on first call (display
  // participant, triggered by passing a local `Allocator` client with `ZX_RIGHT_WRITE` stripped
  // while keeping its server end alive) rejects, releases all 4 remaining tokens (`empty_child`,
  // `child0`, `parent_token`, `gpu_token`), and never calls the renderer or display coordinator.
  {
    sync_coord_loop();
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();
    const uint32_t coord_imports_before = mock_coordinator_->import_buffer_collection_count();
    const uint32_t coord_releases_before = mock_coordinator_->release_buffer_collection_count();

    auto [alloc_client, alloc_server] = fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
    zx::channel stripped_alloc_ch;
    ASSERT_EQ(alloc_client.TakeChannel().replace(ZX_DEFAULT_CHANNEL_RIGHTS & ~ZX_RIGHT_WRITE,
                                                 &stripped_alloc_ch),
              ZX_OK);
    fidl::WireClient<fuchsia_sysmem2::Allocator> no_write_allocator(
        fidl::ClientEnd<fuchsia_sysmem2::Allocator>(std::move(stripped_alloc_ch)), dispatcher());

    const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, root_token] = fake_sysmem_->CreateRootToken();
    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(coll_id, no_write_allocator,
                                                    std::move(root_token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));
    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(sysmem_idx);
      return s.token_releases == 4u && s.display_releases == 0u && s.root_releases == 0u;
    });
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
    sync_coord_loop();
    EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
    EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    (void)alloc_server;
  }

  // 11. Synchronous `BindEmptyConstraintsParticipant()` failure on second call (allocation
  // participant, triggered by stripping `ZX_RIGHT_TRANSFER` from `parent_token` so token-method
  // calls succeed but transferring `parent_token` in `BindSharedCollection()` fails synchronously)
  // abandons the display participant (`display_releases == 1u`), releases the 3 surviving tokens
  // (`empty_child`, `child0`, `gpu_token`), and never calls the renderer or display coordinator.
  {
    sync_coord_loop();
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();
    const uint32_t coord_imports_before = mock_coordinator_->import_buffer_collection_count();
    const uint32_t coord_releases_before = mock_coordinator_->release_buffer_collection_count();

    const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, root_token] = fake_sysmem_->CreateRootToken();
    zx::channel stripped_ch;
    ASSERT_EQ(root_token.TakeChannel().replace(ZX_DEFAULT_CHANNEL_RIGHTS & ~ZX_RIGHT_TRANSFER,
                                               &stripped_ch),
              ZX_OK);
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> no_transfer_token(
        std::move(stripped_ch));

    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(coll_id, sysmem_allocator_,
                                                    std::move(no_transfer_token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));
    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(sysmem_idx);
      return s.display_releases == 1u && s.token_releases == 3u;
    });
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
    sync_coord_loop();
    EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
    EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
  }

  // 12. Synchronous `BindEmptyConstraintsParticipant()` failure with
  // `enable_direct_to_display == false` (stripping `ZX_RIGHT_TRANSFER` from the root token)
  // rejects, releases `gpu_token`, and never calls the renderer.
  {
    ImageImporterImpl::Config no_disp_cfg;
    no_disp_cfg.enable_direct_to_display = false;
    CreateImporter(no_disp_cfg);
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();

    const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, root_token] = fake_sysmem_->CreateRootToken();
    zx::channel stripped_ch;
    ASSERT_EQ(root_token.TakeChannel().replace(ZX_DEFAULT_CHANNEL_RIGHTS & ~ZX_RIGHT_TRANSFER,
                                               &stripped_ch),
              ZX_OK);
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> no_transfer_token(
        std::move(stripped_ch));

    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(coll_id, sysmem_allocator_,
                                                    std::move(no_transfer_token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));
    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(sysmem_idx);
      return s.token_releases == 1u && s.root_releases == 0u;
    });
    EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
  }
}

TEST_F(ImageImporterImplTest, AsyncSysmemSyncInFlightCancelAndErrorPaths) {
  ImageImporterImpl::Config cfg;
  CreateImporter(cfg);

  auto sync_coord_loop = [&] {
    if (coord_loop_) {
      libsync::Completion synced;
      async::PostTask(coord_loop_->dispatcher(), [&synced] { synced.Signal(); });
      synced.Wait();
    }
  };

  // 1. `DuplicateTokenAsync()` failure (triggered by stripping `ZX_RIGHT_WRITE` from the root
  // token) rejects synchronously without creating a token group or calling the renderer or
  // coordinator, in both `enable_direct_to_display` modes.
  {
    sync_coord_loop();
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();
    const uint32_t coord_imports_before = mock_coordinator_->import_buffer_collection_count();
    const uint32_t coord_releases_before = mock_coordinator_->release_buffer_collection_count();

    const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, root_token] = fake_sysmem_->CreateRootToken();
    zx::channel stripped_ch;
    ASSERT_EQ(
        root_token.TakeChannel().replace(ZX_DEFAULT_CHANNEL_RIGHTS & ~ZX_RIGHT_WRITE, &stripped_ch),
        ZX_OK);
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> no_write_token(std::move(stripped_ch));

    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(coll_id, sysmem_allocator_,
                                                    std::move(no_write_token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));
    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    EXPECT_EQ(fake_sysmem_->GetStats(sysmem_idx).token_groups_created, 0u);
    EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
    sync_coord_loop();
    EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
    EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
  }
  // Companion check with `enable_direct_to_display == false`: immediate re-registration of the
  // same `coll_id` before pumping `dispatcher()` succeeds because synchronous rejection keeps
  // `coll_id` out of `pending_registrations_`.
  {
    ImageImporterImpl::Config no_disp_cfg;
    no_disp_cfg.enable_direct_to_display = false;
    CreateImporter(no_disp_cfg);
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();

    const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, root_token] = fake_sysmem_->CreateRootToken();
    zx::channel stripped_ch;
    ASSERT_EQ(
        root_token.TakeChannel().replace(ZX_DEFAULT_CHANNEL_RIGHTS & ~ZX_RIGHT_WRITE, &stripped_ch),
        ZX_OK);
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> no_write_token(std::move(stripped_ch));

    std::optional<bool> ok;
    async::Executor exec(dispatcher());
    exec.schedule_task(importer_
                           ->ImportBufferCollection(coll_id, sysmem_allocator_,
                                                    std::move(no_write_token),
                                                    allocation::BufferCollectionUsage::kClientImage)
                           .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);

    auto re_reg = RegisterCollection(CollectionSpec{}, coll_id);
    EXPECT_TRUE(re_reg.registered_ok);
    RunLoopUntil([&] { return ok.has_value(); });
    EXPECT_FALSE(*ok);
    CreateImporter(cfg);
  }

  auto run_gated_sync_case =
      [&](fit::function<void(allocation::GlobalBufferCollectionId)> action_while_gated) {
        sync_coord_loop();
        const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();
        const uint32_t coord_imports_before = mock_coordinator_->import_buffer_collection_count();
        const uint32_t coord_releases_before = mock_coordinator_->release_buffer_collection_count();

        libsync::Completion sync_entered;
        libsync::Completion allow_sync_reply;
        fake_sysmem_->SetSyncGate(&sync_entered, &allow_sync_reply);

        const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
        auto [sysmem_idx, token] = fake_sysmem_->CreateRootToken();
        std::optional<bool> ok;
        async::Executor exec(dispatcher());
        exec.schedule_task(
            importer_
                ->ImportBufferCollection(coll_id, sysmem_allocator_, std::move(token),
                                         allocation::BufferCollectionUsage::kClientImage)
                .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));

        sync_entered.Wait();
        RunLoopUntilIdle();
        EXPECT_FALSE(ok.has_value());
        EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
        sync_coord_loop();
        EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
        EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
        EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);

        action_while_gated(coll_id);
        allow_sync_reply.Signal();

        RunLoopUntil([&] { return ok.has_value(); });
        EXPECT_FALSE(*ok);
        RunLoopUntil([&] { return fake_sysmem_->GetStats(sysmem_idx).token_releases == 5u; });
        EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
        EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
        if (coord_loop_) {
          sync_coord_loop();
          EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
          EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
          EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
        }
        fake_sysmem_->ResetFailureInjections();
      };

  // 2. `ReleaseBufferCollection()` while async `Sync()` is in flight marks `released_by_allocator`,
  // abandons cleanly when `Sync()` replies, and releases all 5 tokens (`empty_child`, `child0`,
  // `parent_token`, `gpu_token`, `display_check_token`).
  run_gated_sync_case([&](allocation::GlobalBufferCollectionId coll_id) {
    importer_->ReleaseBufferCollection(coll_id, allocation::BufferCollectionUsage::kClientImage);
  });

  // 3. `StopOnMain()` while async `Sync()` is in flight cancels the pending registration, resolves
  // the promise as failed, and releases all 5 tokens cleanly.
  run_gated_sync_case([&](allocation::GlobalBufferCollectionId) { importer_->StopOnMain(); });

  // 4. Coordinator peer-closure while async `Sync()` is in flight (with
  // `display_reply_thread == false`) abandons cleanly on `Sync()` reply and releases all 5 tokens.
  CreateImporter(cfg);
  run_gated_sync_case([&](allocation::GlobalBufferCollectionId) {
    coord_loop_->Shutdown();
    coord_loop_.reset();
    mock_coordinator_.reset();
    RunLoopUntilIdle();
  });

  // 5. Dropping the returned promise and destroying the caller's `sysmem_allocator` while async
  // `Sync()` is in flight abandons cleanly on `Sync()` reply without dereferencing the destroyed
  // allocator and releases all 5 tokens.
  {
    CreateImporter(cfg);
    sync_coord_loop();
    const uint32_t gpu_calls_before = renderer_->create_gpu_collection_calls();
    const uint32_t coord_imports_before = mock_coordinator_->import_buffer_collection_count();
    const uint32_t coord_releases_before = mock_coordinator_->release_buffer_collection_count();

    libsync::Completion sync_entered;
    libsync::Completion allow_sync_reply;
    fake_sysmem_->SetSyncGate(&sync_entered, &allow_sync_reply);

    const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, token] = fake_sysmem_->CreateRootToken();
    {
      auto local_allocator = fake_sysmem_->ConnectAllocator(dispatcher());
      auto promise =
          importer_->ImportBufferCollection(coll_id, local_allocator, std::move(token),
                                            allocation::BufferCollectionUsage::kClientImage);
      sync_entered.Wait();
      RunLoopUntilIdle();
      EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
      sync_coord_loop();
      EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
      EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
      EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
      // Exiting this scope drops `promise` (canceling `pending.completer`) and destroys
      // `local_allocator` before `Sync()` replies.
    }
    allow_sync_reply.Signal();

    RunLoopUntil([&] { return fake_sysmem_->GetStats(sysmem_idx).token_releases == 5u; });
    EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
    EXPECT_EQ(renderer_->create_gpu_collection_calls(), gpu_calls_before);
    sync_coord_loop();
    EXPECT_EQ(mock_coordinator_->import_buffer_collection_count(), coord_imports_before);
    EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), coord_releases_before);
    EXPECT_EQ(mock_coordinator_->illegal_action_count(), 0u);
    fake_sysmem_->ResetFailureInjections();
  }
}

TEST_F(ImageImporterImplTest, DeferredCollectionTeardownWaitsForLastLiveImage) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
  ASSERT_TRUE(coll.registered_ok);

  auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 0),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto img2 = importer_->ImportImage(MakeMetadata(coll.id, 1),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] {
    return img1->display_state() == ImportState::kReady &&
           img1->gpu_state() == ImportState::kReady &&
           img2->display_state() == ImportState::kReady && img2->gpu_state() == ImportState::kReady;
  });

  importer_->ReleaseBufferCollection(coll.id, allocation::BufferCollectionUsage::kClientImage);
  RunLoopUntilIdle();
  EXPECT_EQ(renderer_->live_gpu_collections(), 1u);
  EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), 0u);

  importer_->ReleaseImage(img1);
  RunLoopUntil([&] {
    return img1->display_state() == ImportState::kReleased &&
           img1->gpu_state() == ImportState::kReleased;
  });
  RunLoopUntilIdle();
  EXPECT_EQ(renderer_->live_gpu_collections(), 1u);
  EXPECT_EQ(mock_coordinator_->release_buffer_collection_count(), 0u);

  importer_->ReleaseImage(img2);
  RunLoopUntil([&] {
    return img2->display_state() == ImportState::kReleased &&
           img2->gpu_state() == ImportState::kReleased;
  });
  RunLoopUntil([&] { return mock_coordinator_->release_buffer_collection_count() == 1u; });
  EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
}

TEST_F(ImageImporterImplTest, GpuImportFailureOnLiveImageFiresCallbackAndIncrementsInspect) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
  ASSERT_TRUE(coll.registered_ok);

  libsync::Completion hook_called;
  libsync::Completion allow_hook_finish;
  renderer_->SetCreateGpuImageHook(
      [&](ControllableRenderer&, const allocation::ImageMetadata&,
          uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
        hook_called.Signal();
        allow_hook_finish.Wait();
        return fit::error(ImportImageError::kGpuImportFailed);
      });

  std::optional<allocation::GlobalImageId> wait_got_id;
  std::optional<ImportImageError> wait_err;
  bool wait_cb_on_main = false;
  auto wait_img = importer_->ImportImage(
      MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId got_id, ImportImageError err) {
        wait_cb_on_main = utils::IsOnMainThread();
        wait_got_id = got_id;
        wait_err = err;
      });
  ImportedImage* wait_arr[] = {wait_img.get()};
  zx::event wait_ev = importer_->SignalWhenReady(wait_arr);
  ASSERT_TRUE(wait_ev.is_valid());

  allow_hook_finish.Signal();
  RunLoopUntil([&] { return wait_err.has_value(); });
  EXPECT_TRUE(wait_cb_on_main);
  ASSERT_TRUE(wait_got_id.has_value());
  EXPECT_NE(*wait_got_id, allocation::kInvalidImageId);
  EXPECT_EQ(*wait_got_id, wait_img->id());
  EXPECT_EQ(*wait_err, ImportImageError::kGpuImportFailed);
  EXPECT_EQ(wait_img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(wait_img->gpu_error(), ImportImageError::kGpuImportFailed);
  EXPECT_EQ(wait_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "gpu_imports_failed"), 1u);
  }

  std::optional<ImportImageError> opt_err;
  bool opt_cb_on_main = false;
  auto opt_img =
      importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                             reply_holder_, [&](allocation::GlobalImageId, ImportImageError err) {
                               opt_cb_on_main = utils::IsOnMainThread();
                               opt_err = err;
                             });
  RunLoopUntil([&] { return opt_err.has_value(); });
  EXPECT_TRUE(opt_cb_on_main);
  EXPECT_EQ(*opt_err, ImportImageError::kGpuImportFailed);
  EXPECT_EQ(opt_img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(opt_img->gpu_error(), ImportImageError::kGpuImportFailed);
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "gpu_imports_failed"), 2u);
  }
}

TEST_F(ImageImporterImplTest, ImportImageAfterStopOnMainReturnsStoppedWithoutLeakingLiveImage) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection();
  ASSERT_TRUE(coll.registered_ok);

  importer_->StopOnMain();
  const auto root_before = ReadInspectRoot();
  const auto* node_before = root_before.GetByPath({"image_import"});
  ASSERT_NE(node_before, nullptr);
  const uint64_t failed_before = GetInspectUint(*node_before, "gpu_imports_failed");
  const uint64_t rejected_before = GetInspectUint(*node_before, "image_imports_rejected");

  bool callback_called = false;
  auto img = importer_->ImportImage(
      MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId, ImportImageError) { callback_called = true; });
  RunLoopUntilIdle();

  EXPECT_EQ(img->display_state(), ImportState::kFailed);
  EXPECT_EQ(img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(img->gpu_error(), ImportImageError::kStopped);
  EXPECT_FALSE(callback_called);
  const auto root_after = ReadInspectRoot();
  const auto* node_after = root_after.GetByPath({"image_import"});
  ASSERT_NE(node_after, nullptr);
  EXPECT_EQ(GetInspectUint(*node_after, "gpu_imports_failed"), failed_before);
  EXPECT_EQ(GetInspectUint(*node_after, "image_imports_rejected"), rejected_before);
  EXPECT_EQ(ImageImporterImplTestPeer::LiveImagesCount(*importer_), 0u);

  // Post-stop `ImportBufferCollection()` releases the passed token and returns an error promise;
  // post-stop `ReleaseBufferCollection()` is a safe no-op.
  auto post_stop_coll = RegisterCollection();
  EXPECT_FALSE(post_stop_coll.registered_ok);
  RunLoopUntil(
      [&] { return fake_sysmem_->GetStats(post_stop_coll.sysmem_index).token_releases == 1u; });
  importer_->ReleaseBufferCollection(coll.id, allocation::BufferCollectionUsage::kClientImage);
  RunLoopUntilIdle();
}

TEST_F(ImageImporterImplTest, DirectToDisplayDisabledSkipsTokenGroupAndCoordinator) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);
  EXPECT_FALSE(importer_->SupportsDirectToDisplay());

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2, .size_bytes = 4096});
  ASSERT_TRUE(coll.registered_ok);
  const auto stats = fake_sysmem_->GetStats(coll.sysmem_index);
  EXPECT_EQ(stats.token_groups_created, 0u);
  EXPECT_EQ(stats.display_collections_bound, 0u);
  EXPECT_EQ(stats.root_syncs, 1u);
  EXPECT_EQ(stats.display_syncs, 0u);

  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0, 32, 32),
                                    ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] { return img->gpu_state() == ImportState::kReady; });
  EXPECT_EQ(img->display_state(), ImportState::kUnsupported);
  ImportedImage* imgs[] = {img.get()};
  EXPECT_EQ(importer_->CheckDisplayStates(imgs), FrameOutcome::kGpuOnlyImage);
}

using ImageImporterImplDeathTest = ImageImporterImplTest;

TEST_F(ImageImporterImplDeathTest, ReplyLoopMatchingMainDispatcherAborts) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  EXPECT_DEATH((void)ImageImporterImpl::New(
                   cfg, dispatcher(), /*coordinator=*/nullptr, loop(), renderer_,
                   []() -> std::optional<zx::time> { return std::nullopt; },
                   inspector_.GetRoot().CreateChild("same_loop"), ""),
               "");
}
class ReplyThreadModeTest : public ImageImporterImplTest,
                            public ::testing::WithParamInterface<bool> {};

TEST_P(ReplyThreadModeTest, DisplayImportsFrameWaitFailureForgetAndPeerClosed) {
  ImageImporterImpl::Config cfg;
  cfg.display_reply_thread = GetParam();
  cfg.import_kinds = ImportKinds::kConcurrent;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 4, .size_bytes = 16384});
  ASSERT_TRUE(coll.registered_ok);

  // 1. Idle-window display + GPU import completes and steady-state `SignalWhenReady()` returns an
  // invalid event.
  auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 0, 64, 64),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] {
    return img1->display_state() == ImportState::kReady && img1->gpu_state() == ImportState::kReady;
  });
  ImportedImage* arr1[] = {img1.get()};
  EXPECT_FALSE(importer_->SignalWhenReady(arr1).is_valid());
  EXPECT_EQ(importer_->CheckDisplayStates(arr1), FrameOutcome::kDirect);
  EXPECT_EQ(importer_->PrepareForDirectToDisplay(arr1), FrameOutcome::kDirect);
  EXPECT_EQ(coordinator_->current_image_count(), 1u);

  // 2. Frame wait inside `PrepareForDirectToDisplay()` while coordinator `ImportImage()` is gated.
  libsync::Completion import_entered;
  libsync::Completion allow_import_finish;
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        import_entered.Signal();
        allow_import_finish.Wait();
      });

  // Defer idle-window display `ImportImage()` calls by setting a near wakeup so
  // `PrepareForDirectToDisplay()` makes the call for `img2` itself.
  next_wakeup_from_now_ = zx::usec(100);
  auto img2 = importer_->ImportImage(MakeMetadata(coll.id, 1, 64, 64),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(img2->display_state(), ImportState::kQueued);

  std::thread releaser([&] {
    import_entered.Wait();
    allow_import_finish.Signal();
  });
  ImportedImage* arr2[] = {img2.get()};
  EXPECT_EQ(importer_->PrepareForDirectToDisplay(arr2), FrameOutcome::kDirect);
  releaser.join();
  EXPECT_EQ(img2->display_state(), ImportState::kReady);
  next_wakeup_from_now_.reset();
  mock_coordinator_->set_import_image_fn(nullptr);

  // 3. Failed display import unregisters the image from `CoordinatorProxy`.
  const uint64_t count_before_fail = coordinator_->current_image_count();
  mock_coordinator_->set_import_image_result(ZX_ERR_NOT_SUPPORTED);
  auto img3 = importer_->ImportImage(MakeMetadata(coll.id, 2, 64, 64),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] {
    return img3->display_state() == ImportState::kFailed &&
           img3->gpu_state() == ImportState::kReady;
  });
  RunLoopUntilIdle();
  ImportedImage* arr3[] = {img3.get()};
  EXPECT_EQ(importer_->CheckDisplayStates(arr3), FrameOutcome::kDisplayImportFailed);
  EXPECT_EQ(coordinator_->current_image_count(), count_before_fail);
  mock_coordinator_->set_import_image_result(ZX_OK);

  // 4. `ZX_CHANNEL_PEER_CLOSED` on an idle screen with an in-flight display import unblocks
  // `SignalWhenReady()` without a re-arm storm on the main loop.
  coord_loop_->Quit();
  coord_loop_->JoinThreads();

  auto img4 = importer_->ImportImage(MakeMetadata(coll.id, 3, 64, 64),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* arr4[] = {img4.get()};
  zx::event ev4 = importer_->SignalWhenReady(arr4);
  ASSERT_TRUE(ev4.is_valid());
  RunLoopUntil([&] {
    return img4->display_state() == ImportState::kImporting &&
           img4->gpu_state() == ImportState::kReady;
  });
  EXPECT_EQ(ev4.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_ERR_TIMED_OUT);

  coord_loop_->Shutdown();
  coord_loop_.reset();
  mock_coordinator_.reset();

  if (!GetParam()) {
    RunLoopUntil([&] {
      return ev4.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
    });
    // Running the loop further must not spin in an `async::Wait` re-arm storm.
    const uint64_t calls_after_close =
        ImageImporterImplTestPeer::ReplyChannelReadableCalls(*importer_);
    RunLoopUntilIdle();
    EXPECT_EQ(ImageImporterImplTestPeer::ReplyChannelReadableCalls(*importer_), calls_after_close);
  } else {
    ASSERT_EQ(ev4.wait_one(ZX_EVENT_SIGNALED, zx::deadline_after(zx::sec(5)), nullptr), ZX_OK);
  }
  EXPECT_EQ(img4->display_state(), ImportState::kFailed);

  // 5. Registering a collection after coordinator peer-close fails locally without hanging or
  // leaking a `GpuCollection` or sysmem tokens.
  const uint32_t live_gpu_colls_before = renderer_->live_gpu_collections();
  auto after_close = RegisterCollection();
  EXPECT_FALSE(after_close.registered_ok);
  RunLoopUntil([&] {
    const auto s = fake_sysmem_->GetStats(after_close.sysmem_index);
    if (GetParam()) {
      return s.root_releases == 1u && s.display_releases == 1u && s.token_releases == 2u;
    }
    return s.root_releases == 0u && s.display_releases == 0u && s.token_releases == 1u;
  });
  EXPECT_EQ(renderer_->live_gpu_collections(), live_gpu_colls_before);

  // 6. Constructing `ImageImporterImpl` with `display_reply_thread == false` after the
  // `CoordinatorProxy` channel has already unbound (`channel_handle() == ZX_HANDLE_INVALID`)
  // succeeds without aborting and cleanly rejects subsequent registrations.
  if (!GetParam()) {
    importer_->StopOnMain();
    importer_.reset();
    reply_loop_->RunUntilIdle();
    EXPECT_EQ(coordinator_->channel_handle(), ZX_HANDLE_INVALID);

    importer_ =
        ImageImporterImpl::New(cfg, dispatcher(), coordinator_, *reply_loop_, renderer_,
                               [this]() -> std::optional<zx::time> { return next_wakeup_time_; },
                               inspector_.GetRoot().CreateChild("image_import_unbound"), {});
    auto post_unbind_reg = RegisterCollection();
    EXPECT_FALSE(post_unbind_reg.registered_ok);
    RunLoopUntil([&] {
      const auto s = fake_sysmem_->GetStats(post_unbind_reg.sysmem_index);
      return s.root_releases == 0u && s.display_releases == 0u && s.token_releases == 1u;
    });
    importer_->StopOnMain();
    importer_.reset();
  }
}

TEST_P(ReplyThreadModeTest, StopOnMainDrainsInFlightDisplayImportCleanly) {
  ImageImporterImpl::Config cfg;
  cfg.display_reply_thread = GetParam();
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection();
  ASSERT_TRUE(coll.registered_ok);

  libsync::Completion import_started;
  libsync::Completion release_import;
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        import_started.Signal();
        release_import.Wait();
      });

  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0, 64, 64),
                                    ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntil([&] { return import_started.signaled(); });

  ImageImporterImplTestPeer::SetStopDrainEnteredHook(*importer_, [&] { release_import.Signal(); });
  importer_->StopOnMain();
  EXPECT_EQ(img->display_state(), ImportState::kReleased);
}

TEST_P(ReplyThreadModeTest, AsyncTeardownWhileReadableWaitArmedDoesNotAssertOrUaf) {
  if (GetParam()) {
    GTEST_SKIP();
  }

  // 1. `AsyncTeardown()` pumped during `PrepareForDirectToDisplay()` while `readable_wait` was
  // armed with no signal packet queued on the client channel.
  {
    ImageImporterImpl::Config cfg;
    cfg.display_reply_thread = false;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cfg);

    auto coll = RegisterCollection();
    ASSERT_TRUE(coll.registered_ok);

    next_wakeup_from_now_ = zx::usec(100);
    auto img = importer_->ImportImage(MakeMetadata(coll.id, 0, 64, 64),
                                      ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    RunLoopUntilIdle();
    ASSERT_EQ(img->display_state(), ImportState::kQueued);

    coordinator_->raw().AsyncTeardown();
    ImportedImage* arr[] = {img.get()};
    EXPECT_EQ(importer_->PrepareForDirectToDisplay(arr), FrameOutcome::kDisplayImportFailed);
    EXPECT_EQ(coordinator_->channel_handle(), ZX_HANDLE_INVALID);

    // `PrepareForDirectToDisplay()` marked `channel_closed` so subsequent registrations fail
    // synchronously without touching the closed channel.
    auto post_teardown_coll = RegisterCollection();
    EXPECT_FALSE(post_teardown_coll.registered_ok);

    importer_->StopOnMain();
    importer_.reset();
    RunLoopUntilIdle();
  }

  // 2. `AsyncTeardown()` pumped during `StopOnMain()` while an import is outstanding and
  // `readable_wait` was armed with no signal packet queued on the client channel.
  {
    ImageImporterImpl::Config cfg;
    cfg.display_reply_thread = false;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cfg);

    auto coll = RegisterCollection();
    ASSERT_TRUE(coll.registered_ok);

    libsync::Completion import_started;
    libsync::Completion release_import;
    libsync::Completion import_returned;
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          import_started.Signal();
          release_import.Wait();
          import_returned.Signal();
        });

    auto img = importer_->ImportImage(MakeMetadata(coll.id, 0, 64, 64),
                                      ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    RunLoopUntil([&] { return import_started.signaled(); });

    ImageImporterImplTestPeer::SetStopDrainEnteredHook(*importer_, [&] {
      coordinator_->raw().AsyncTeardown();
      release_import.Signal();
    });
    importer_->StopOnMain();
    EXPECT_EQ(coordinator_->channel_handle(), ZX_HANDLE_INVALID);
    // The teardown cancels the import, so `StopOnMain()` can return while the coordinator thread is
    // still returning from `release_import.Wait()`. Wait for it before the completions go out of
    // scope. Do not clear the handler here: the coordinator thread may still be returning through
    // it, and `TearDown()` shuts down `coord_loop_` before destroying `mock_coordinator_`.
    import_returned.Wait();
    img.reset();
    importer_.reset();
    RunLoopUntilIdle();
  }

  // 3. `AsyncTeardown()` pumped inside `OnReplyChannelReadable()` closes the borrowed handle
  // without firing `on_fidl_error()`; `OnReplyChannelReadable()` must detect the invalid handle,
  // mark `channel_closed`, skip re-arming `readable_wait`, and fail later coordinator operations
  // synchronously.
  {
    ImageImporterImpl::Config cfg;
    cfg.display_reply_thread = false;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll.registered_ok);

    libsync::Completion import_started;
    libsync::Completion release_import;
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          import_started.Signal();
          release_import.Wait();
        });

    auto img0 = importer_->ImportImage(MakeMetadata(coll.id, 0, 64, 64),
                                       ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    RunLoopUntil([&] { return import_started.signaled(); });

    // Queue `AsyncTeardown()` on `reply_loop_`, then release the coordinator reply so
    // `OnReplyChannelReadable()` pumps both the reply and `AsyncTeardown()`.
    coordinator_->raw().AsyncTeardown();
    release_import.Signal();
    RunLoopUntil([&] { return coordinator_->channel_handle() == ZX_HANDLE_INVALID; });
    RunLoopUntilIdle();
    mock_coordinator_->set_import_image_fn(nullptr);

    // Subsequent collection registration and display import observe `channel_closed == true`
    // immediately rather than posting to the torn-down coordinator.
    auto post_teardown_coll = RegisterCollection();
    EXPECT_FALSE(post_teardown_coll.registered_ok);

    auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 1, 64, 64),
                                       ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    RunLoopUntil([&] { return img1->display_state() == ImportState::kFailed; });

    importer_->StopOnMain();
    importer_.reset();
    RunLoopUntilIdle();
  }
}

TEST_F(ImageImporterImplTest, InFlightRegistrationReplyAfterStopAndMainLoopDestruction) {
  async::Loop local_coord_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  local_coord_loop.StartThread("local-mock-coordinator-loop");

  fuchsia_hardware_display::wire::Info info = {
      .modes = fidl::VectorView<fuchsia_hardware_display_types::wire::Mode>::FromExternal(
          const_cast<display::WireDisplayMode*>(kDisplayModes.data()), kDisplayModes.size()),
      .max_layer_count = 4,
  };
  display::test::MockDisplayCoordinator local_mock_coordinator(info);

  libsync::Completion import_coll_entered;
  libsync::Completion allow_import_coll_reply;
  local_mock_coordinator.set_import_buffer_collection_fn(
      [&](display::WireBufferCollectionId,
          fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
        if (token.is_valid()) {
          auto st = fidl::WireCall(token)->Release();
          (void)st;
        }
        import_coll_entered.Signal();
        allow_import_coll_reply.Wait();
      });

  auto [coord_client, coord_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  libsync::Completion bound;
  async::PostTask(
      local_coord_loop.dispatcher(), [&local_mock_coordinator, &local_coord_loop,
                                      server = std::move(coord_server), &bound]() mutable {
        local_mock_coordinator.Bind(std::move(server), {}, local_coord_loop.dispatcher());
        bound.Signal();
      });
  bound.Wait();

  async::Loop outliving_reply_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  auto local_coordinator = std::make_shared<display::CoordinatorProxy>(
      std::move(coord_client), outliving_reply_loop.dispatcher());

  main_setter_.reset();
  std::thread isolated_main_thread([&] {
    async::Loop local_main_loop(&kAsyncLoopConfigAttachToCurrentThread);
    utils::ScopedThreadDispatcherSetter local_main_setter(local_main_loop.dispatcher(),
                                                          local_main_loop.dispatcher());
    fidl::WireClient<fuchsia_sysmem2::Allocator> local_sysmem =
        fake_sysmem_->ConnectAllocator(local_main_loop.dispatcher());

    ImageImporterImpl::Config cfg;
    cfg.display_reply_thread = true;
    auto local_importer = ImageImporterImpl::New(
        cfg, local_main_loop.dispatcher(), local_coordinator, outliving_reply_loop, renderer_,
        []() -> std::optional<zx::time> { return std::nullopt; }, inspect::Node(), {});

    const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
    auto [sysmem_idx, token] = fake_sysmem_->CreateRootToken();
    (void)sysmem_idx;
    async::Executor exec(local_main_loop.dispatcher());
    exec.schedule_task(local_importer->ImportBufferCollection(
        coll_id, local_sysmem, std::move(token), allocation::BufferCollectionUsage::kClientImage));

    while (!import_coll_entered.signaled()) {
      local_main_loop.RunUntilIdle();
      zx::nanosleep(zx::deadline_after(zx::usec(100)));
    }

    local_importer->StopOnMain();
    local_importer.reset();
    local_main_loop.Shutdown();
  });
  isolated_main_thread.join();
  main_setter_.emplace(dispatcher(), dispatcher());

  allow_import_coll_reply.Signal();
  libsync::Completion reply_drained;
  async::PostTask(outliving_reply_loop.dispatcher(), [&] { reply_drained.Signal(); });
  reply_drained.Wait();
  local_coordinator.reset();
  outliving_reply_loop.Quit();
  outliving_reply_loop.JoinThreads();
  outliving_reply_loop.Shutdown();
  local_coord_loop.Shutdown();
}

TEST_F(ImageImporterImplTest, ReplyThreadCallbackAllowsOwnerDestructionOnMainImmediatelyAfterStop) {
  ImageImporterImpl::Config cfg;
  cfg.display_reply_thread = true;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection();
  ASSERT_TRUE(coll.registered_ok);

  libsync::Completion import_started;
  libsync::Completion allow_reply;
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        import_started.Signal();
        allow_reply.Wait();
      });

  libsync::Completion hook_entered;
  libsync::Completion release_hook;
  libsync::Completion hook_exited;
  ImageImporterImplTestPeer::SetPostDisplayDecrementHook(*importer_, [&] {
    hook_entered.Signal();
    release_hook.Wait();
    hook_exited.Signal();
  });
  ImageImporterImplTestPeer::SetStopDrainEnteredHook(*importer_, [&] { allow_reply.Signal(); });

  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0, 64, 64),
                                    ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntil([&] { return import_started.signaled(); });

  // `StopOnMain()` unblocks as soon as `OnDisplayImportComplete()` decrements
  // `display_imports_outstanding_` and unlocks `pending_signal_mutex_`. Hold the reply thread
  // right before its return while main drops the last `shared_ptr<ImageImporterImpl>`.
  importer_->StopOnMain();
  hook_entered.Wait();
  img.reset();
  importer_.reset();
  EXPECT_TRUE(utils::IsOnMainThread());
  release_hook.Signal();
  // The reply thread is still reading `release_hook` when `Wait()` wakes it, so wait for the hook
  // to return before these stack-allocated completions go out of scope.
  hook_exited.Wait();
}

TEST_F(ImageImporterImplTest, DisplayReplyHistogramAndFrameDurationMetrics) {
  // 1. In `display_reply_thread == true` mode, `display_reply_handling_delay_us` stays empty.
  {
    ImageImporterImpl::Config reply_cfg;
    reply_cfg.display_reply_thread = true;
    reply_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(reply_cfg);

    auto coll = RegisterCollection();
    ASSERT_TRUE(coll.registered_ok);
    auto img = importer_->ImportImage(
        MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntil([&] { return img->display_state() == ImportState::kReady; });

    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectHistogramCount(*node, "display_reply_handling_delay_us"), 0u);
  }

  // 2. In `display_reply_thread == false` mode, a frame-driven `PrepareForDirectToDisplay()`
  // import updates `display_import_duration_` off its 3 ms seed even without a readable packet.
  {
    ImageImporterImpl::Config main_cfg;
    main_cfg.display_reply_thread = false;
    main_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(main_cfg);

    auto coll = RegisterCollection();
    ASSERT_TRUE(coll.registered_ok);
    EXPECT_EQ(ImageImporterImplTestPeer::DisplayImportDurationPrediction(*importer_), zx::msec(3));

    mock_coordinator_->set_import_image_fn(
        [](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          zx::nanosleep(zx::deadline_after(zx::msec(4)));
        });
    next_wakeup_from_now_ = zx::msec(1);
    auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                      reply_holder_, nullptr);
    RunLoopUntilIdle();
    ASSERT_EQ(img->display_state(), ImportState::kQueued);

    ImportedImage* arr[] = {img.get()};
    EXPECT_EQ(importer_->PrepareForDirectToDisplay(arr), FrameOutcome::kDirect);
    EXPECT_GT(ImageImporterImplTestPeer::DisplayImportDurationPrediction(*importer_), zx::msec(3));
  }

  // 3. In `display_reply_thread == false` mode, idle-window imports completing via channel readable
  // record `display_reply_handling_delay_us`.
  {
    ImageImporterImpl::Config idle_cfg;
    idle_cfg.display_reply_thread = false;
    idle_cfg.display_import_cap = 2;
    idle_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(idle_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll.registered_ok);

    auto img1 = importer_->ImportImage(
        MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    auto img2 = importer_->ImportImage(
        MakeMetadata(coll.id, 1), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntil([&] {
      return img1->display_state() == ImportState::kReady &&
             img2->display_state() == ImportState::kReady;
    });

    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_GE(GetInspectHistogramCount(*node, "display_reply_handling_delay_us"), 1u);
  }

  // 4. Stale `pending_channel_readable_timestamp_ < sent_at` (when an earlier reply on the channel
  // armed a `ZX_CHANNEL_READABLE` packet at `T0`, a later `SendDisplayImport()` sent `img1` at
  // `T1 > T0`, and `OnReplyChannelReadable()` drained both replies under `T0`) is ignored by
  // `OnDisplayImportComplete(img1)` rather than clamping `display_import_duration_` toward 0 or
  // recording a bogus `display_reply_handling_delay_us` sample.
  {
    ImageImporterImpl::Config stale_cfg;
    stale_cfg.display_reply_thread = false;
    stale_cfg.display_import_cap = 2;
    stale_cfg.never_shown_imports = NeverShownImports::kNever;
    stale_cfg.import_kinds = ImportKinds::kConcurrent;
    CreateImporter(stale_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll.registered_ok);

    libsync::Completion img0_entered;
    libsync::Completion allow_img0;
    libsync::Completion img1_replied;
    std::atomic<uint32_t> call_count{0};
    mock_coordinator_->set_import_image_result(ZX_ERR_NOT_SUPPORTED);
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          const uint32_t idx = call_count.fetch_add(1);
          if (idx == 0) {
            img0_entered.Signal();
            allow_img0.Wait();
          } else {
            zx::nanosleep(zx::deadline_after(zx::msec(4)));
            img1_replied.Signal();
          }
        });

    // `img0` fails, so it inserts 0 samples into `display_import_duration_` (leaving only the 3 ms
    // seed) and 1 sample into `display_reply_handling_delay_us`.
    auto img0 = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                       reply_holder_, nullptr);
    auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                                       reply_holder_, nullptr);
    ImageImporterImplTestPeer::SendDisplayImportForTest(*importer_, img0);
    img0_entered.Wait();

    // Post a main-loop task ahead of `img0`'s `ZX_CHANNEL_READABLE` packet so it runs after
    // `T0` is stamped on the port packet but before `OnReplyChannelReadable()` fires.
    bool task_ran = false;
    async::PostTask(dispatcher(), [&] {
      task_ran = true;
      zx::nanosleep(zx::deadline_after(zx::msec(5)));
      mock_coordinator_->set_import_image_result(ZX_OK);
      ImageImporterImplTestPeer::SendDisplayImportForTest(*importer_, img1);
      img1_replied.Wait();
      // Wait for a barrier task on the single-threaded `coord_loop_` so `completer.Reply(...)`
      // for `img1` is guaranteed to have been written to the channel before main drains replies.
      libsync::Completion coord_flushed;
      async::PostTask(coord_loop_->dispatcher(), [&] { coord_flushed.Signal(); });
      coord_flushed.Wait();
    });

    allow_img0.Signal();
    ASSERT_EQ(zx_object_wait_one(coordinator_->channel_handle(), ZX_CHANNEL_READABLE,
                                 zx::time::infinite().get(), nullptr),
              ZX_OK);

    const uint64_t readable_calls_before =
        ImageImporterImplTestPeer::ReplyChannelReadableCalls(*importer_);
    RunLoopUntil([&] {
      return img0->display_state() == ImportState::kFailed &&
             img1->display_state() == ImportState::kReady;
    });
    EXPECT_TRUE(task_ran);
    EXPECT_EQ(ImageImporterImplTestPeer::ReplyChannelReadableCalls(*importer_),
              readable_calls_before + 1u);
    EXPECT_GT(ImageImporterImplTestPeer::DisplayImportDurationPrediction(*importer_), zx::msec(3));
    {
      const auto root = ReadInspectRoot();
      const auto* node = root.GetByPath({"image_import"});
      ASSERT_NE(node, nullptr);
      // Only `img0` (whose `sent_at <= T0`) recorded a reply-handling delay; `img1` skipped it.
      EXPECT_EQ(GetInspectHistogramCount(*node, "display_reply_handling_delay_us"), 1u);
    }
    mock_coordinator_->set_import_image_fn(nullptr);
    mock_coordinator_->set_import_image_result(ZX_OK);
  }
}

INSTANTIATE_TEST_SUITE_P(BothReplyModes, ReplyThreadModeTest, ::testing::Bool());

TEST_F(ImageImporterImplTest, PriorityClassesOptimisticPrecedenceAndOccludedExpiry) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.worker_pool_size = 0;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  cfg.off_screen_order = OffScreenOrder::kMostRecentFirst;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 12});
  ASSERT_TRUE(coll.registered_ok);

  // Defer inline execution using `next_wakeup_time_` while queuing candidates across all 3 classes.
  next_wakeup_time_ = async::Now(dispatcher());

  // Advance `frames_composed_` to 3 with placeholder composed frames so we have two distinct
  // off-screen stamps (`seed1` at frame 1 and `seed_mid` at frame 2) to verify `kMostRecentFirst`.
  auto seed1 = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                      reply_holder_, nullptr);
  auto seed_mid = importer_->ImportImage(MakeMetadata(coll.id, 10),
                                         ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  auto seed2 = importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                                      reply_holder_, nullptr);
  auto seed2_wait = importer_->ImportImage(
      MakeMetadata(coll.id, 2), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* s1_arr[] = {seed1.get()};
  ImportedImage* smid_arr[] = {seed_mid.get()};
  ImportedImage* s2_arr[] = {seed2.get(), seed2_wait.get()};
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = s1_arr});
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = smid_arr});
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = s2_arr});
  // `seed1` has Class 2 stamp 1, `seed_mid` has stamp 2, `seed2` and `seed2_wait` have stamp 3.

  // Stamp `occluded_opt` at frame 4 (`3 + 1`), then compose frame 4 without `occluded_opt` so its
  // `kNamedByPresent` stamp passively expires to Class 2 (`4 <= frames_composed_`).
  auto occluded_opt = importer_->ImportImage(
      MakeMetadata(coll.id, 3), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* occ_arr[] = {occluded_opt.get()};
  (void)importer_->SignalWhenReady(occ_arr);

  // `waiting_old` stamped at frame 4 stays in Class 1 even after frame 4 composes because
  // `kWaitForImports` presents are blocked in `FenceQueue` until their imports finish.
  auto waiting_old = importer_->ImportImage(
      MakeMetadata(coll.id, 4), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* w_old_arr[] = {waiting_old.get()};
  (void)importer_->SignalWhenReady(w_old_arr);

  // Compose frame 4 with `seed2` and `seed2_wait` (`frames_composed_` becomes 4).
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = s2_arr});

  // Now at `frames_composed_ == 4`, stamp `waiting_new`, `active_opt`, and `active_opt2` for
  // frame 5.
  auto waiting_new = importer_->ImportImage(
      MakeMetadata(coll.id, 5), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* w_new_arr[] = {waiting_new.get()};
  (void)importer_->SignalWhenReady(w_new_arr);

  auto active_opt = importer_->ImportImage(
      MakeMetadata(coll.id, 6), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* act_arr[] = {active_opt.get()};
  (void)importer_->SignalWhenReady(act_arr);

  auto active_opt2 = importer_->ImportImage(
      MakeMetadata(coll.id, 7), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* act2_arr[] = {active_opt2.get()};
  (void)importer_->SignalWhenReady(act2_arr);

  // In Class 3: import `never_wait` before `never_named` (so its `image_id` is smaller).
  // `never_named` (`kOptimistic`) beats `never_wait` (`kWaitForImports`).
  auto never_wait = importer_->ImportImage(
      MakeMetadata(coll.id, 8), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  (void)never_wait;
  auto never_named = importer_->ImportImage(
      MakeMetadata(coll.id, 9), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  (void)never_named;

  renderer_->TakeCreatedImageOrder();
  next_wakeup_time_.reset();
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  RunLoopUntilIdle();

  const std::vector<uint64_t> expected_order = {
      // Class 1: un-aged `kOptimistic` in creation order (`active_opt`, `active_opt2`), then
      // `kWaitForImports` oldest-first.
      active_opt->id().value(),
      active_opt2->id().value(),
      waiting_old->id().value(),
      waiting_new->id().value(),
      // Class 2: current/future stamps (`>= frames_composed_`: `kOptimistic` ordered by
      // `image_id` (`seed2`, `occluded_opt`), then `kWaitForImports` (`seed2_wait`)), then
      // off-screen most-recent-first (`seed_mid` frame 2 before `seed1` frame 1).
      seed2->id().value(),
      occluded_opt->id().value(),
      seed2_wait->id().value(),
      seed_mid->id().value(),
      seed1->id().value(),
      // Class 3: stamp 0 (`kOptimistic` before `kWaitForImports`: `never_named` beats
      // `never_wait`).
      never_named->id().value(),
      never_wait->id().value(),
  };
  EXPECT_EQ(renderer_->TakeCreatedImageOrder(), expected_order);
}

TEST_F(ImageImporterImplTest, OffScreenLeastRecentFirstOrdersOlderStampsFirst) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.worker_pool_size = 0;
  cfg.off_screen_order = OffScreenOrder::kLeastRecentFirst;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 5});
  ASSERT_TRUE(coll.registered_ok);

  next_wakeup_time_ = async::Now(dispatcher());
  auto f1 = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                   reply_holder_, nullptr);
  auto f2 = importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                                   reply_holder_, nullptr);
  auto f3 = importer_->ImportImage(MakeMetadata(coll.id, 2), ImageReadinessPolicy::kOptimistic,
                                   reply_holder_, nullptr);
  ImportedImage* a1[] = {f1.get()};
  ImportedImage* a2[] = {f2.get()};
  ImportedImage* a3[] = {f3.get()};
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = a1});
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = a2});
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = a3});

  next_wakeup_time_.reset();
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  RunLoopUntilIdle();

  // `f3` is current (`frame_num == frames_composed_ == 3`), then off-screen oldest first (`f1`,
  // `f2`).
  const std::vector<uint64_t> expected = {f3->id().value(), f1->id().value(), f2->id().value()};
  EXPECT_EQ(renderer_->TakeCreatedImageOrder(), expected);
}

TEST_F(ImageImporterImplTest, PredictedKindFirstDefersOtherKindAndHonorsPresentGpuOnlyHint) {
  ImageImporterImpl::Config cfg;
  cfg.import_kinds = ImportKinds::kPredictedKindFirst;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 6});
  auto gpu_coll =
      RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 4});
  ASSERT_TRUE(disp_coll.registered_ok);
  ASSERT_TRUE(gpu_coll.registered_ok);

  // Hold coordinator `ImportImage()` so we can verify the GPU worker stays deferred while display
  // is the predicted kind and a display job is in flight.
  libsync::Completion disp_started;
  libsync::Completion allow_disp;
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        disp_started.Signal();
        allow_disp.Wait();
      });

  auto img1 = importer_->ImportImage(MakeMetadata(disp_coll.id, 0),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntil([&] { return disp_started.signaled(); });
  RunLoopUntilIdle();
  EXPECT_TRUE(ImageImporterImplTestPeer::GpuJobsDeferred(*importer_));
  EXPECT_EQ(img1->gpu_state(), ImportState::kQueued);
  EXPECT_EQ(renderer_->create_gpu_image_calls(), 0u);

  allow_disp.Signal();
  RunLoopUntil([&] {
    return img1->display_state() == ImportState::kReady && img1->gpu_state() == ImportState::kReady;
  });
  mock_coordinator_->set_import_image_fn(nullptr);

  // Import a GPU-only image and name it in `SignalWhenReady()` alongside a new `kOptimistic`
  // display-capable image while deferring main's idle-window display `ImportImage()` calls via
  // `next_wakeup_time_`. Because both images already satisfy readiness (`gpu_only_img` is `kReady`
  // and `img2` is `kOptimistic` on an allocated collection), `SignalWhenReady()` latches
  // `gpu_only_image_presented_` immediately so the worker imports `img2`'s GPU side in Class 1.
  auto gpu_only_img = importer_->ImportImage(
      MakeMetadata(gpu_coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] { return gpu_only_img->gpu_state() == ImportState::kReady; });

  next_wakeup_time_ = async::Now(dispatcher());
  auto img2 = importer_->ImportImage(MakeMetadata(disp_coll.id, 1),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* present_imgs[] = {gpu_only_img.get(), img2.get()};
  (void)importer_->SignalWhenReady(present_imgs);

  RunLoopUntil([&] { return img2->gpu_state() == ImportState::kReady; });
  EXPECT_EQ(img2->display_state(), ImportState::kQueued);

  importer_->OnFrameCommitted(
      FrameReport{.outcome = FrameOutcome::kGpuOnlyImage, .images = present_imgs});
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "predictions_from_present_hint"), 1u);
    EXPECT_EQ(GetInspectUint(*node, "predictions_from_present_hint_correct"), 1u);
  }

  // Reset `last_outcome_` to `kDirect`, then verify that releasing the display-capable image that
  // caused `gpu_jobs_deferred_ == true` unblocks a deferred GPU job without needing another frame
  // or `SignalWhenReady()`.
  next_wakeup_time_.reset();
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  RunLoopUntil([&] { return img2->display_state() == ImportState::kReady; });
  ImportedImage* direct_imgs[] = {img1.get()};
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect, .images = direct_imgs});

  next_wakeup_time_ = async::Now(dispatcher());
  auto deferring_disp = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 2), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_TRUE(ImageImporterImplTestPeer::GpuJobsDeferred(*importer_));

  auto deferred_gpu = importer_->ImportImage(
      MakeMetadata(gpu_coll.id, 1), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(deferred_gpu->gpu_state(), ImportState::kQueued);

  // `deferred_gpu` reaching `kReady` shows the release unblocked it. Do not check
  // `GpuJobsDeferred()` afterwards: with the GPU queue empty, `RefreshGpuCanStartLocked()` sets it
  // back to true (on the worker right after the import completes, and again in main-thread
  // cleanup), racing with any check here.
  importer_->ReleaseImage(deferring_disp);
  RunLoopUntil([&] { return deferred_gpu->gpu_state() == ImportState::kReady; });

  // Readiness latch on a waiting mixed present: `pre_gpu_only` (`kWaitForImports`) on an
  // unallocated GPU-only collection does NOT set `gpu_only_image_presented_` while its import is
  // still unfinished, even after allocation completes; once its GPU import finishes and the
  // present becomes ready, the hint latches and wakes GPU work.
  auto unalloc_gpu_coll = RegisterCollection(
      CollectionSpec{.auto_allocate = false, .display_branch_succeeds = false, .buffer_count = 1});
  ASSERT_TRUE(unalloc_gpu_coll.registered_ok);

  auto pre_gpu_only =
      importer_->ImportImage(MakeMetadata(unalloc_gpu_coll.id, 0),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto img3 = importer_->ImportImage(MakeMetadata(disp_coll.id, 3),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* pre_present_imgs[] = {pre_gpu_only.get(), img3.get()};
  zx::event pre_ev = importer_->SignalWhenReady(pre_present_imgs);
  ASSERT_TRUE(pre_ev.is_valid());
  RunLoopUntilIdle();
  EXPECT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));
  EXPECT_EQ(img3->gpu_state(), ImportState::kQueued);

  fake_sysmem_->CompleteAllocation(unalloc_gpu_coll.sysmem_index);
  RunLoopUntilIdle();
  // While `img3`'s Class 1 display job is deferred by `next_wakeup_time_`, `pre_gpu_only`'s GPU
  // import has not run yet, so the present is still waiting and has not flipped prediction.
  EXPECT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  next_wakeup_time_.reset();
  importer_->OnCpuWorkDone();
  RunLoopUntil([&] {
    return pre_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK &&
           img3->gpu_state() == ImportState::kReady;
  });
  EXPECT_TRUE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  importer_->OnFrameCommitted(
      FrameReport{.outcome = FrameOutcome::kGpuOnlyImage, .images = pre_present_imgs});
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "predictions_from_present_hint"), 2u);
    EXPECT_EQ(GetInspectUint(*node, "predictions_from_present_hint_correct"), 2u);
  }

  // Multi-session subcase: a fence-blocked `kWaitForImports` Session B naming a `kGpuOnly`
  // image neither demotes Session A's `kOptimistic` display imports during Frame N nor loses its
  // GPU-only hint when Session A commits Frame N direct-to-display.
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect, .images = direct_imgs});
  ASSERT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  // Gate `blocker_disp` in flight so `session_b_gpu_img` stays `kQueued` (`gpu_jobs_running_ == 0`)
  // when Session B calls `SignalWhenReady()`.
  libsync::Completion blocker_started;
  libsync::Completion allow_blocker;
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        if (!blocker_started.signaled()) {
          blocker_started.Signal();
          allow_blocker.Wait();
        }
      });
  auto blocker_disp = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 4), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntil([&] { return blocker_started.signaled(); });

  libsync::Completion b_worker_entered;
  libsync::Completion allow_b_worker;
  renderer_->SetCreateGpuImageHook(
      [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
        if (meta.collection_id == gpu_coll.id && meta.vmo_index == 2) {
          b_worker_entered.Signal();
          allow_b_worker.Wait();
        }
        return r.MakeTrackedImage(meta.identifier);
      });

  auto session_b_gpu_img = importer_->ImportImage(
      MakeMetadata(gpu_coll.id, 2), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* session_b_imgs[] = {session_b_gpu_img.get()};
  zx::event session_b_ev = importer_->SignalWhenReady(session_b_imgs);
  ASSERT_TRUE(session_b_ev.is_valid());
  EXPECT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  // Session A (`kOptimistic`, `kDisplayCapable`) presents: its display import stays Class 1
  // because `PredictedNextKind()` is still `kDisplay`, so releasing `blocker_disp` dispatches
  // Session A's display import ahead of Session B's GPU import.
  auto session_a_disp_img = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 5), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* session_a_imgs[] = {session_a_disp_img.get()};
  EXPECT_FALSE(importer_->SignalWhenReady(session_a_imgs).is_valid());
  EXPECT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  allow_blocker.Signal();
  RunLoopUntil([&] { return session_a_disp_img->display_state() == ImportState::kReady; });
  mock_coordinator_->set_import_image_fn(nullptr);

  // Session A commits Frame N direct-to-display while Session B's GPU import is still blocked on
  // the worker; Frame N neither counts a mispredicted hint nor consumes Session B's hint.
  b_worker_entered.Wait();
  importer_->OnFrameCommitted(
      FrameReport{.outcome = FrameOutcome::kDirect, .images = session_a_imgs});
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "predictions_from_present_hint"), 2u);
  }

  // Completing Session B's GPU import unblocks its present and latches `gpu_only_image_presented_`
  // for Frame N+1.
  renderer_->SetCreateGpuImageHook(nullptr);
  allow_b_worker.Signal();
  RunLoopUntil([&] {
    return session_b_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
  });
  EXPECT_TRUE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));
}

TEST_F(ImageImporterImplTest, HigherPriorityOtherKindDrainsInFlightInsteadOfPoppingSameKind) {
  // 1. `worker_pool_size = 2`: two workers busy on Class 3 GPU jobs drain to 0 instead of popping a
  // third Class 3 GPU job once a Class 1 display job arrives.
  {
    ImageImporterImpl::Config cfg;
    cfg.worker_pool_size = 2;
    cfg.import_kinds = ImportKinds::kPredictedKindFirst;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cfg);

    auto gpu_coll =
        RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 4});
    auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(gpu_coll.registered_ok);
    ASSERT_TRUE(disp_coll.registered_ok);

    libsync::Completion g1_started;
    libsync::Completion g2_started;
    libsync::Completion release_g1;
    libsync::Completion release_g2;
    libsync::Completion disp_imported;
    renderer_->SetCreateGpuImageHook(
        [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
          // Block by image, not by arrival order: either worker may reach this hook first.
          if (meta.collection_id == gpu_coll.id && meta.vmo_index == 0) {
            g1_started.Signal();
            release_g1.Wait();
          } else if (meta.collection_id == gpu_coll.id && meta.vmo_index == 1) {
            g2_started.Signal();
            release_g2.Wait();
          }
          return r.MakeTrackedImage(meta.identifier);
        });
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          disp_imported.Signal();
        });

    auto g1 = importer_->ImportImage(MakeMetadata(gpu_coll.id, 0),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    auto g2 = importer_->ImportImage(MakeMetadata(gpu_coll.id, 1),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    g1_started.Wait();
    g2_started.Wait();
    auto g3 = importer_->ImportImage(MakeMetadata(gpu_coll.id, 2),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    ASSERT_EQ(g3->gpu_state(), ImportState::kQueued);

    auto d1 = importer_->ImportImage(MakeMetadata(disp_coll.id, 0),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    ImportedImage* d1_arr[] = {d1.get()};
    (void)importer_->SignalWhenReady(d1_arr);
    RunLoopUntilIdle();
    EXPECT_EQ(d1->display_state(), ImportState::kQueued);

    // `g1` finishes: `g3` must remain queued while `g2` is still running.
    release_g1.Signal();
    RunLoopUntil([&] { return g1->gpu_state() == ImportState::kReady; });
    RunLoopUntilIdle();
    EXPECT_EQ(g3->gpu_state(), ImportState::kQueued);
    EXPECT_EQ(d1->display_state(), ImportState::kQueued);

    // Hold `g3` if it starts after `d1` so we can verify `d1` ran before `g3`.
    libsync::Completion allow_g3;
    renderer_->SetCreateGpuImageHook(
        [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
          allow_g3.Wait();
          return r.MakeTrackedImage(meta.identifier);
        });

    release_g2.Signal();
    RunLoopUntil(
        [&] { return disp_imported.signaled() && d1->display_state() == ImportState::kReady; });
    EXPECT_NE(g3->gpu_state(), ImportState::kReady);

    allow_g3.Signal();
    RunLoopUntil([&] { return g3->gpu_state() == ImportState::kReady; });
    // Join the GPU workers before this block's completions go out of scope: the hook is not
    // limited to `g3`, so `d1`'s GPU import can still be returning from `allow_g3.Wait()`.
    importer_->StopOnMain();
    renderer_->SetCreateGpuImageHook(nullptr);
    mock_coordinator_->set_import_image_fn(nullptr);
  }

  // 2. Symmetric case (`display_import_cap = 2`): two Class 3 display imports in flight drain to 0
  // instead of starting a third Class 3 display import once a Class 1 GPU-only present arrives.
  {
    ImageImporterImpl::Config cfg;
    cfg.display_import_cap = 2;
    cfg.import_kinds = ImportKinds::kPredictedKindFirst;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cfg);

    auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 4});
    auto gpu_coll =
        RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 2});
    ASSERT_TRUE(disp_coll.registered_ok);
    ASSERT_TRUE(gpu_coll.registered_ok);

    std::atomic<uint32_t> disp_entered{0};
    libsync::Completion release_disp_1;
    libsync::Completion release_disp_2;
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          const uint32_t idx = disp_entered.fetch_add(1) + 1;
          if (idx == 1) {
            release_disp_1.Wait();
          } else if (idx == 2) {
            release_disp_2.Wait();
          }
        });

    auto d1 = importer_->ImportImage(MakeMetadata(disp_coll.id, 0),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    auto d2 = importer_->ImportImage(MakeMetadata(disp_coll.id, 1),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntil([&] {
      return d1->display_state() == ImportState::kImporting &&
             d2->display_state() == ImportState::kImporting;
    });
    auto d3 = importer_->ImportImage(MakeMetadata(disp_coll.id, 2),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntilIdle();
    ASSERT_EQ(d3->display_state(), ImportState::kQueued);

    // `kOptimistic` GPU-only image is already allocation-ready, so `SignalWhenReady()` latches the
    // hint and stamps `g1` into Class 1.
    libsync::Completion g1_started;
    libsync::Completion allow_g1;
    renderer_->SetCreateGpuImageHook(
        [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
          if (meta.collection_id == gpu_coll.id) {
            g1_started.Signal();
            allow_g1.Wait();
          }
          return r.MakeTrackedImage(meta.identifier);
        });
    auto g1 = importer_->ImportImage(MakeMetadata(gpu_coll.id, 0),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    ImportedImage* g1_arr[] = {g1.get()};
    EXPECT_FALSE(importer_->SignalWhenReady(g1_arr).is_valid());
    EXPECT_EQ(g1->gpu_state(), ImportState::kQueued);

    // First display import finishes (`in_flight` drops from 2 to 1): `d3` must stay queued.
    release_disp_1.Signal();
    RunLoopUntil([&] { return d1->display_state() == ImportState::kReady; });
    RunLoopUntilIdle();
    EXPECT_EQ(d3->display_state(), ImportState::kQueued);
    EXPECT_FALSE(g1_started.signaled());

    // Second display import finishes (`in_flight` drops to 0): `g1` starts before `d3`.
    release_disp_2.Signal();
    RunLoopUntil([&] { return g1_started.signaled(); });
    EXPECT_EQ(d3->display_state(), ImportState::kQueued);

    allow_g1.Signal();
    RunLoopUntil([&] {
      return g1->gpu_state() == ImportState::kReady && d3->display_state() == ImportState::kReady;
    });
    // Join the GPU workers before this block's locals go out of scope: GPU imports of `d1`..`d3`
    // can still be running the hook, which reads `gpu_coll` and the completions above.
    importer_->StopOnMain();
    renderer_->SetCreateGpuImageHook(nullptr);
    mock_coordinator_->set_import_image_fn(nullptr);
  }
}

TEST_F(ImageImporterImplTest, PostCommitDeferralDisplayedTimeoutAndSkippedFrame) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 5});
  ASSERT_TRUE(coll.registered_ok);

  // Commit a direct frame with stamp 10 under a long deadline; the post-commit deferral defers
  // idle-window display `ImportImage()` calls deterministically until `OnDisplayConfigLatched()`
  // reaches stamp 10.
  auto seed = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  RunLoopUntil([&] { return seed->display_state() == ImportState::kReady; });
  ImportedImage* seed_arr[] = {seed.get()};

  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kDirect,
      .images = seed_arr,
      .config_stamp = display::WireConfigStamp{10},
      .target_presentation_time = async::Now(dispatcher()) + zx::sec(10),
      .vsync_interval = zx::sec(10),
  });
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();

  const uint32_t imports_before = mock_coordinator_->import_image_count();
  auto deferred_until_vsync = importer_->ImportImage(
      MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(mock_coordinator_->import_image_count(), imports_before);
  EXPECT_EQ(deferred_until_vsync->display_state(), ImportState::kQueued);

  // Vsync with older stamp 9 keeps deferring; stamp 10 ends the deferral and starts the call.
  importer_->OnDisplayConfigLatched(display::WireConfigStamp{9});
  RunLoopUntilIdle();
  EXPECT_EQ(mock_coordinator_->import_image_count(), imports_before);

  importer_->OnDisplayConfigLatched(display::WireConfigStamp{10});
  RunLoopUntil([&] { return deferred_until_vsync->display_state() == ImportState::kReady; });

  // First defer `deferred_until_timeout` under a long deadline and verify `RunLoopUntilIdle()`
  // leaves it `kQueued`. Then arm a short deadline with `deferred_until_timeout` already queued and
  // no `OnDisplayConfigLatched()` so only the deferral's timeout task can end it.
  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kDirect,
      .images = seed_arr,
      .config_stamp = display::WireConfigStamp{11},
      .target_presentation_time = async::Now(dispatcher()) + zx::sec(10),
      .vsync_interval = zx::sec(10),
  });
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();

  auto deferred_until_timeout = importer_->ImportImage(
      MakeMetadata(coll.id, 2), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(deferred_until_timeout->display_state(), ImportState::kQueued);

  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kDirect,
      .images = seed_arr,
      .config_stamp = display::WireConfigStamp{12},
      .target_presentation_time = async::Now(dispatcher()) + zx::msec(5),
      .vsync_interval = zx::msec(5),
  });
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  RunLoopUntil([&] { return deferred_until_timeout->display_state() == ImportState::kReady; });
  // `deferred_until_timeout`'s GPU job becomes eligible once its display import finishes. Wait for
  // the worker to finish it: with `kPredictedKindFirst`, a GPU job still running would hold back
  // the display import that the expired deadline below must start.
  RunLoopUntil([&] {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    return deferred_until_timeout->gpu_state() == ImportState::kReady && node != nullptr &&
           GetInspectUint(*node, "in_flight_gpu_jobs") == 0u;
  });

  // Lazy deadline expiry check inside `IsDeferred()` when `RunDispatcher()` runs: when
  // `OnFrameCommitted()` sets an already-expired deadline (`deadline <= async::Now()`), the posted
  // `RunDispatcher()` task starts the deferred display import immediately without waiting for the
  // deferral's timeout task.
  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kDirect,
      .images = seed_arr,
      .config_stamp = display::WireConfigStamp{12},
      .target_presentation_time = async::Now(dispatcher()) + zx::sec(10),
      .vsync_interval = zx::sec(10),
  });
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();

  auto deferred_until_inline_expiry = importer_->ImportImage(
      MakeMetadata(coll.id, 4), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(deferred_until_inline_expiry->display_state(), ImportState::kQueued);

  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kDirect,
      .images = seed_arr,
      .config_stamp = display::WireConfigStamp{13},
      .target_presentation_time = async::Now(dispatcher()) - zx::msec(10),
      .vsync_interval = zx::msec(5),
  });
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  EXPECT_NE(deferred_until_inline_expiry->display_state(), ImportState::kQueued);
  RunLoopUntil(
      [&] { return deferred_until_inline_expiry->display_state() == ImportState::kReady; });

  // Commit stamp 13, then run a skipped frame (`OnCpuWorkDone()` with no preceding
  // `OnFrameCommitted()`), verifying the deferral ends immediately.
  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kDirect,
      .images = seed_arr,
      .config_stamp = display::WireConfigStamp{13},
      .target_presentation_time = async::Now(dispatcher()) + zx::sec(10),
      .vsync_interval = zx::sec(10),
  });
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();

  auto deferred_until_skip = importer_->ImportImage(
      MakeMetadata(coll.id, 3), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(deferred_until_skip->display_state(), ImportState::kQueued);

  // Skipped frame ends the deferral immediately without waiting 20s for the timeout task.
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  RunLoopUntil([&] { return deferred_until_skip->display_state() == ImportState::kReady; });

  const auto root = ReadInspectRoot();
  const auto* node = root.GetByPath({"image_import"});
  ASSERT_NE(node, nullptr);
  EXPECT_EQ(GetInspectUint(*node, "frames_skipped"), 1u);
}

TEST_F(ImageImporterImplTest, DispatcherFitMathAndDisplayImportCap) {
  // 1. `display_import_cap = 1` vs `display_import_cap = 2` with coordinator `ImportImage()` gated.
  for (const uint32_t cap : {1u, 2u}) {
    SCOPED_TRACE(::testing::Message() << "cap=" << cap);
    ImageImporterImpl::Config cap_cfg;
    cap_cfg.display_import_cap = cap;
    cap_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cap_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 3});
    ASSERT_TRUE(coll.registered_ok);

    libsync::Completion first_entered;
    libsync::Completion release_imports;
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          first_entered.Signal();
          release_imports.Wait();
        });

    next_wakeup_from_now_ = zx::msec(1);
    auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                       reply_holder_, nullptr);
    auto img2 = importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                                       reply_holder_, nullptr);
    RunLoopUntilIdle();
    ASSERT_EQ(img1->display_state(), ImportState::kQueued);
    ASSERT_EQ(img2->display_state(), ImportState::kQueued);

    next_wakeup_from_now_.reset();
    importer_->OnCpuWorkDone();
    RunLoopUntilIdle();
    RunLoopUntil([&] { return first_entered.signaled(); });
    RunLoopUntilIdle();

    const uint32_t in_flight_imgs = (img1->display_state() == ImportState::kImporting ? 1u : 0u) +
                                    (img2->display_state() == ImportState::kImporting ? 1u : 0u);
    EXPECT_EQ(in_flight_imgs, cap);

    release_imports.Signal();
    RunLoopUntil([&] {
      return img1->display_state() == ImportState::kReady &&
             img2->display_state() == ImportState::kReady;
    });
    mock_coordinator_->set_import_image_fn(nullptr);
  }

  // 2. Display fit math: `+ 3100 us` (inside 3 ms seed + 250 us safety margin = 3250 us) defers
  // the job; `+ 1 s` dispatches it while a wakeup is armed.
  {
    ImageImporterImpl::Config disp_cfg;
    disp_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(disp_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll.registered_ok);

    next_wakeup_from_now_ = zx::usec(3100);
    auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                      reply_holder_, nullptr);
    RunLoopUntilIdle();
    EXPECT_EQ(img->display_state(), ImportState::kQueued);

    next_wakeup_from_now_ = zx::sec(1);
    importer_->OnCpuWorkDone();
    RunLoopUntilIdle();
    RunLoopUntil([&] { return img->display_state() == ImportState::kReady; });
  }

  // 3. Inline GPU fit math (`worker_pool_size = 0`): `+ 3100 us` defers; `+ 1 s` dispatches.
  {
    ImageImporterImpl::Config inline_cfg;
    inline_cfg.enable_direct_to_display = false;
    inline_cfg.worker_pool_size = 0;
    inline_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(inline_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll.registered_ok);

    next_wakeup_from_now_ = zx::usec(3100);
    auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                      reply_holder_, nullptr);
    RunLoopUntilIdle();
    EXPECT_EQ(img->gpu_state(), ImportState::kQueued);

    next_wakeup_from_now_ = zx::sec(1);
    importer_->OnCpuWorkDone();
    RunLoopUntilIdle();
    RunLoopUntil([&] { return img->gpu_state() == ImportState::kReady; });
  }

  // 4. Multi-import fit math: with `display_import_cap = 2` and 1 in flight (`in_flight == 1`),
  // required budget is `(in_flight + 1) * 3 ms + 250 us = 6250 us`.
  // `next_wakeup_from_now_ = 5 ms` defers the second import; `1 s` dispatches it.
  {
    ImageImporterImpl::Config cap_cfg;
    cap_cfg.display_import_cap = 2;
    cap_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cap_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 3});
    ASSERT_TRUE(coll.registered_ok);

    libsync::Completion first_entered;
    libsync::Completion release_first;
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          first_entered.Signal();
          release_first.Wait();
        });

    next_wakeup_from_now_.reset();
    auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                       reply_holder_, nullptr);
    RunLoopUntil([&] { return first_entered.signaled(); });
    EXPECT_EQ(img1->display_state(), ImportState::kImporting);

    next_wakeup_from_now_ = zx::msec(5);
    auto img2 = importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                                       reply_holder_, nullptr);
    RunLoopUntilIdle();
    EXPECT_EQ(img2->display_state(), ImportState::kQueued);

    next_wakeup_from_now_ = zx::sec(1);
    importer_->OnCpuWorkDone();
    RunLoopUntilIdle();
    RunLoopUntilIdle();
    EXPECT_EQ(img2->display_state(), ImportState::kImporting);

    release_first.Signal();
    RunLoopUntil([&] {
      return img1->display_state() == ImportState::kReady &&
             img2->display_state() == ImportState::kReady;
    });
    mock_coordinator_->set_import_image_fn(nullptr);
  }

  // 5. `OnCpuWorkDone()` posts `RunDispatcher()` instead of running it inline, so a task posted
  // before `OnCpuWorkDone()` runs first and moves `next_wakeup_from_now_` tight enough to defer
  // the job.
  {
    ImageImporterImpl::Config post_cfg;
    post_cfg.enable_direct_to_display = false;
    post_cfg.worker_pool_size = 0;
    post_cfg.never_shown_imports = NeverShownImports::kNever;
    CreateImporter(post_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
    ASSERT_TRUE(coll.registered_ok);

    next_wakeup_from_now_.reset();
    next_wakeup_time_.reset();
    auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                      reply_holder_, nullptr);
    // Stamp `img` so it is Class 1, while deferring its initial `SignalWhenReady()` dispatch.
    next_wakeup_from_now_ = zx::usec(100);
    ImportedImage* arr[] = {img.get()};
    (void)importer_->SignalWhenReady(arr);
    RunLoopUntilIdle();
    ASSERT_EQ(img->gpu_state(), ImportState::kQueued);

    // Clear wakeup, post a task that tightens `next_wakeup_from_now_` before `OnCpuWorkDone()` is
    // called, then call `OnCpuWorkDone()`.
    next_wakeup_from_now_.reset();
    async::PostTask(dispatcher(), [this] { next_wakeup_from_now_ = zx::usec(500); });
    importer_->OnCpuWorkDone();
    RunLoopUntilIdle();
    EXPECT_EQ(img->gpu_state(), ImportState::kQueued);
    next_wakeup_from_now_.reset();
  }

  // 6. `wakeup_retry_task_`: a `kWaitForImports` display import or inline GPU import deferred only
  // because `fits == false` is retried when `*wakeup` passes even if `next_wakeup_()` clears
  // without any `OnCpuWorkDone()` call.
  {
    ImageImporterImpl::Config retry_disp_cfg;
    retry_disp_cfg.never_shown_imports = NeverShownImports::kNever;
    CreateImporter(retry_disp_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
    ASSERT_TRUE(coll.registered_ok);

    next_wakeup_time_ = async::Now(dispatcher()) + zx::msec(2);
    auto img = importer_->ImportImage(
        MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    ImportedImage* arr[] = {img.get()};
    zx::event ev = importer_->SignalWhenReady(arr);
    ASSERT_TRUE(ev.is_valid());
    RunLoopUntilIdle();
    ASSERT_EQ(img->display_state(), ImportState::kQueued);

    // Clear `next_wakeup_time_` with no `OnCpuWorkDone()` call; advancing past the original
    // `*wakeup` triggers `wakeup_retry_task_` and completes the import.
    next_wakeup_time_.reset();
    RunLoopUntil([&] {
      return ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
    });
    EXPECT_EQ(img->display_state(), ImportState::kReady);
  }
  {
    ImageImporterImpl::Config retry_gpu_cfg;
    retry_gpu_cfg.enable_direct_to_display = false;
    retry_gpu_cfg.worker_pool_size = 0;
    retry_gpu_cfg.never_shown_imports = NeverShownImports::kNever;
    CreateImporter(retry_gpu_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
    ASSERT_TRUE(coll.registered_ok);

    next_wakeup_time_ = async::Now(dispatcher()) + zx::msec(2);
    auto img = importer_->ImportImage(
        MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    ImportedImage* arr[] = {img.get()};
    zx::event ev = importer_->SignalWhenReady(arr);
    ASSERT_TRUE(ev.is_valid());
    RunLoopUntilIdle();
    ASSERT_EQ(img->gpu_state(), ImportState::kQueued);

    next_wakeup_time_.reset();
    RunLoopUntil([&] {
      return ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
    });
    EXPECT_EQ(img->gpu_state(), ImportState::kReady);
  }

  // 7. Cold (`first_gpu_import_duration_`) vs cached (`later_gpu_import_duration_`) predictors:
  // after a slow first GPU import and fast later GPU imports on collection A, an intermediate
  // wakeup budget dispatches a later image on collection A while deferring the first image on a
  // newly registered collection B.
  {
    ImageImporterImpl::Config split_cfg;
    split_cfg.enable_direct_to_display = false;
    split_cfg.worker_pool_size = 0;
    split_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(split_cfg);

    auto coll_a = RegisterCollection(CollectionSpec{.buffer_count = 6});
    ASSERT_TRUE(coll_a.registered_ok);

    renderer_->SetCreateGpuImageHook(
        [](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
          if (meta.vmo_index == 0) {
            zx::nanosleep(zx::deadline_after(zx::msec(20)));
          }
          return r.MakeTrackedImage(meta.identifier);
        });

    next_wakeup_time_.reset();
    next_wakeup_from_now_.reset();
    for (uint32_t i = 0; i < 4; ++i) {
      auto sample = importer_->ImportImage(
          MakeMetadata(coll_a.id, i), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
      RunLoopUntil([&] { return sample->gpu_state() == ImportState::kReady; });
    }
    renderer_->SetCreateGpuImageHook(nullptr);

    EXPECT_GE(ImageImporterImplTestPeer::FirstGpuImportDurationPrediction(*importer_),
              zx::msec(15));
    EXPECT_LT(ImageImporterImplTestPeer::LaterGpuImportDurationPrediction(*importer_), zx::msec(5));

    auto coll_b = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll_b.registered_ok);

    // Budget of 10 ms fits `LaterGpuImportDurationPrediction() + 250 us` (< 5.25 ms) on `coll_a`,
    // but does not fit `FirstGpuImportDurationPrediction() + 250 us` (> 15.25 ms) on `coll_b`.
    next_wakeup_from_now_ = zx::msec(10);
    auto first_b = importer_->ImportImage(
        MakeMetadata(coll_b.id, 0), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    RunLoopUntilIdle();
    EXPECT_EQ(first_b->gpu_state(), ImportState::kQueued);

    auto later_a = importer_->ImportImage(
        MakeMetadata(coll_a.id, 4), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    // Stamp `later_a` ahead of `first_b` so `FindBestEligibleJobLocked()` picks `later_a`.
    ImportedImage* later_arr[] = {later_a.get()};
    (void)importer_->SignalWhenReady(later_arr);
    RunLoopUntilIdle();
    EXPECT_EQ(later_a->gpu_state(), ImportState::kReady);
    EXPECT_EQ(first_b->gpu_state(), ImportState::kQueued);
    next_wakeup_from_now_.reset();
  }
}

TEST_F(ImageImporterImplTest, FrameWaitContentionOnWorkerAndDisplayInFlightAndFailure) {
  zx::thread main_thread;
  ASSERT_EQ(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &main_thread), ZX_OK);
  // Returns once `main_thread` has been in `expected_state` for two polls about 1 ms apart, so a
  // brief wait elsewhere (such as in thread creation) is not mistaken for main waiting on the
  // expected import lock/port.
  auto wait_until_main_blocked = [&main_thread](zx_thread_state_t expected_state) {
    const zx::time deadline = zx::deadline_after(zx::sec(2));
    int consecutive_blocked = 0;
    while (consecutive_blocked < 2 && zx::clock::get_monotonic() < deadline) {
      zx_info_thread_t info{};
      const bool blocked =
          main_thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr) == ZX_OK &&
          info.state == expected_state;
      consecutive_blocked = blocked ? consecutive_blocked + 1 : 0;
      if (consecutive_blocked < 2) {
        zx::nanosleep(zx::deadline_after(blocked ? zx::msec(1) : zx::usec(50)));
      }
    }
  };

  // 1. `PrepareForGpuComposition()` contends on `gpu_run_mutex_` while a worker holds the import.
  {
    ImageImporterImpl::Config gpu_cfg;
    gpu_cfg.enable_direct_to_display = false;
    gpu_cfg.worker_pool_size = 1;
    gpu_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(gpu_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll.registered_ok);

    libsync::Completion worker_entered;
    libsync::Completion allow_worker_finish;
    renderer_->SetCreateGpuImageHook(
        [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
          worker_entered.Signal();
          allow_worker_finish.Wait();
          return r.MakeTrackedImage(meta.identifier);
        });

    auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                      reply_holder_, nullptr);
    worker_entered.Wait();

    std::thread releaser([&] {
      wait_until_main_blocked(ZX_THREAD_STATE_BLOCKED_FUTEX);
      zx::nanosleep(zx::deadline_after(zx::usec(100)));
      allow_worker_finish.Signal();
    });
    importer_->BeginFrame();
    ImportedImage* arr[] = {img.get()};
    importer_->PrepareForGpuComposition(arr);
    releaser.join();
    importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = arr});

    EXPECT_EQ(img->gpu_state(), ImportState::kReady);
    const auto gpu_root = ReadInspectRoot();
    const auto* gpu_node = gpu_root.GetByPath({"image_import"});
    ASSERT_NE(gpu_node, nullptr);
    EXPECT_GT(GetInspectUint(*gpu_node, "prepare_for_gpu_composition_ns"), 0u);
    EXPECT_GE(GetInspectHistogramCount(*gpu_node, "image_wait_gpu_us"), 1u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*gpu_node, "frame_blocked_gpu_us"), 1u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*gpu_node, "frame_blocked_display_sent_us"), 0u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*gpu_node, "frame_blocked_display_in_flight_us"), 0u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*gpu_node, "frame_blocked_total_us"), 1u);

    // Aborted-frame reset (`BeginFrame()`): accumulate GPU wait on a second image, then call
    // `BeginFrame()` before committing an unblocked frame, verifying `frame_blocked_total_us`
    // records 0 (no second non-zero sample).
    libsync::Completion worker2_entered;
    libsync::Completion allow_worker2_finish;
    renderer_->SetCreateGpuImageHook(
        [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
          worker2_entered.Signal();
          allow_worker2_finish.Wait();
          return r.MakeTrackedImage(meta.identifier);
        });
    auto img_aborted = importer_->ImportImage(
        MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    worker2_entered.Wait();
    std::thread releaser2([&] {
      wait_until_main_blocked(ZX_THREAD_STATE_BLOCKED_FUTEX);
      zx::nanosleep(zx::deadline_after(zx::usec(100)));
      allow_worker2_finish.Signal();
    });
    importer_->BeginFrame();
    ImportedImage* aborted_arr[] = {img_aborted.get()};
    importer_->PrepareForGpuComposition(aborted_arr);
    releaser2.join();
    // Abort that frame and start a fresh frame that does not block.
    importer_->BeginFrame();
    importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced, .images = arr});
    const auto reset_root = ReadInspectRoot();
    const auto* reset_node = reset_root.GetByPath({"image_import"});
    ASSERT_NE(reset_node, nullptr);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*reset_node, "frame_blocked_total_us"), 1u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*reset_node, "frame_blocked_gpu_us"), 1u);

    renderer_->SetCreateGpuImageHook(nullptr);
  }

  // 2. `PrepareForDirectToDisplay()` waits on an idle-dispatched `kImporting` image and succeeds,
  // and returns `kDisplayImportFailed` (forgetting the ID) when a waited display import fails.
  {
    ImageImporterImpl::Config disp_cfg;
    disp_cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(disp_cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 3});
    ASSERT_TRUE(coll.registered_ok);

    libsync::Completion disp_entered;
    libsync::Completion allow_disp;
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          disp_entered.Signal();
          allow_disp.Wait();
        });

    auto inflight_img = importer_->ImportImage(
        MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    RunLoopUntil([&] { return disp_entered.signaled(); });
    ASSERT_EQ(inflight_img->display_state(), ImportState::kImporting);

    std::thread ok_releaser([&] {
      wait_until_main_blocked(ZX_THREAD_STATE_BLOCKED_PORT);
      zx::nanosleep(zx::deadline_after(zx::usec(200)));
      allow_disp.Signal();
    });
    importer_->BeginFrame();
    ImportedImage* ok_arr[] = {inflight_img.get()};
    EXPECT_EQ(importer_->PrepareForDirectToDisplay(ok_arr), FrameOutcome::kDirect);
    ok_releaser.join();
    EXPECT_EQ(inflight_img->display_state(), ImportState::kReady);
    importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect, .images = ok_arr});
    {
      const auto inflight_root = ReadInspectRoot();
      const auto* inflight_node = inflight_root.GetByPath({"image_import"});
      ASSERT_NE(inflight_node, nullptr);
      EXPECT_EQ(
          GetInspectHistogramNonZeroCount(*inflight_node, "frame_blocked_display_in_flight_us"),
          1u);
      EXPECT_EQ(GetInspectHistogramNonZeroCount(*inflight_node, "frame_blocked_display_sent_us"),
                0u);
      EXPECT_EQ(GetInspectHistogramNonZeroCount(*inflight_node, "frame_blocked_gpu_us"), 0u);
    }
    mock_coordinator_->set_import_image_fn(nullptr);

    // Fresh importer so `coordinator_->current_image_count()` and histograms start at 0 before the
    // frame-sent (`sent_by_frame == true`) wait.
    CreateImporter(disp_cfg);
    auto fail_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(fail_coll.registered_ok);

    libsync::Completion fail_entered;
    libsync::Completion allow_fail;
    mock_coordinator_->set_import_image_result(ZX_ERR_NOT_SUPPORTED);
    mock_coordinator_->set_import_image_fn(
        [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
          fail_entered.Signal();
          allow_fail.Wait();
        });

    next_wakeup_from_now_ = zx::msec(1);
    auto fail_img = importer_->ImportImage(
        MakeMetadata(fail_coll.id, 0), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    RunLoopUntilIdle();
    ASSERT_EQ(fail_img->display_state(), ImportState::kQueued);

    std::thread fail_releaser([&] {
      fail_entered.Wait();
      wait_until_main_blocked(ZX_THREAD_STATE_BLOCKED_PORT);
      zx::nanosleep(zx::deadline_after(zx::usec(200)));
      allow_fail.Signal();
    });
    importer_->BeginFrame();
    ImportedImage* fail_arr[] = {fail_img.get()};
    EXPECT_EQ(importer_->PrepareForDirectToDisplay(fail_arr), FrameOutcome::kDisplayImportFailed);
    fail_releaser.join();
    EXPECT_EQ(fail_img->display_state(), ImportState::kFailed);
    EXPECT_EQ(coordinator_->current_image_count(), 0u);
    importer_->OnFrameCommitted(
        FrameReport{.outcome = FrameOutcome::kDisplayImportFailed, .images = fail_arr});

    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "display_imports_failed"), 1u);
    EXPECT_GE(GetInspectHistogramCount(*node, "image_wait_display_us"), 1u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*node, "frame_blocked_display_sent_us"), 1u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*node, "frame_blocked_display_in_flight_us"), 0u);
    EXPECT_EQ(GetInspectHistogramNonZeroCount(*node, "frame_blocked_gpu_us"), 0u);

    mock_coordinator_->set_import_image_fn(nullptr);
    mock_coordinator_->set_import_image_result(ZX_OK);
  }
}

TEST_F(ImageImporterImplTest, CheckDisplayStatesCoversAllFallbackReasons) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
  auto reg_coll = RegisterCollection(CollectionSpec{.auto_allocate = false, .buffer_count = 2});
  auto gpu_only_coll =
      RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 2});
  ASSERT_TRUE(disp_coll.registered_ok);
  ASSERT_TRUE(reg_coll.registered_ok);
  ASSERT_TRUE(gpu_only_coll.registered_ok);

  auto disp_ref = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto gpu_only_ref =
      importer_->ImportImage(MakeMetadata(gpu_only_coll.id, 0),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] {
    return disp_ref->display_state() == ImportState::kReady &&
           gpu_only_ref->gpu_state() == ImportState::kReady;
  });

  auto make_synthetic = [&](std::shared_ptr<ImportedCollection> collection, ImportWord word) {
    allocation::ImageMetadata meta = MakeMetadata(collection ? collection->id() : 0);
    meta.identifier = allocation::GenerateUniqueImageId();
    auto img =
        std::make_unique<ImportedImage>(meta, ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
    ImageImportTestPeer::SetCollection(*img, std::move(collection));
    ImageImportTestPeer::SetWord(*img, word);
    return img;
  };

  // 1. Display `kReleased` returns `kDisplayImportFailed`.
  auto synth_released =
      make_synthetic(disp_ref->collection(), ImportWord{
                                                 .display = ImportState::kReleased,
                                                 .gpu = ImportState::kReady,
                                                 .released = false,
                                                 .allocated = true,
                                             });
  ImportedImage* rel_arr[] = {synth_released.get()};
  EXPECT_EQ(importer_->CheckDisplayStates(rel_arr), FrameOutcome::kDisplayImportFailed);

  // 2. Null `collection()` returns `kDisplayImportFailed`.
  auto synth_no_coll = make_synthetic(nullptr, ImportWord{
                                                   .display = ImportState::kQueued,
                                                   .gpu = ImportState::kQueued,
                                                   .released = false,
                                                   .allocated = false,
                                               });
  ImportedImage* no_coll_arr[] = {synth_no_coll.get()};
  EXPECT_EQ(importer_->CheckDisplayStates(no_coll_arr), FrameOutcome::kDisplayImportFailed);

  // 3. Collection still in `kRegistered` returns `kDisplayImportFailed`.
  auto reg_img = importer_->ImportImage(MakeMetadata(reg_coll.id, 0),
                                        ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ASSERT_EQ(reg_img->collection()->state(), ImportedCollection::State::kRegistered);
  ImportedImage* reg_arr[] = {reg_img.get()};
  EXPECT_EQ(importer_->CheckDisplayStates(reg_arr), FrameOutcome::kDisplayImportFailed);

  // 4. `kGpuOnly` collection with display `kQueued` or `kNotStarted` returns `kGpuOnlyImage`.
  auto synth_gpu_queued =
      make_synthetic(gpu_only_ref->collection(), ImportWord{
                                                     .display = ImportState::kQueued,
                                                     .gpu = ImportState::kReady,
                                                     .released = false,
                                                     .allocated = true,
                                                 });
  ImportedImage* gpu_queued_arr[] = {synth_gpu_queued.get()};
  EXPECT_EQ(importer_->CheckDisplayStates(gpu_queued_arr), FrameOutcome::kGpuOnlyImage);

  ImageImportTestPeer::SetWord(*synth_gpu_queued, ImportWord{
                                                      .display = ImportState::kNotStarted,
                                                      .gpu = ImportState::kReady,
                                                      .released = false,
                                                      .allocated = true,
                                                  });
  EXPECT_EQ(importer_->CheckDisplayStates(gpu_queued_arr), FrameOutcome::kGpuOnlyImage);

  // 5. Mixed list where an earlier image fails and a later image belongs to a `kGpuOnly` collection
  // returns `kGpuOnlyImage`.
  ImportedImage* mixed_arr[] = {reg_img.get(), synth_gpu_queued.get()};
  EXPECT_EQ(importer_->CheckDisplayStates(mixed_arr), FrameOutcome::kGpuOnlyImage);

  ImageImportTestPeer::ClearForDestruction(*synth_released);
  ImageImportTestPeer::ClearForDestruction(*synth_no_coll);
  ImageImportTestPeer::ClearForDestruction(*synth_gpu_queued);
}

TEST_F(ImageImporterImplTest, NeverShownImportsHonorsWhenIdleAndNever) {
  // 1. `kWhenIdle`: stamp-0 jobs stay queued until the idle timer runs at `idle_after`.
  ImageImporterImpl::Config idle_cfg;
  idle_cfg.enable_direct_to_display = false;
  idle_cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  idle_cfg.idle_after = zx::sec(10);
  CreateImporter(idle_cfg);
  EXPECT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 3});
  ASSERT_TRUE(coll.registered_ok);

  const zx::time_monotonic t0 = ImageImporterImplTestPeer::LastFrameTime(*importer_);
  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                    reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(img->gpu_state(), ImportState::kQueued);

  // Timer before `idle_after` does not mark idle.
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, t0 + zx::sec(5));
  RunLoopUntilIdle();
  EXPECT_EQ(img->gpu_state(), ImportState::kQueued);

  // Timer at `>= idle_after` wakes the worker for Class 3 jobs.
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, t0 + zx::sec(10));
  RunLoopUntil([&] { return img->gpu_state() == ImportState::kReady; });
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  // Composing a frame resets `idle_` to false and re-arms the idle timer.
  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kGpuForced,
  });
  EXPECT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));
  auto img_after_frame = importer_->ImportImage(
      MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(img_after_frame->gpu_state(), ImportState::kQueued);

  // 2. `kNever`: stamp-0 jobs never run until named by a present.
  ImageImporterImpl::Config never_cfg;
  never_cfg.enable_direct_to_display = false;
  never_cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(never_cfg);
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  auto coll2 = RegisterCollection(CollectionSpec{.buffer_count = 2});
  ASSERT_TRUE(coll2.registered_ok);

  auto img2 = importer_->ImportImage(MakeMetadata(coll2.id, 0), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  importer_->OnDisplayConfigLatched(display::WireConfigStamp{1});
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, async::Now(dispatcher()) + zx::sec(60));
  RunLoopUntilIdle();
  EXPECT_EQ(img2->gpu_state(), ImportState::kQueued);

  ImportedImage* arr2[] = {img2.get()};
  (void)importer_->SignalWhenReady(arr2);
  RunLoopUntil([&] { return img2->gpu_state() == ImportState::kReady; });
}

TEST_F(ImageImporterImplTest, CleanUpReapsUnsampledGpuImagesOffMainAndSampledOnMain) {
  for (const uint8_t workers : {uint8_t{1}, uint8_t{0}}) {
    SCOPED_TRACE(workers);
    ImageImporterImpl::Config cfg;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    cfg.worker_pool_size = workers;
    CreateImporter(cfg);

    auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(coll.registered_ok);
    const uint32_t unsampled_off_main_before = renderer_->unsampled_off_main_destructions();

    const auto import_ready = [&](uint32_t vmo_index) {
      auto img = importer_->ImportImage(MakeMetadata(coll.id, vmo_index),
                                        ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
      ImportedImage* arr[] = {img.get()};
      if (workers == 0) {
        importer_->PrepareForGpuComposition(arr);
      }
      RunLoopUntil([&] {
        return img->gpu_state() == ImportState::kReady &&
               img->display_state() == ImportState::kReady;
      });
      return img;
    };
    auto unsampled = import_ready(0);
    renderer_->set_default_sampled(true);
    auto sampled = import_ready(1);
    renderer_->set_default_sampled(false);
    ASSERT_EQ(renderer_->live_gpu_images(), 2u);

    // `CleanUp()` runs inline on main. The sampled image is destroyed there; the unsampled one is
    // reaped by a worker when there is one, and otherwise also destroyed on main.
    importer_->ReleaseImage(sampled);
    EXPECT_EQ(renderer_->live_gpu_images(), 1u);
    importer_->ReleaseImage(unsampled);
    RunLoopUntil([&] { return renderer_->live_gpu_images() == 0u; });
    EXPECT_EQ(renderer_->unsampled_off_main_destructions() - unsampled_off_main_before,
              workers > 0 ? 1u : 0u);
    EXPECT_EQ(renderer_->off_main_destructions(), 0u);
  }
}

TEST_F(ImageImporterImplTest, ZeroWorkersRunsOneGpuJobPerDispatcherTurn) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.worker_pool_size = 0;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 3});
  ASSERT_TRUE(coll.registered_ok);

  next_wakeup_time_ = async::Now(dispatcher());
  auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  auto img2 = importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(img1->gpu_state(), ImportState::kQueued);
  EXPECT_EQ(img2->gpu_state(), ImportState::kQueued);

  uint32_t ready_when_interleaved_task_ran = 99;
  renderer_->SetCreateGpuImageHook(
      [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
        if (meta.identifier == img1->id()) {
          // Post an interleaved task onto main while the first inline GPU job runs; because
          // `worker_pool_size == 0` runs at most one GPU job per `RunDispatcher()` task and
          // re-posts, this task runs before `img2` starts.
          async::PostTask(dispatcher(), [&] {
            ready_when_interleaved_task_ran = (img1->gpu_state() == ImportState::kReady ? 1u : 0u) +
                                              (img2->gpu_state() == ImportState::kReady ? 1u : 0u);
          });
        }
        return r.MakeTrackedImage(meta.identifier);
      });

  next_wakeup_time_.reset();
  async::PostTask(dispatcher(), [&] { importer_->OnCpuWorkDone(); });
  RunLoopUntil([&] { return img2->gpu_state() == ImportState::kReady; });
  EXPECT_EQ(ready_when_interleaved_task_ran, 1u);
}

TEST_F(ImageImporterImplTest,
       ReleaseWhileGpuAndDisplayInFlightStillReportsFailureAndCleansUpOnMain) {
  ImageImporterImpl::Config cfg;
  cfg.import_kinds = ImportKinds::kConcurrent;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2, .size_bytes = 16384});
  ASSERT_TRUE(coll.registered_ok);

  libsync::Completion gpu_entered;
  libsync::Completion allow_gpu;
  renderer_->SetCreateGpuImageHook(
      [&](ControllableRenderer&, const allocation::ImageMetadata&,
          uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
        gpu_entered.Signal();
        allow_gpu.Wait();
        return fit::error(ImportImageError::kGpuImportFailed);
      });

  libsync::Completion disp_entered;
  libsync::Completion allow_disp;
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        disp_entered.Signal();
        allow_disp.Wait();
      });

  std::atomic<bool> failure_called{false};
  auto img = importer_->ImportImage(
      MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_,
      [&](allocation::GlobalImageId, ImportImageError) { failure_called.store(true); });
  ImportedImage* arr[] = {img.get()};
  zx::event ev = importer_->SignalWhenReady(arr);
  ASSERT_TRUE(ev.is_valid());

  RunLoopUntil([&] { return gpu_entered.signaled() && disp_entered.signaled(); });

  // Release from a separate session thread while BOTH display and GPU imports are `kImporting`,
  // and mark the collection released by `Allocator` so `CleanUp()` tears down the collection to
  // `kReleased` on main while `OnDisplayImportComplete()` runs on `reply_loop_`.
  std::thread session_releaser([&] { importer_->ReleaseImage(img); });
  session_releaser.join();
  EXPECT_TRUE(img->released());
  importer_->ReleaseBufferCollection(coll.id, allocation::BufferCollectionUsage::kClientImage);

  allow_gpu.Signal();
  allow_disp.Signal();

  RunLoopUntil([&] {
    return img->display_state() == ImportState::kReleased &&
           img->gpu_state() == ImportState::kReleased;
  });
  // The worker posts `on_failure` and the coordinator counts `ReleaseImage()` on their own threads,
  // possibly after `CleanUp()` on main has already marked both sides `kReleased`.
  RunLoopUntil([&] { return failure_called.load(); });
  RunLoopUntil([&] { return mock_coordinator_->release_image_count() == 1u; });
  RunLoopUntilIdle();

  EXPECT_EQ(ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
  EXPECT_EQ(mock_coordinator_->release_image_count(), 1u);
}

TEST_F(ImageImporterImplTest, DeduplicationWastedCountersAndInspectMetrics) {
  ImageImporterImpl::Config cfg;
  cfg.import_kinds = ImportKinds::kConcurrent;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg, "kinds=concurrent,never_shown=when_free");

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 6, .size_bytes = 4096});
  ASSERT_TRUE(coll.registered_ok);

  // `used_direct` is presented and composed direct-to-display after deduplicating a duplicate span;
  // its GPU import was never sampled (`wasted_gpu_imports == 1`, `wasted_display_imports == 0`).
  auto used_direct =
      importer_->ImportImage(MakeMetadata(coll.id, 0, 32, 32),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  // `never_used` finishes both imports and is released unused (`wasted_display == 1`,
  // `wasted_gpu == 1`).
  auto never_used =
      importer_->ImportImage(MakeMetadata(coll.id, 1, 32, 32),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);

  // `sampled_img` has its GPU image marked sampled (`gpu_frames_ == 0`), proving `WasSampled()`
  // suppresses `wasted_gpu_imports`.
  // GPU images are created asynchronously on a worker, so wait for the neighboring GPU imports
  // to finish before toggling `set_default_sampled()` around `sampled_img`'s import.
  RunLoopUntil([&] {
    return used_direct->gpu_state() == ImportState::kReady &&
           never_used->gpu_state() == ImportState::kReady;
  });
  renderer_->set_default_sampled(true);
  auto sampled_img =
      importer_->ImportImage(MakeMetadata(coll.id, 2, 32, 32),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] { return sampled_img->gpu_state() == ImportState::kReady; });
  renderer_->set_default_sampled(false);

  // `gpu_composed` is composed in a non-direct frame (`gpu_frames_ == 1`), proving `gpu_frames_ >
  // 0` suppresses `wasted_gpu_imports`.
  auto gpu_composed =
      importer_->ImportImage(MakeMetadata(coll.id, 3, 32, 32),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);

  RunLoopUntil([&] {
    return used_direct->display_state() == ImportState::kReady &&
           used_direct->gpu_state() == ImportState::kReady &&
           never_used->display_state() == ImportState::kReady &&
           never_used->gpu_state() == ImportState::kReady &&
           sampled_img->display_state() == ImportState::kReady &&
           sampled_img->gpu_state() == ImportState::kReady &&
           gpu_composed->display_state() == ImportState::kReady &&
           gpu_composed->gpu_state() == ImportState::kReady;
  });

  // Live Inspect gauges reflect 4 allocated images (`4 * 4096 == 16384` bytes).
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    const auto* cfg_node = node->GetByPath({"config"});
    ASSERT_NE(cfg_node, nullptr);
    EXPECT_EQ(GetInspectString(*cfg_node, "image_import_policy"),
              "kinds=concurrent,never_shown=when_free");
    EXPECT_EQ(GetInspectString(*cfg_node, "import_kinds"), "concurrent");
    EXPECT_EQ(GetInspectString(*cfg_node, "never_shown_imports"), "when_free");
    EXPECT_TRUE(GetInspectBool(*cfg_node, "enable_direct_to_display"));

    // `CreateLazyValues()` splices live gauges directly onto `image_import`.
    EXPECT_EQ(GetInspectUint(*node, "live_images"), 4u);
    EXPECT_EQ(GetInspectUint(*node, "total_imported_bytes"), 16384u);
  }

  ImportedImage* dup_span[] = {used_direct.get(), nullptr, used_direct.get(), used_direct.get()};
  utils::PmrStackArena<256> arena;
  std::pmr::vector<ImportedImage*> unique(arena.resource());
  DeduplicateImages(dup_span, unique);
  ASSERT_EQ(unique.size(), 1u);
  EXPECT_EQ(unique[0], used_direct.get());
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect, .images = unique});

  ImportedImage* gpu_comp_span[] = {gpu_composed.get()};
  importer_->OnFrameCommitted(
      FrameReport{.outcome = FrameOutcome::kGpuForced, .images = gpu_comp_span});

  // Compose reports for remaining outcomes to exercise Inspect counters.
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kTooManyLayers});
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kConfigRejected});
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuOnlyImage});
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDisplayImportFailed});

  // The first `OnCpuWorkDone()` consumes the frames composed above; a second one with no frame
  // composed in between records a skipped frame.
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  importer_->OnCpuWorkDone();
  RunLoopUntilIdle();
  importer_->OnDisplayConfigLatched(display::WireConfigStamp{99});

  // Drive async `SignalWhenReady()` waits on both `kWaitForImports` and `kOptimistic` images
  // on an unallocated collection so both `present_delay_*` histograms record samples.
  auto unalloc_coll = RegisterCollection(CollectionSpec{.auto_allocate = false, .buffer_count = 2});
  ASSERT_TRUE(unalloc_coll.registered_ok);
  auto delay_wait_img =
      importer_->ImportImage(MakeMetadata(unalloc_coll.id, 0),
                             ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto delay_opt_img = importer_->ImportImage(
      MakeMetadata(unalloc_coll.id, 1), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* delay_wait_arr[] = {delay_wait_img.get()};
  ImportedImage* delay_opt_arr[] = {delay_opt_img.get()};
  zx::event delay_wait_ev = importer_->SignalWhenReady(delay_wait_arr);
  zx::event delay_opt_ev = importer_->SignalWhenReady(delay_opt_arr);
  ASSERT_TRUE(delay_wait_ev.is_valid());
  ASSERT_TRUE(delay_opt_ev.is_valid());
  fake_sysmem_->CompleteAllocation(unalloc_coll.sysmem_index);
  RunLoopUntil([&] {
    return delay_wait_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK &&
           delay_opt_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK &&
           delay_opt_img->display_state() == ImportState::kReady &&
           delay_opt_img->gpu_state() == ImportState::kReady;
  });
  // Mark `delay_wait_img` and `delay_opt_img` as direct- and GPU-used so releasing them does not
  // alter the wasted-import counts tested below.
  ImportedImage* delay_used_arr[] = {delay_wait_img.get(), delay_opt_img.get()};
  importer_->OnFrameCommitted(
      FrameReport{.outcome = FrameOutcome::kDirect, .images = delay_used_arr});
  importer_->OnFrameCommitted(
      FrameReport{.outcome = FrameOutcome::kGpuForced, .images = delay_used_arr});

  importer_->ReleaseImage(used_direct);
  importer_->ReleaseImage(never_used);
  importer_->ReleaseImage(sampled_img);
  importer_->ReleaseImage(gpu_composed);
  importer_->ReleaseImage(delay_wait_img);
  importer_->ReleaseImage(delay_opt_img);
  RunLoopUntilIdle();

  const auto root = ReadInspectRoot();
  const auto* node = root.GetByPath({"image_import"});
  ASSERT_NE(node, nullptr);
  EXPECT_EQ(GetInspectUint(*node, "frames_direct"), 2u);
  EXPECT_EQ(GetInspectUint(*node, "frames_gpu_forced"), 2u);
  EXPECT_EQ(GetInspectUint(*node, "frames_fallback_too_many_layers"), 1u);
  EXPECT_EQ(GetInspectUint(*node, "frames_fallback_config_rejected"), 1u);
  EXPECT_EQ(GetInspectUint(*node, "frames_fallback_gpu_only_image"), 1u);
  EXPECT_EQ(GetInspectUint(*node, "frames_fallback_display_import_failed"), 1u);
  EXPECT_EQ(GetInspectUint(*node, "frames_skipped"), 1u);
  EXPECT_GE(GetInspectUint(*node, "predictions_correct"), 1u);
  EXPECT_GE(GetInspectUint(*node, "predictions_wrong"), 1u);
  EXPECT_EQ(GetInspectUint(*node, "wasted_display_imports"), 3u);
  EXPECT_EQ(GetInspectUint(*node, "wasted_gpu_imports"), 2u);
  EXPECT_EQ(GetInspectUint(*node, "live_images"), 0u);
  EXPECT_EQ(GetInspectUint(*node, "total_imported_bytes"), 0u);
  EXPECT_GE(GetInspectHistogramCount(*node, "frame_blocked_total_us"), 1u);
  EXPECT_GE(GetInspectHistogramCount(*node, "frame_blocked_display_sent_us"), 1u);
  EXPECT_GE(GetInspectHistogramCount(*node, "frame_blocked_display_in_flight_us"), 1u);
  EXPECT_GE(GetInspectHistogramCount(*node, "frame_blocked_gpu_us"), 1u);
  EXPECT_GE(GetInspectHistogramCount(*node, "present_delay_wait_for_imports_us"), 1u);
  EXPECT_GE(GetInspectHistogramCount(*node, "present_delay_optimistic_us"), 1u);
  EXPECT_GE(GetInspectHistogramCount(*node, "worker_jobs_per_wakeup"), 1u);
}

TEST_F(ImageImporterImplTest, DeduplicateImagesPreservesOrderAcrossLinearAndHashPaths) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 40});
  ASSERT_TRUE(coll.registered_ok);

  std::vector<std::shared_ptr<ImportedImage>> owned;
  owned.reserve(40);
  for (uint32_t i = 0; i < 40; ++i) {
    owned.push_back(importer_->ImportImage(
        MakeMetadata(coll.id, i), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr));
  }

  // `> 32` entries exercises the `std::pmr::unordered_set` branch in `DeduplicateImages()`.
  std::vector<ImportedImage*> with_dups;
  for (uint32_t i = 0; i < 40; ++i) {
    with_dups.push_back(owned[i].get());
    with_dups.push_back(owned[i / 2].get());
    if (i % 5 == 0) {
      with_dups.push_back(nullptr);
    }
  }

  utils::PmrStackArena<4096> arena;
  std::pmr::vector<ImportedImage*> unique(arena.resource());
  DeduplicateImages(with_dups, unique);
  std::vector<ImportedImage*> expected;
  expected.reserve(40);
  for (const auto& img : owned) {
    expected.push_back(img.get());
  }
  EXPECT_EQ(std::vector<ImportedImage*>(unique.begin(), unique.end()), expected);
}

TEST_F(ImageImporterImplTest, MultiThreadedConcurrentSessionsWorkersAndFramesStress) {
  ImageImporterImpl::Config cfg;
  cfg.display_reply_thread = true;
  cfg.worker_pool_size = 2;
  cfg.import_kinds = ImportKinds::kConcurrent;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 16, .size_bytes = 16384});
  ASSERT_TRUE(coll.registered_ok);

  std::mutex shared_images_mutex;
  std::vector<std::shared_ptr<ImportedImage>> active_frame_images;
  std::atomic<int> sessions_finished{0};

  constexpr int kSessionThreads = 3;
  constexpr int kImagesPerSession = 25;
  std::vector<std::thread> session_threads;
  session_threads.reserve(kSessionThreads);

  for (int t = 0; t < kSessionThreads; ++t) {
    session_threads.emplace_back([&, t] {
      async::Loop session_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
      auto holder = std::make_shared<utils::UnownedDispatcherHolder>(session_loop.dispatcher());
      for (int i = 0; i < kImagesPerSession; ++i) {
        const auto policy =
            (t == 0) ? ImageReadinessPolicy::kOptimistic : ImageReadinessPolicy::kWaitForImports;
        auto img = importer_->ImportImage(MakeMetadata(coll.id, static_cast<uint32_t>(i % 16)),
                                          policy, holder, nullptr);
        ImportedImage* arr[] = {img.get(), img.get()};
        zx::event ev = importer_->SignalWhenReady(arr);
        if (i % 3 == 0 && ev.is_valid()) {
          EXPECT_EQ(ev.wait_one(ZX_EVENT_SIGNALED, zx::deadline_after(zx::sec(10)), nullptr),
                    ZX_OK);
        }
        if (i % 2 == 0) {
          std::scoped_lock lock(shared_images_mutex);
          active_frame_images.push_back(img);
        } else {
          // Exercise concurrent off-main `ReleaseImage()` on images not in the published scene.
          importer_->ReleaseImage(img);
        }
      }
      session_loop.RunUntilIdle();
      sessions_finished.fetch_add(1, std::memory_order_release);
    });
  }

  // Pump frames and cleanup on main concurrently with session and worker threads.
  uint64_t stamp = 1;
  while (sessions_finished.load(std::memory_order_acquire) < kSessionThreads) {
    std::shared_ptr<ImportedImage> to_release_on_main;
    std::vector<std::shared_ptr<ImportedImage>> snapshot;
    {
      std::scoped_lock lock(shared_images_mutex);
      if (active_frame_images.size() > 8 && stamp % 3 == 0) {
        to_release_on_main = std::move(active_frame_images.back());
        active_frame_images.pop_back();
      }
      snapshot = active_frame_images;
    }
    if (to_release_on_main) {
      importer_->ReleaseImage(to_release_on_main);
    }

    std::vector<ImportedImage*> raw;
    raw.reserve(snapshot.size());
    for (const auto& sp : snapshot) {
      if (!sp->released()) {
        raw.push_back(sp.get());
      }
    }
    utils::PmrStackArena<1024> arena;
    std::pmr::vector<ImportedImage*> unique(arena.resource());
    DeduplicateImages(raw, unique);

    if (!unique.empty()) {
      if (stamp % 2 == 0 && importer_->CheckDisplayStates(unique) == FrameOutcome::kDirect) {
        const FrameOutcome outcome = importer_->PrepareForDirectToDisplay(unique);
        importer_->OnFrameCommitted(FrameReport{
            .outcome = outcome,
            .images = unique,
            .config_stamp = display::WireConfigStamp{stamp},
            .target_presentation_time = async::Now(dispatcher()) + zx::msec(8),
            .vsync_interval = zx::msec(8),
        });
      } else {
        importer_->PrepareForGpuComposition(unique);
        importer_->OnFrameCommitted(
            FrameReport{.outcome = FrameOutcome::kTooManyLayers, .images = unique});
      }
      importer_->OnCpuWorkDone();
      RunLoopUntilIdle();
      importer_->OnDisplayConfigLatched(display::WireConfigStamp{stamp});
      ++stamp;
    }
    RunLoopUntilIdle();
  }

  for (auto& th : session_threads) {
    th.join();
  }
  for (const auto& sp : active_frame_images) {
    if (!sp->released()) {
      importer_->ReleaseImage(sp);
    }
  }

  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_GT(GetInspectUint(*node, "worker_wakeups"), 0u);
    EXPECT_GT(GetInspectUint(*node, "worker_jobs_completed"), 0u);
  }

  importer_->StopOnMain();
  active_frame_images.clear();

  EXPECT_EQ(renderer_->live_gpu_images(), 0u);
  EXPECT_EQ(renderer_->live_gpu_collections(), 0u);
  EXPECT_EQ(renderer_->off_main_destructions(), 0u);
}

TEST_F(ImageImporterImplTest, LiveQueueAndInFlightInspectGaugesAndReleasePruning) {
  ImageImporterImpl::Config cfg;
  cfg.import_kinds = ImportKinds::kConcurrent;
  cfg.display_import_cap = 1;
  cfg.worker_pool_size = 1;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 4, .size_bytes = 16384});
  ASSERT_TRUE(coll.registered_ok);

  libsync::Completion disp_entered;
  libsync::Completion allow_disp;
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        disp_entered.Signal();
        allow_disp.Wait();
      });

  libsync::Completion gpu_entered;
  libsync::Completion allow_gpu;
  renderer_->SetCreateGpuImageHook(
      [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
        gpu_entered.Signal();
        allow_gpu.Wait();
        return r.MakeTrackedImage(meta.identifier);
      });

  auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 0),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto img2 = importer_->ImportImage(MakeMetadata(coll.id, 1),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto img3 = importer_->ImportImage(MakeMetadata(coll.id, 2),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  RunLoopUntil([&] { return disp_entered.signaled() && gpu_entered.signaled(); });
  RunLoopUntilIdle();

  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "in_flight_display_imports"), 1u);
    EXPECT_EQ(GetInspectUint(*node, "in_flight_gpu_jobs"), 1u);
    EXPECT_EQ(GetInspectUint(*node, "queued_display_jobs"), 2u);
    EXPECT_EQ(GetInspectUint(*node, "queued_gpu_jobs"), 2u);
  }

  // Releasing a still-queued image (`img3`) prunes its queue entries immediately in `CleanUp()`
  // without needing a later `ImportImage()`.
  std::weak_ptr<ImportedImage> weak_img3 = img3;
  importer_->ReleaseImage(img3);
  img3.reset();
  RunLoopUntilIdle();
  EXPECT_TRUE(weak_img3.expired());
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "queued_display_jobs"), 1u);
    EXPECT_EQ(GetInspectUint(*node, "queued_gpu_jobs"), 1u);
  }

  // Leave the hooks installed until the imports finish: the coordinator and worker threads are
  // still inside them, and once signaled the completions no longer block `img2`.
  allow_disp.Signal();
  allow_gpu.Signal();
  RunLoopUntil([&] {
    return img1->display_state() == ImportState::kReady &&
           img1->gpu_state() == ImportState::kReady &&
           img2->display_state() == ImportState::kReady && img2->gpu_state() == ImportState::kReady;
  });
  // The worker decrements `in_flight_gpu_jobs` after publishing `kReady`.
  RunLoopUntil([&] {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    return node != nullptr && GetInspectUint(*node, "in_flight_gpu_jobs") == 0u;
  });
  mock_coordinator_->set_import_image_fn(nullptr);
  renderer_->SetCreateGpuImageHook(nullptr);

  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_EQ(GetInspectUint(*node, "in_flight_display_imports"), 0u);
    EXPECT_EQ(GetInspectUint(*node, "in_flight_gpu_jobs"), 0u);
    EXPECT_EQ(GetInspectUint(*node, "queued_display_jobs"), 0u);
    EXPECT_EQ(GetInspectUint(*node, "queued_gpu_jobs"), 0u);
  }
}

TEST_F(ImageImporterImplTest, ReleaseQueuedClass3ImagePrunesQueueWithoutLaterImport) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  ASSERT_TRUE(coll.registered_ok);

  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports,
                                    reply_holder_, nullptr);
  ASSERT_EQ(img->display_state(), ImportState::kQueued);
  ASSERT_EQ(img->gpu_state(), ImportState::kQueued);

  std::weak_ptr<ImportedImage> weak_img = img;
  importer_->ReleaseImage(img);
  img.reset();
  RunLoopUntilIdle();
  EXPECT_TRUE(weak_img.expired());
}

TEST_F(ImageImporterImplTest, SteadySceneTakesNoImporterMutexesOnMain) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  cfg.idle_after = zx::sec(10);
  CreateImporter(cfg);

  auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  auto gpu_coll =
      RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 1});
  ASSERT_TRUE(disp_coll.registered_ok);
  ASSERT_TRUE(gpu_coll.registered_ok);

  auto disp_img = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto gpu_img = importer_->ImportImage(
      MakeMetadata(gpu_coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* init_arr[] = {disp_img.get(), gpu_img.get()};
  zx::event ev = importer_->SignalWhenReady(init_arr);
  if (ev.is_valid()) {
    RunLoopUntil([&] {
      return ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
    });
  }
  RunLoopUntilIdle();
  ASSERT_EQ(disp_img->display_state(), ImportState::kReady);
  ASSERT_EQ(disp_img->gpu_state(), ImportState::kReady);
  ASSERT_EQ(gpu_img->display_state(), ImportState::kUnsupported);
  ASSERT_EQ(gpu_img->gpu_state(), ImportState::kReady);

  RunWhileHoldingAllImporterMutexes([&] {
    // Direct-to-display steady cycle (including `PrepareForGpuComposition()`).
    ImportedImage* disp_arr[] = {disp_img.get()};
    EXPECT_FALSE(importer_->SignalWhenReady(disp_arr).is_valid());
    importer_->BeginFrame();
    EXPECT_EQ(importer_->CheckDisplayStates(disp_arr), FrameOutcome::kDirect);
    EXPECT_EQ(importer_->PrepareForDirectToDisplay(disp_arr), FrameOutcome::kDirect);
    importer_->PrepareForGpuComposition(disp_arr);
    const zx::time frame_now = async::Now(dispatcher());
    importer_->OnFrameCommitted(FrameReport{
        .outcome = FrameOutcome::kDirect,
        .images = disp_arr,
        .config_stamp = display::WireConfigStamp{10},
        .target_presentation_time = frame_now + zx::msec(8),
        .vsync_interval = zx::msec(8),
    });
    importer_->OnDisplayConfigLatched(display::WireConfigStamp{10});
    ImageImporterImplTestPeer::RunIdleTimer(*importer_, frame_now + zx::sec(15));
    EXPECT_TRUE(ImageImporterImplTestPeer::IsIdle(*importer_));
    importer_->OnCpuWorkDone();
    RunLoopUntilIdle();

    // Steady GPU-only scene across repeated `OnFrameCommitted()` -> `SignalWhenReady()` cycles must
    // also take none of the importer's mutexes when `queued_jobs_ == 0`.
    ImportedImage* gpu_arr[] = {gpu_img.get()};
    for (uint64_t stamp = 11; stamp <= 13; ++stamp) {
      EXPECT_FALSE(importer_->SignalWhenReady(gpu_arr).is_valid());
      importer_->BeginFrame();
      EXPECT_EQ(importer_->CheckDisplayStates(gpu_arr), FrameOutcome::kGpuOnlyImage);
      importer_->PrepareForGpuComposition(gpu_arr);
      importer_->OnFrameCommitted(FrameReport{
          .outcome = FrameOutcome::kGpuOnlyImage,
          .images = gpu_arr,
          .config_stamp = display::WireConfigStamp{stamp},
          .target_presentation_time = frame_now + zx::msec(8),
          .vsync_interval = zx::msec(8),
      });
      importer_->OnDisplayConfigLatched(display::WireConfigStamp{stamp});
      importer_->OnCpuWorkDone();
      RunLoopUntilIdle();
    }
  });
}

TEST_F(ImageImporterImplTest, UnpresentedSpareImageTakesNoMutexOnActiveFrames) {
  for (const NeverShownImports mode : {NeverShownImports::kWhenIdle, NeverShownImports::kNever}) {
    SCOPED_TRACE(::testing::Message() << "never_shown_imports=" << static_cast<uint32_t>(mode));
    ImageImporterImpl::Config cfg;
    cfg.never_shown_imports = mode;
    cfg.idle_after = zx::sec(10);
    CreateImporter(cfg);

    auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    auto gpu_coll =
        RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 1});
    ASSERT_TRUE(disp_coll.registered_ok);
    ASSERT_TRUE(gpu_coll.registered_ok);

    auto disp_img =
        importer_->ImportImage(MakeMetadata(disp_coll.id, 0), ImageReadinessPolicy::kWaitForImports,
                               reply_holder_, nullptr);
    auto gpu_img =
        importer_->ImportImage(MakeMetadata(gpu_coll.id, 0), ImageReadinessPolicy::kWaitForImports,
                               reply_holder_, nullptr);
    ImportedImage* init_arr[] = {disp_img.get(), gpu_img.get()};
    zx::event ev = importer_->SignalWhenReady(init_arr);
    if (ev.is_valid()) {
      RunLoopUntil([&] {
        return ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
      });
    }
    RunLoopUntilIdle();
    ASSERT_EQ(disp_img->display_state(), ImportState::kReady);
    ASSERT_EQ(disp_img->gpu_state(), ImportState::kReady);
    ASSERT_EQ(gpu_img->display_state(), ImportState::kUnsupported);
    ASSERT_EQ(gpu_img->gpu_state(), ImportState::kReady);

    // Import a spare swapchain buffer (`frame_stamp == 0`) while active (`idle_ == false`).
    // Both display and GPU jobs remain queued, keeping `queued_jobs_ > 0` while
    // `named_queued_jobs_ == 0`.
    auto spare_img =
        importer_->ImportImage(MakeMetadata(disp_coll.id, 1), ImageReadinessPolicy::kWaitForImports,
                               reply_holder_, nullptr);
    ASSERT_EQ(spare_img->display_state(), ImportState::kQueued);
    ASSERT_EQ(spare_img->gpu_state(), ImportState::kQueued);
    ASSERT_EQ(spare_img->frame_stamp(), 0u);

    RunWhileHoldingAllImporterMutexes([&] {
      // Active direct-to-display and GPU-only frames + vsyncs (`< idle_after`) + `OnCpuWorkDone()`
      // must take none of the importer's mutexes even while `spare_img` sits queued.
      ImportedImage* disp_arr[] = {disp_img.get()};
      ImportedImage* gpu_arr[] = {gpu_img.get()};
      for (uint64_t stamp = 1; stamp <= 3; ++stamp) {
        const zx::time frame_now = async::Now(dispatcher());
        EXPECT_FALSE(importer_->SignalWhenReady(disp_arr).is_valid());
        importer_->BeginFrame();
        EXPECT_EQ(importer_->CheckDisplayStates(disp_arr), FrameOutcome::kDirect);
        EXPECT_EQ(importer_->PrepareForDirectToDisplay(disp_arr), FrameOutcome::kDirect);
        importer_->OnFrameCommitted(FrameReport{
            .outcome = FrameOutcome::kDirect,
            .images = disp_arr,
            .config_stamp = display::WireConfigStamp{stamp},
            .target_presentation_time = frame_now + zx::msec(8),
            .vsync_interval = zx::msec(8),
        });
        importer_->OnCpuWorkDone();
        importer_->OnDisplayConfigLatched(display::WireConfigStamp{stamp});
        RunLoopUntilIdle();

        EXPECT_FALSE(importer_->SignalWhenReady(gpu_arr).is_valid());
        importer_->BeginFrame();
        EXPECT_EQ(importer_->CheckDisplayStates(gpu_arr), FrameOutcome::kGpuOnlyImage);
        importer_->PrepareForGpuComposition(gpu_arr);
        importer_->OnFrameCommitted(FrameReport{
            .outcome = FrameOutcome::kGpuOnlyImage,
            .images = gpu_arr,
            .config_stamp = display::WireConfigStamp{stamp + 10},
            .target_presentation_time = frame_now + zx::msec(16),
            .vsync_interval = zx::msec(8),
        });
        importer_->OnCpuWorkDone();
        importer_->OnDisplayConfigLatched(display::WireConfigStamp{stamp + 10});
        RunLoopUntilIdle();
      }

      if (mode == NeverShownImports::kNever) {
        // Under `kNever`, even a config latch and idle timer past `idle_after` must stay lock-free
        // and leave `spare_img` queued on both sides.
        importer_->OnDisplayConfigLatched(display::WireConfigStamp{13});
        ImageImporterImplTestPeer::RunIdleTimer(*importer_, async::Now(dispatcher()) + zx::sec(15));
        RunLoopUntilIdle();
      }
    });
    EXPECT_EQ(spare_img->display_state(), ImportState::kQueued);
    EXPECT_EQ(spare_img->gpu_state(), ImportState::kQueued);

    if (mode == NeverShownImports::kWhenIdle) {
      // Once `idle_after` elapses, the idle timer marks `spare_img` eligible and pre-imports it.
      ImageImporterImplTestPeer::RunIdleTimer(*importer_, async::Now(dispatcher()) + zx::sec(15));
      RunLoopUntil([&] {
        return spare_img->display_state() == ImportState::kReady &&
               spare_img->gpu_state() == ImportState::kReady;
      });
    }
  }
}

TEST_F(ImageImporterImplTest, OnGpuOnlyImagePresentedTakesNoMutexWithOnlySpareQueued) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  cfg.idle_after = zx::sec(10);
  CreateImporter(cfg);

  auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  ASSERT_TRUE(disp_coll.registered_ok);

  // Queue a never-presented spare image (`frame_stamp == 0`) while active (`idle_ == false`),
  // so `queued_jobs_ > 0` while `named_queued_jobs_ == 0`.
  auto spare_img = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ASSERT_EQ(spare_img->display_state(), ImportState::kQueued);
  ASSERT_EQ(spare_img->gpu_state(), ImportState::kQueued);

  RunWhileHoldingAllImporterMutexes([&] {
    // `OnGpuOnlyImagePresented()` must see `!HasEligibleQueuedJobs()` and return without
    // acquiring any importer mutex.
    ImageImporterImplTestPeer::OnGpuOnlyImagePresented(*importer_);
  });
  EXPECT_EQ(spare_img->display_state(), ImportState::kQueued);
  EXPECT_EQ(spare_img->gpu_state(), ImportState::kQueued);
}

TEST_F(ImageImporterImplTest, OnVsyncDispatchesDeferredNamedDisplayJobWhenGpuQueueEmpty) {
  for (const NeverShownImports mode : {NeverShownImports::kNever, NeverShownImports::kWhenIdle}) {
    SCOPED_TRACE(::testing::Message() << "never_shown_imports=" << static_cast<uint32_t>(mode));
    ImageImporterImpl::Config cfg;
    cfg.never_shown_imports = mode;
    cfg.import_kinds = ImportKinds::kConcurrent;
    cfg.idle_after = zx::sec(10);
    cfg.worker_pool_size = 1;
    CreateImporter(cfg);

    auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    ASSERT_TRUE(disp_coll.registered_ok);

    // Prepare one ready image so we can commit a frame and activate post-commit display deferral.
    auto committed_img =
        importer_->ImportImage(MakeMetadata(disp_coll.id, 0), ImageReadinessPolicy::kWaitForImports,
                               reply_holder_, nullptr);
    ImportedImage* committed_arr[] = {committed_img.get()};
    zx::event init_ev = importer_->SignalWhenReady(committed_arr);
    if (init_ev.is_valid()) {
      RunLoopUntil([&] {
        return init_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
      });
    }
    RunLoopUntilIdle();

    const zx::time frame_now = async::Now(dispatcher());
    importer_->BeginFrame();
    importer_->OnFrameCommitted(FrameReport{
        .outcome = FrameOutcome::kDirect,
        .images = committed_arr,
        .config_stamp = display::WireConfigStamp{1},
        .target_presentation_time = frame_now + zx::sec(10),
        .vsync_interval = zx::sec(10),
    });

    // Stamp a second image while display imports are deferred. Its GPU job completes on the worker,
    // leaving only `display_queue_` with a named job (`gpu_queue_` empty).
    auto named_img = importer_->ImportImage(
        MakeMetadata(disp_coll.id, 1), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    ImportedImage* named_arr[] = {named_img.get()};
    EXPECT_FALSE(importer_->SignalWhenReady(named_arr).is_valid());
    RunLoopUntil([&] { return named_img->gpu_state() == ImportState::kReady; });
    RunLoopUntilIdle();
    ASSERT_EQ(named_img->display_state(), ImportState::kQueued);
    ASSERT_NE(named_img->frame_stamp(), 0u);

    // Delivering a config latch for the committed stamp (well before `idle_after` so `kWhenIdle`
    // stays active) must see the named job in `display_queue_` and dispatch it to `kReady`.
    importer_->OnDisplayConfigLatched(display::WireConfigStamp{1});
    RunLoopUntil([&] { return named_img->display_state() == ImportState::kReady; });
  }
}

TEST_F(ImageImporterImplTest, RunDispatcherTakesNoMutexWhenIdleClearedBeforePostedTaskRuns) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  cfg.idle_after = zx::sec(10);
  cfg.worker_pool_size = 0;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  ASSERT_TRUE(coll.registered_ok);

  auto spare_img = importer_->ImportImage(
      MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ASSERT_EQ(spare_img->gpu_state(), ImportState::kQueued);
  ASSERT_EQ(spare_img->frame_stamp(), 0u);

  // Firing the idle timer sets `idle_ = true` and posts `RunDispatcher()`, without pumping the
  // loop.
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, async::Now(dispatcher()) + zx::sec(15));
  ASSERT_TRUE(ImageImporterImplTestPeer::DispatchPosted(*importer_));

  // A committed frame clears `idle_` back to `false` before the posted `RunDispatcher()` runs.
  const zx::time frame_now = async::Now(dispatcher());
  importer_->OnFrameCommitted(FrameReport{
      .outcome = FrameOutcome::kGpuForced,
      .images = {},
      .config_stamp = display::WireConfigStamp{2},
      .target_presentation_time = frame_now + zx::msec(8),
      .vsync_interval = zx::msec(8),
  });

  // Pumping the already-posted `RunDispatcher()` task must hit `!HasEligibleQueuedJobs()` and
  // return without taking any importer mutex or claiming `spare_img`.
  RunWhileHoldingAllImporterMutexes([&] { RunLoopUntilIdle(); });
  EXPECT_EQ(spare_img->gpu_state(), ImportState::kQueued);
}

TEST_F(ImageImporterImplTest,
       OnFrameCommittedTakesNoMutexForAlreadyStampedOptimisticImageWithGpuQueued) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kNever;
  cfg.worker_pool_size = 0;
  CreateImporter(cfg);

  auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  ASSERT_TRUE(disp_coll.registered_ok);

  auto img = importer_->ImportImage(MakeMetadata(disp_coll.id, 0),
                                    ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* arr[] = {img.get()};
  EXPECT_FALSE(importer_->SignalWhenReady(arr).is_valid());
  ASSERT_NE(img->frame_stamp(), 0u);

  // Complete only the display import on the frame path, leaving the GPU job `kQueued`.
  importer_->BeginFrame();
  ASSERT_EQ(importer_->PrepareForDirectToDisplay(arr), FrameOutcome::kDirect);
  ASSERT_EQ(img->display_state(), ImportState::kReady);
  ASSERT_EQ(img->gpu_state(), ImportState::kQueued);

  // Because `img` is already stamped (`frame_stamp() != 0`), `OnFrameCommitted()` must skip
  // locking `queue_mutex_` even though `img`'s GPU job is still queued.
  const zx::time frame_now = async::Now(dispatcher());
  RunWhileHoldingAllImporterMutexes([&] {
    importer_->OnFrameCommitted(FrameReport{
        .outcome = FrameOutcome::kDirect,
        .images = arr,
        .config_stamp = display::WireConfigStamp{1},
        .target_presentation_time = frame_now + zx::msec(8),
        .vsync_interval = zx::msec(8),
    });
  });
  EXPECT_EQ(img->gpu_state(), ImportState::kQueued);
}

TEST_F(ImageImporterImplTest,
       PrepareForGpuCompositionRunsUnclaimedQueuedJobInlineAndReportsFailure) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
  ASSERT_TRUE(coll.registered_ok);

  // 1. Unclaimed `kQueued` image runs inline on main without pumping the loop.
  auto ok_img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                       reply_holder_, nullptr);
  ASSERT_EQ(ok_img->gpu_state(), ImportState::kQueued);

  importer_->BeginFrame();
  ImportedImage* ok_arr[] = {ok_img.get()};
  importer_->PrepareForGpuComposition(ok_arr);
  EXPECT_EQ(ok_img->gpu_state(), ImportState::kReady);
  EXPECT_NE(ok_img->gpu_image(), nullptr);
  EXPECT_GT(ImageImporterImplTestPeer::CurrentFrameGpuWait(*importer_), zx::duration{0});
  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_GT(GetInspectUint(*node, "prepare_for_gpu_composition_ns"), 0u);
    EXPECT_EQ(GetInspectHistogramCount(*node, "image_wait_gpu_us"), 1u);
  }

  // 2. Inline `CreateGpuImage()` failure marks `kFailed` and posts `on_failure(kGpuImportFailed)`.
  renderer_->SetCreateGpuImageHook(
      [](ControllableRenderer&, const allocation::ImageMetadata&, uint64_t) {
        return fit::error(ImportImageError::kGpuImportFailed);
      });
  std::optional<ImportImageError> err;
  auto fail_img = importer_->ImportImage(
      MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic, reply_holder_,
      [&](allocation::GlobalImageId, ImportImageError e) { err = e; });
  ASSERT_EQ(fail_img->gpu_state(), ImportState::kQueued);

  ImportedImage* fail_arr[] = {fail_img.get()};
  importer_->PrepareForGpuComposition(fail_arr);
  EXPECT_EQ(fail_img->gpu_state(), ImportState::kFailed);
  EXPECT_EQ(fail_img->gpu_error(), ImportImageError::kGpuImportFailed);
  RunLoopUntil([&] { return err.has_value(); });
  EXPECT_EQ(*err, ImportImageError::kGpuImportFailed);
  renderer_->SetCreateGpuImageHook(nullptr);
}

TEST_F(ImageImporterImplTest, SignalWhenReadyMultiImageMultiWaiterEmptyAndCleanUpDrain) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.worker_pool_size = 1;
  cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 4});
  ASSERT_TRUE(coll.registered_ok);

  // 1. Empty and null-only spans return an invalid event.
  EXPECT_FALSE(importer_->SignalWhenReady({}).is_valid());
  ImportedImage* null_only[] = {nullptr};
  EXPECT_FALSE(importer_->SignalWhenReady(null_only).is_valid());

  // 2. Multi-image `SignalWhenReady({img_a, img_b})` waits for BOTH images (`countdown == 2`),
  // and two separate `SignalWhenReady()` calls on one image both signal.
  libsync::Completion a_entered;
  libsync::Completion allow_a;
  libsync::Completion b_entered;
  libsync::Completion allow_b;
  renderer_->SetCreateGpuImageHook(
      [&](ControllableRenderer& r, const allocation::ImageMetadata& meta, uint64_t) {
        if (meta.vmo_index == 0) {
          a_entered.Signal();
          allow_a.Wait();
        } else if (meta.vmo_index == 1) {
          b_entered.Signal();
          allow_b.Wait();
        }
        return r.MakeTrackedImage(meta.identifier);
      });

  auto img_a = importer_->ImportImage(
      MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  auto img_b = importer_->ImportImage(
      MakeMetadata(coll.id, 1), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);

  ImportedImage* pair_arr[] = {img_a.get(), img_b.get()};
  zx::event pair_ev = importer_->SignalWhenReady(pair_arr);
  ASSERT_TRUE(pair_ev.is_valid());

  ImportedImage* single_b_arr[] = {img_b.get()};
  zx::event extra_waiter_ev = importer_->SignalWhenReady(single_b_arr);
  ASSERT_TRUE(extra_waiter_ev.is_valid());

  a_entered.Wait();
  allow_a.Signal();
  RunLoopUntil([&] { return img_a->gpu_state() == ImportState::kReady; });
  b_entered.Wait();
  // `img_a` finished, but `img_b` is still importing -> neither event is signaled yet.
  EXPECT_EQ(pair_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);
  EXPECT_EQ(extra_waiter_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);

  allow_b.Signal();
  RunLoopUntil([&] {
    return pair_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK &&
           extra_waiter_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
  });
  renderer_->SetCreateGpuImageHook(nullptr);

  // 3. Releasing an unallocated image with a pending waiter drains `pending_` in `CleanUp()`,
  // signaling the event and allowing `~ImportedImage()` without hitting its empty-pending check.
  auto unalloc_coll = RegisterCollection(CollectionSpec{.auto_allocate = false, .buffer_count = 1});
  ASSERT_TRUE(unalloc_coll.registered_ok);

  auto doomed = importer_->ImportImage(MakeMetadata(unalloc_coll.id, 0),
                                       ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* doomed_arr[] = {doomed.get()};
  zx::event doomed_ev = importer_->SignalWhenReady(doomed_arr);
  ASSERT_TRUE(doomed_ev.is_valid());
  EXPECT_EQ(doomed_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);

  std::weak_ptr<ImportedImage> weak_doomed = doomed;
  importer_->ReleaseImage(doomed);
  doomed.reset();
  RunLoopUntilIdle();
  EXPECT_TRUE(weak_doomed.expired());
  EXPECT_EQ(doomed_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
}

TEST_F(ImageImporterImplTest, NonPredictedOptimisticGpuJobDemotedBelowWaitForImports) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = true;
  cfg.import_kinds = ImportKinds::kConcurrent;
  cfg.worker_pool_size = 0;
  cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 3});
  ASSERT_TRUE(coll.registered_ok);
  ASSERT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  // Defer execution until both images are stamped.
  next_wakeup_time_ = async::Now(dispatcher());
  auto opt_img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                        reply_holder_, nullptr);
  auto wait_img = importer_->ImportImage(
      MakeMetadata(coll.id, 1), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* both[] = {opt_img.get(), wait_img.get()};
  zx::event ev = importer_->SignalWhenReady(both);
  ASSERT_TRUE(ev.is_valid());
  RunLoopUntilIdle();
  ASSERT_EQ(opt_img->gpu_state(), ImportState::kQueued);
  ASSERT_EQ(wait_img->gpu_state(), ImportState::kQueued);

  // Under `PredictedNextKind() == JobKind::kDisplay`, `opt_img`'s non-predicted GPU job is
  // demoted from Class 1 to Class 2, so `wait_img`'s Class 1 GPU job runs ahead of it even though
  // `opt_img` has a smaller `image_id` and is `kOptimistic`.
  renderer_->TakeCreatedImageOrder();
  next_wakeup_time_.reset();
  importer_->OnCpuWorkDone();
  RunLoopUntil([&] {
    return opt_img->gpu_state() == ImportState::kReady &&
           wait_img->gpu_state() == ImportState::kReady;
  });

  const std::vector<uint64_t> expected_gpu_order = {wait_img->id().value(), opt_img->id().value()};
  EXPECT_EQ(renderer_->TakeCreatedImageOrder(), expected_gpu_order);
}

TEST_F(ImageImporterImplTest, ResolvePendingEntriesGpuOnlyHintWakesDeferredGpuJob) {
  ImageImporterImpl::Config cfg;
  cfg.import_kinds = ImportKinds::kPredictedKindFirst;
  cfg.worker_pool_size = 1;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
  auto unalloc_gpu_coll = RegisterCollection(
      CollectionSpec{.auto_allocate = false, .display_branch_succeeds = false, .buffer_count = 2});
  ASSERT_TRUE(disp_coll.registered_ok);
  ASSERT_TRUE(unalloc_gpu_coll.registered_ok);
  ASSERT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  // Block idle display dispatch with a tight wakeup so a queued display job keeps GPU deferred
  // (`gpu_jobs_deferred_ == true`) while `PredictedNextKind() == kDisplay`. Stamp `deferred_disp`
  // into Class 2 so `gpu_opt` (Class 2) ties it in `EnqueueLocked()` and stays deferred until
  // `OnGpuOnlyImagePresented()` flips `PredictedNextKind()` to `kGpu`.
  next_wakeup_time_ = async::Now(dispatcher());
  auto deferred_disp = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 0), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* disp_frame[] = {deferred_disp.get()};
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect, .images = disp_frame});
  RunLoopUntilIdle();
  ASSERT_EQ(deferred_disp->display_state(), ImportState::kQueued);
  ASSERT_TRUE(ImageImporterImplTestPeer::GpuJobsDeferred(*importer_));

  // Present a `kOptimistic` image on the unallocated `kGpuOnly` collection. Its `SignalWhenReady()`
  // waits on allocation; when allocation completes, `ResolvePendingEntries()` drains `pending_`,
  // latches `gpu_only_image_presented_`, and wakes the GPU worker despite `deferred_disp`.
  auto gpu_opt = importer_->ImportImage(MakeMetadata(unalloc_gpu_coll.id, 0),
                                        ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* opt_arr[] = {gpu_opt.get()};
  zx::event ev = importer_->SignalWhenReady(opt_arr);
  ASSERT_TRUE(ev.is_valid());
  EXPECT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  fake_sysmem_->CompleteAllocation(unalloc_gpu_coll.sysmem_index);
  RunLoopUntil([&] {
    return ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK &&
           gpu_opt->gpu_state() == ImportState::kReady;
  });
  EXPECT_TRUE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));
  EXPECT_EQ(deferred_disp->display_state(), ImportState::kQueued);
  next_wakeup_time_.reset();
}

TEST_P(ReplyThreadModeTest, PrepareForDirectToDisplayPipelinesMultipleMissingImports) {
  ImageImporterImpl::Config cfg;
  cfg.display_reply_thread = GetParam();
  cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 4});
  ASSERT_TRUE(coll.registered_ok);

  // 1. Both display imports are sent before waiting for either reply: while the single-threaded
  // coordinator handles `img0`'s `ImportImage()`, `img1` is already transitioned to `kImporting`
  // (its FIDL request has already been pipelined onto the channel before main blocks waiting).
  auto img0 = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  auto img1 = importer_->ImportImage(MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  ASSERT_EQ(img0->display_state(), ImportState::kQueued);
  ASSERT_EQ(img1->display_state(), ImportState::kQueued);

  std::atomic<uint32_t> calls{0};
  std::atomic<bool> saw_second_importing_during_first{false};
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        if (calls.fetch_add(1) == 0) {
          // Wait briefly if `img1` hasn't been sent yet, proving both calls are sent up front
          // before `PrepareForDirectToDisplay()` waits for the first reply.
          const zx::time deadline = zx::deadline_after(zx::sec(2));
          while (img1->display_state() != ImportState::kImporting &&
                 zx::clock::get_monotonic() < deadline) {
            zx::nanosleep(zx::deadline_after(zx::usec(50)));
          }
          saw_second_importing_during_first.store(img1->display_state() == ImportState::kImporting,
                                                  std::memory_order_relaxed);
        }
      });

  ImportedImage* both[] = {img0.get(), img1.get()};
  EXPECT_EQ(importer_->PrepareForDirectToDisplay(both), FrameOutcome::kDirect);
  EXPECT_TRUE(saw_second_importing_during_first.load(std::memory_order_relaxed));
  EXPECT_EQ(calls.load(), 2u);
  EXPECT_EQ(img0->display_state(), ImportState::kReady);
  EXPECT_EQ(img1->display_state(), ImportState::kReady);

  // 2. Mixed success/failure across two pipelined imports returns `kDisplayImportFailed`.
  calls.store(0);
  mock_coordinator_->set_import_image_fn(
      [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*) {
        if (calls.fetch_add(1) == 1) {
          mock_coordinator_->set_import_image_result(ZX_ERR_NOT_SUPPORTED);
        }
      });
  auto img2 = importer_->ImportImage(MakeMetadata(coll.id, 2), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  auto img3 = importer_->ImportImage(MakeMetadata(coll.id, 3), ImageReadinessPolicy::kOptimistic,
                                     reply_holder_, nullptr);
  ImportedImage* mixed[] = {img2.get(), img3.get()};
  EXPECT_EQ(importer_->PrepareForDirectToDisplay(mixed), FrameOutcome::kDisplayImportFailed);
  EXPECT_EQ(img2->display_state(), ImportState::kReady);
  EXPECT_EQ(img3->display_state(), ImportState::kFailed);

  mock_coordinator_->set_import_image_fn(nullptr);
  mock_coordinator_->set_import_image_result(ZX_OK);
}

TEST_F(ImageImporterImplTest, NeverShownWhenIdleDefersDisplayJobsUntilIdleTimer) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = true;
  cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  // Use a long `idle_after` so real wall-clock time during collection setup never fires
  // `idle_timer_task_` before the deterministic `RunIdleTimer()` calls below.
  cfg.idle_after = zx::sec(10);
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  ASSERT_TRUE(coll.registered_ok);

  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports,
                                    reply_holder_, nullptr);
  RunLoopUntilIdle();
  EXPECT_EQ(img->display_state(), ImportState::kQueued);

  const zx::time_monotonic t0 = ImageImporterImplTestPeer::LastFrameTime(*importer_);
  // Config latches and an early timer check before `idle_after` do not mark Scenic idle.
  importer_->OnDisplayConfigLatched(display::WireConfigStamp{1});
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, t0 + zx::sec(1));
  RunLoopUntilIdle();
  EXPECT_EQ(img->display_state(), ImportState::kQueued);

  // Firing the idle timer at or past `idle_after` marks Scenic idle and runs the Class 3 import
  // with no `OnDisplayConfigLatched()` event needed.
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, t0 + zx::sec(10));
  RunLoopUntil([&] { return img->display_state() == ImportState::kReady; });
}

TEST_F(ImageImporterImplTest, NeverShownWhenIdleDeadlineMovesWithNewFrames) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = true;
  cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  cfg.idle_after = zx::sec(10);
  CreateImporter(cfg);
  EXPECT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  ASSERT_TRUE(coll.registered_ok);

  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports,
                                    reply_holder_, nullptr);
  // First frame at `t0`: `CreateImporter()` already armed `idle_timer_task_`, and
  // `OnFrameCommitted()` updates `last_frame_time_` without cancelling/reposting on every frame.
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect});
  const zx::time_monotonic t0 = ImageImporterImplTestPeer::LastFrameTime(*importer_);
  EXPECT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  // Second frame at `t0 + 0.8 * idle_after` shifts `last_frame_time_` forward while the first
  // timer is still pending.
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect});
  ImageImporterImplTestPeer::SetLastFrameTime(*importer_, t0 + zx::sec(8));
  EXPECT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  // At `t0 + 1.2 * idle_after`, only 0.4 * idle_after elapsed since frame 2: must stay `kQueued`
  // and lazily re-arm `idle_timer_task_` for `t0 + 1.8 * idle_after`.
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, t0 + zx::sec(12));
  RunLoopUntilIdle();
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdle(*importer_));
  EXPECT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));
  EXPECT_EQ(ImageImporterImplTestPeer::IdleTimerDeadline(*importer_), t0 + zx::sec(18));
  EXPECT_EQ(img->display_state(), ImportState::kQueued);

  // At `t0 + 1.8 * idle_after`, the moved deadline elapses and runs the Class 3 display import.
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, t0 + zx::sec(18));
  RunLoopUntil([&] { return img->display_state() == ImportState::kReady; });
  EXPECT_TRUE(ImageImporterImplTestPeer::IsIdle(*importer_));
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));
}

TEST_F(ImageImporterImplTest, IdleTimerCancelledByStopOnMain) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = true;
  cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  cfg.idle_after = zx::sec(10);
  CreateImporter(cfg);

  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect});
  const zx::time_monotonic t0 = ImageImporterImplTestPeer::LastFrameTime(*importer_);
  ASSERT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));
  ASSERT_FALSE(ImageImporterImplTestPeer::IsIdle(*importer_));

  importer_->StopOnMain();
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  // Passing the deadline after `StopOnMain()` must not transition to idle or re-arm the timer.
  ImageImporterImplTestPeer::RunIdleTimer(*importer_, t0 + zx::sec(20));
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdle(*importer_));
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));
}

TEST_F(ImageImporterImplTest, RealIdleTimerTaskFiresOnDispatcherAndDispatchesDeferredImport) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.never_shown_imports = NeverShownImports::kWhenIdle;
  // Use `idle_after = 0` so the real `idle_timer_task_` handler fires immediately when the main
  // dispatcher runs, verifying timer wiring with zero wall-clock wait and no pre-expiry race.
  cfg.idle_after = zx::duration(0);
  CreateImporter(cfg);
  ASSERT_FALSE(ImageImporterImplTestPeer::IsIdle(*importer_));
  ASSERT_TRUE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 1});
  ASSERT_TRUE(coll.registered_ok);
  auto img = importer_->ImportImage(MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic,
                                    reply_holder_, nullptr);

  RunLoopUntil([&] {
    return ImageImporterImplTestPeer::IsIdle(*importer_) && img->gpu_state() == ImportState::kReady;
  });
  EXPECT_FALSE(ImageImporterImplTestPeer::IsIdleTimerPending(*importer_));
}

TEST_F(ImageImporterImplTest, CleanUpOfHigherPriorityGpuJobSchedulesWaitingDisplayJob) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = true;
  cfg.import_kinds = ImportKinds::kPredictedKindFirst;
  cfg.worker_pool_size = 0;
  cfg.never_shown_imports = NeverShownImports::kNever;
  CreateImporter(cfg);

  auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
  ASSERT_TRUE(disp_coll.registered_ok);
  ASSERT_FALSE(ImageImporterImplTestPeer::PredictedNextKindIsGpu(*importer_));

  // Give `disp_img` a Class 2 stamp (committed without deferral) so Class 1 `high_gpu` outranks
  // it, while once `high_gpu` is released `disp_img`'s display job beats its own GPU job on the
  // Class 2 tie (`PredictedNextKind() == JobKind::kDisplay`).
  auto disp_img = importer_->ImportImage(MakeMetadata(disp_coll.id, 0),
                                         ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  ImportedImage* frame_arr[] = {disp_img.get()};
  importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kDirect, .images = frame_arr});

  // `high_gpu` is on a display-capable collection whose display import is already `kReady`, so it
  // has only a queued GPU job and releasing it does not latch `gpu_only_image_presented_`.
  auto high_gpu = importer_->ImportImage(
      MakeMetadata(disp_coll.id, 1), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
  ImportedImage* high_gpu_arr[] = {high_gpu.get()};
  ASSERT_EQ(importer_->PrepareForDirectToDisplay(high_gpu_arr), FrameOutcome::kDirect);
  ASSERT_EQ(high_gpu->display_state(), ImportState::kReady);
  ASSERT_EQ(high_gpu->gpu_state(), ImportState::kQueued);

  // Seed a large first-GPU duration so `high_gpu` (10 s predicted) does not fit before the 5 s
  // wakeup, while `disp_img`'s display import (3 ms seed) fits immediately once `high_gpu` is
  // released.
  ImageImporterImplTestPeer::SeedFirstGpuImportDurationForTest(*importer_, zx::sec(10));
  next_wakeup_time_ = async::Now(dispatcher()) + zx::sec(5);

  zx::event ev = importer_->SignalWhenReady(high_gpu_arr);
  ASSERT_TRUE(ev.is_valid());
  RunLoopUntilIdle();
  // Class 1 `high_gpu` blocks Class 2 `disp_img`, and `high_gpu` itself is deferred by the wakeup.
  ASSERT_EQ(disp_img->display_state(), ImportState::kQueued);
  ASSERT_EQ(high_gpu->gpu_state(), ImportState::kQueued);

  // Releasing `high_gpu` drains its waiter and must schedule `RunDispatcher()` from `CleanUp()` so
  // `disp_img`'s display import runs immediately without waiting 5 seconds for
  // `wakeup_retry_task_`.
  importer_->ReleaseImage(high_gpu);
  high_gpu.reset();
  RunLoopUntil([&] { return disp_img->display_state() == ImportState::kReady; });
  EXPECT_EQ(ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
  EXPECT_LT(async::Now(dispatcher()), *next_wakeup_time_);
  next_wakeup_time_.reset();
}

TEST_F(ImageImporterImplTest, SignalWhenReadyRacingCollectionAllocationDoesNotHang) {
  for (const NeverShownImports mode : {NeverShownImports::kWhenIdle, NeverShownImports::kNever}) {
    SCOPED_TRACE(::testing::Message() << "never_shown_imports=" << static_cast<int>(mode));
    ImageImporterImpl::Config cfg;
    cfg.enable_direct_to_display = false;
    cfg.worker_pool_size = 1;
    cfg.never_shown_imports = mode;
    cfg.idle_after = zx::sec(60);
    CreateImporter(cfg);

    // Run several iterations racing a session thread's `SignalWhenReady()` against main's
    // `MaybeFinishCollectionAllocation()` so `kWaitForImports` never hangs without idle.
    for (int iter = 0; iter < 16; ++iter) {
      auto coll = RegisterCollection(CollectionSpec{.auto_allocate = false, .buffer_count = 1});
      ASSERT_TRUE(coll.registered_ok);

      auto img = importer_->ImportImage(
          MakeMetadata(coll.id, 0), ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);

      libsync::Completion start_race;
      zx::event ev;
      std::thread session([&] {
        start_race.Wait();
        ImportedImage* arr[] = {img.get()};
        ev = importer_->SignalWhenReady(arr);
      });

      start_race.Signal();
      fake_sysmem_->CompleteAllocation(coll.sysmem_index);
      RunLoopUntil([&] { return img->word().allocated; });
      session.join();

      if (ev.is_valid()) {
        RunLoopUntil([&] {
          return ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK;
        });
      }
      EXPECT_EQ(img->gpu_state(), ImportState::kReady);
    }
  }
}

TEST_F(ImageImporterImplTest, OffMainReleaseAndSignalAfterStopAndMainLoopDestruction) {
  std::shared_ptr<ImageImporterImpl> local_importer;
  std::shared_ptr<ImportedImage> held_img;
  {
    auto local_reply_loop = std::make_unique<async::Loop>(&kAsyncLoopConfigNoAttachToCurrentThread);
    auto local_renderer = std::make_shared<ControllableRenderer>();

    main_setter_.reset();
    std::thread isolated_main([&] {
      async::Loop local_main_loop(&kAsyncLoopConfigAttachToCurrentThread);
      utils::ScopedThreadDispatcherSetter setter(local_main_loop.dispatcher(),
                                                 local_main_loop.dispatcher());
      fidl::WireClient<fuchsia_sysmem2::Allocator> local_sysmem_allocator =
          fake_sysmem_->ConnectAllocator(local_main_loop.dispatcher());
      ImageImporterImpl::Config cfg;
      cfg.enable_direct_to_display = false;
      cfg.never_shown_imports = NeverShownImports::kNever;
      local_importer = ImageImporterImpl::New(
          cfg, local_main_loop.dispatcher(), /*coordinator=*/nullptr, *local_reply_loop,
          local_renderer, []() -> std::optional<zx::time> { return std::nullopt; }, inspect::Node(),
          "");

      const auto coll_id = allocation::GenerateUniqueBufferCollectionId();
      auto [sysmem_idx, token] = fake_sysmem_->CreateRootToken(CollectionSpec{.buffer_count = 1});
      std::optional<bool> ok;
      async::Executor exec(local_main_loop.dispatcher());
      exec.schedule_task(
          local_importer
              ->ImportBufferCollection(coll_id, local_sysmem_allocator, std::move(token),
                                       allocation::BufferCollectionUsage::kClientImage)
              .then([&ok](fpromise::result<>& res) { ok = res.is_ok(); }));
      while (!ok.has_value()) {
        local_main_loop.RunUntilIdle();
      }
      while (fake_sysmem_->GetStats(sysmem_idx).root_releases != 1u) {
        local_main_loop.RunUntilIdle();
      }

      held_img = local_importer->ImportImage(
          MakeMetadata(coll_id, 0), ImageReadinessPolicy::kWaitForImports, nullptr, nullptr);
      local_importer->StopOnMain();
      local_sysmem_allocator = {};
      local_main_loop.Shutdown();
    });
    isolated_main.join();
    // `local_main_loop` is now destroyed while `local_importer` and `held_img` remain alive.
    local_reply_loop->Shutdown();
    local_reply_loop.reset();
    main_setter_.emplace(dispatcher(), dispatcher());
  }

  // Calling `SignalWhenReady()` and `ReleaseImage()` from an off-main thread after `StopOnMain()`
  // and main-loop destruction must not post to the destroyed dispatcher; also directly exercise
  // `ScheduleDispatcher()` and `PostCleanUp()` against the closed `MainDispatcherGate`.
  std::thread off_main([&] {
    ImportedImage* arr[] = {held_img.get()};
    EXPECT_FALSE(local_importer->SignalWhenReady(arr).is_valid());
    local_importer->ReleaseImage(held_img);
    ImageImporterImplTestPeer::ExerciseClosedMainDispatcherGate(*local_importer, held_img->id());
    EXPECT_FALSE(ImageImporterImplTestPeer::DispatchPosted(*local_importer));
    held_img.reset();
    local_importer.reset();
  });
  off_main.join();
}

TEST_F(ImageImporterImplTest, StopOnMainReleasesRendererAndAllowsOffMainDestruction) {
  auto local_renderer = std::make_shared<ControllableRenderer>();
  std::weak_ptr<ControllableRenderer> weak_renderer = local_renderer;
  auto wakeup_capture = std::make_shared<int>(42);
  std::weak_ptr<int> weak_wakeup_capture = wakeup_capture;
  auto local_reply_loop = std::make_unique<async::Loop>(&kAsyncLoopConfigNoAttachToCurrentThread);

  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  auto local_importer = ImageImporterImpl::New(
      cfg, dispatcher(), /*coordinator=*/nullptr, *local_reply_loop, std::move(local_renderer),
      [cap = std::move(wakeup_capture)]() -> std::optional<zx::time> {
        (void)cap;
        return std::nullopt;
      },
      inspect::Node(), "");
  std::shared_ptr<ImageImporter> session_ref = local_importer;

  EXPECT_FALSE(weak_renderer.expired());
  EXPECT_FALSE(weak_wakeup_capture.expired());
  local_importer->StopOnMain();
  // `StopOnMain()` drops `renderer_` and `next_wakeup_` immediately even while a session still
  // holds `ImageImporter`.
  EXPECT_TRUE(weak_renderer.expired());
  EXPECT_TRUE(weak_wakeup_capture.expired());

  local_importer.reset();
  std::thread session_thread([ref = std::move(session_ref)]() mutable { ref.reset(); });
  session_thread.join();
  local_reply_loop->Shutdown();
}

TEST_F(ImageImporterImplTest, StopOnMainReapsUnsampledGpuImageOutsideQueueMutex) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  cfg.worker_pool_size = 1;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  auto coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
  ASSERT_TRUE(coll.registered_ok);

  class QueueMutexProbeGpuImage : public ImportedImage::GpuImage {
   public:
    QueueMutexProbeGpuImage(ImageImporterImpl* importer, std::atomic<bool>* destroyed,
                            std::atomic<bool>* destroyed_on_main,
                            std::atomic<bool>* queue_mutex_unlocked)
        : importer_(importer),
          destroyed_(destroyed),
          destroyed_on_main_(destroyed_on_main),
          queue_mutex_unlocked_(queue_mutex_unlocked) {}
    ~QueueMutexProbeGpuImage() override {
      auto lock = ImageImporterImplTestPeer::TryLockQueueMutex(*importer_);
      queue_mutex_unlocked_->store(lock.owns_lock(), std::memory_order_relaxed);
      destroyed_on_main_->store(utils::IsOnMainThread(), std::memory_order_relaxed);
      destroyed_->store(true, std::memory_order_relaxed);
    }

   private:
    ImageImporterImpl* importer_;
    std::atomic<bool>* destroyed_;
    std::atomic<bool>* destroyed_on_main_;
    std::atomic<bool>* queue_mutex_unlocked_;
  };

  std::atomic<bool> probe_destroyed{false};
  std::atomic<bool> destroyed_on_main{false};
  std::atomic<bool> queue_mutex_unlocked{false};
  libsync::Completion blocker_entered;
  libsync::Completion release_blocker;
  std::atomic<uint32_t> create_calls{0};
  renderer_->SetCreateGpuImageHook(
      [&](ControllableRenderer& r, const allocation::ImageMetadata& meta,
          uint64_t) -> fit::result<ImportImageError, std::unique_ptr<ImportedImage::GpuImage>> {
        if (create_calls.fetch_add(1) == 0) {
          return fit::ok(std::make_unique<QueueMutexProbeGpuImage>(
              importer_.get(), &probe_destroyed, &destroyed_on_main, &queue_mutex_unlocked));
        }
        blocker_entered.Signal();
        release_blocker.Wait();
        return r.MakeTrackedImage(meta.identifier);
      });

  // Import `probe_img` so it has an unsampled `QueueMutexProbeGpuImage`, then occupy the sole
  // worker with `blocker_img` so releasing `probe_img` leaves its slot queued in `reaper_queue_`
  // when `StopOnMain()` runs.
  auto probe_img = importer_->ImportImage(
      MakeMetadata(coll.id, 0), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  RunLoopUntil([&] { return probe_img->gpu_state() == ImportState::kReady; });

  auto blocker_img = importer_->ImportImage(
      MakeMetadata(coll.id, 1), ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
  blocker_entered.Wait();

  importer_->ReleaseImage(probe_img);
  EXPECT_FALSE(probe_destroyed.load(std::memory_order_relaxed));

  // Unblock the worker only after `StopOnMain()` sets `stopping_ = true` so the worker exits
  // without reaping `reaper_queue_`, leaving `StopOnMain()` to destroy `probe_img`'s slot on main.
  std::thread unblocker([&] {
    while (!ImageImporterImplTestPeer::IsStopping(*importer_)) {
      zx::nanosleep(zx::deadline_after(zx::usec(100)));
    }
    release_blocker.Signal();
  });
  importer_->StopOnMain();
  unblocker.join();

  EXPECT_TRUE(probe_destroyed.load(std::memory_order_relaxed));
  EXPECT_TRUE(destroyed_on_main.load(std::memory_order_relaxed));
  EXPECT_TRUE(queue_mutex_unlocked.load(std::memory_order_relaxed));
  renderer_->SetCreateGpuImageHook(nullptr);
}

TEST_F(ImageImporterImplTest, InlineGpuPathArmsDisplayDeferralTimeoutAndRefreshesDeferredFlag) {
  // 1. Dark display (`OnDisplayConfigLatched()` never arrives) with `worker_pool_size = 0`: running
  // a Class 1 GPU job inline unblocks a deferred Class 2 display job and arms
  // `undisplayed_frame_deferral_`'s timeout so the display job runs once the deadline elapses.
  {
    ImageImporterImpl::Config cfg;
    cfg.enable_direct_to_display = true;
    cfg.import_kinds = ImportKinds::kPredictedKindFirst;
    cfg.worker_pool_size = 0;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cfg);

    auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    auto gpu_coll =
        RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 2});
    ASSERT_TRUE(disp_coll.registered_ok);
    ASSERT_TRUE(gpu_coll.registered_ok);

    next_wakeup_time_ = async::Now(dispatcher());
    auto d2 = importer_->ImportImage(MakeMetadata(disp_coll.id, 0),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    auto g1 = importer_->ImportImage(MakeMetadata(gpu_coll.id, 0),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntilIdle();

    // Commit a frame referencing `d2` (giving `d2` Class 2 stamp 1) and arming deferral with a
    // short 20 ms deadline (and no vsync).
    ImportedImage* frame_imgs[] = {d2.get()};
    const zx::time now = async::Now(dispatcher());
    importer_->OnFrameCommitted(FrameReport{
        .outcome = FrameOutcome::kDirect,
        .images = frame_imgs,
        .config_stamp = display::WireConfigStamp{10},
        .target_presentation_time = now,
        .vsync_interval = zx::msec(20),
    });

    // Stamp `g1` into Class 1 (`kWaitForImports`), outranking Class 2 `d2`.
    ImportedImage* g1_arr[] = {g1.get()};
    zx::event g1_ev = importer_->SignalWhenReady(g1_arr);
    ASSERT_TRUE(g1_ev.is_valid());

    next_wakeup_time_.reset();
    importer_->OnCpuWorkDone();
    RunLoopUntil([&] { return g1->gpu_state() == ImportState::kReady; });
    EXPECT_EQ(g1_ev.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
    // Without calling `OnDisplayConfigLatched()` or `OnCpuWorkDone()`, the armed timeout expires
    // and runs `d2`.
    RunLoopUntil([&] { return d2->display_state() == ImportState::kReady; });
  }

  // 2. After an inline GPU job runs and leaves a deferred Class 2 display job ahead of a lower-
  // ranked Class 3 GPU job `g2`, `gpu_jobs_deferred_` is refreshed to true so releasing `d2`
  // wakes `g2` from `CleanUp()`.
  {
    ImageImporterImpl::Config cfg;
    cfg.enable_direct_to_display = true;
    cfg.import_kinds = ImportKinds::kPredictedKindFirst;
    cfg.worker_pool_size = 0;
    cfg.never_shown_imports = NeverShownImports::kWhenFree;
    CreateImporter(cfg);

    auto disp_coll = RegisterCollection(CollectionSpec{.buffer_count = 2});
    auto gpu_coll =
        RegisterCollection(CollectionSpec{.display_branch_succeeds = false, .buffer_count = 2});
    ASSERT_TRUE(disp_coll.registered_ok);
    ASSERT_TRUE(gpu_coll.registered_ok);

    next_wakeup_time_ = async::Now(dispatcher());
    auto d2 = importer_->ImportImage(MakeMetadata(disp_coll.id, 0),
                                     ImageReadinessPolicy::kOptimistic, reply_holder_, nullptr);
    auto g1 = importer_->ImportImage(MakeMetadata(gpu_coll.id, 0),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    auto g2 = importer_->ImportImage(MakeMetadata(gpu_coll.id, 1),
                                     ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    RunLoopUntilIdle();

    ImportedImage* frame_imgs[] = {d2.get()};
    const zx::time now = async::Now(dispatcher());
    importer_->OnFrameCommitted(FrameReport{
        .outcome = FrameOutcome::kDirect,
        .images = frame_imgs,
        .config_stamp = display::WireConfigStamp{10},
        .target_presentation_time = now,
        .vsync_interval = zx::sec(30),
    });

    ImportedImage* g1_arr[] = {g1.get()};
    (void)importer_->SignalWhenReady(g1_arr);

    next_wakeup_time_.reset();
    importer_->OnCpuWorkDone();
    RunLoopUntil([&] { return g1->gpu_state() == ImportState::kReady; });
    RunLoopUntilIdle();

    EXPECT_EQ(d2->display_state(), ImportState::kQueued);
    EXPECT_EQ(g2->gpu_state(), ImportState::kQueued);
    EXPECT_TRUE(ImageImporterImplTestPeer::GpuJobsDeferred(*importer_));

    importer_->ReleaseImage(d2);
    d2.reset();
    RunLoopUntil([&] { return g2->gpu_state() == ImportState::kReady; });
  }
}

TEST_F(ImageImporterImplTest, LazyFrameBlockedHistogramMatchesInspectExponentialHistogram) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  CreateImporter(cfg);

  // Reference `inspect::ExponentialUintHistogram` with the identical parameters (0, 50, 2, 16).
  inspect::Inspector ref_inspector;
  auto ref_hist = ref_inspector.GetRoot().CreateExponentialUintHistogram("ref_us", 0, 50, 2, 16);

  // Exercise every bucket lower/upper boundary (`0`, `50 * 2^k - 1`, `50 * 2^k`) plus overflow.
  std::vector<uint64_t> samples = {0, 0, 1, 49};
  uint64_t step = 50;
  for (size_t i = 0; i < 15; ++i) {
    samples.push_back(step);
    samples.push_back(step + 1);
    samples.push_back(step * 2 - 1);
    step *= 2;
  }
  samples.push_back(step);       // overflow boundary
  samples.push_back(step * 10);  // well into overflow

  for (const uint64_t us : samples) {
    ref_hist.Insert(us);
    ImageImporterImplTestPeer::SetCurrentFrameWaits(
        *importer_, /*gpu=*/zx::usec(static_cast<int64_t>(us)),
        /*display_sent=*/zx::duration{0}, /*display_inflight=*/zx::duration{0});
    importer_->OnFrameCommitted(FrameReport{.outcome = FrameOutcome::kGpuForced});
  }

  const auto ref_res = fpromise::run_single_threaded(inspect::ReadFromInspector(ref_inspector));
  ASSERT_TRUE(ref_res.is_ok());
  const auto* ref_prop = ref_res.value().node().get_property<inspect::UintArrayValue>("ref_us");
  ASSERT_NE(ref_prop, nullptr);

  const auto root = ReadInspectRoot();
  const auto* node = root.GetByPath({"image_import"});
  ASSERT_NE(node, nullptr);
  const auto* total_prop =
      node->node().get_property<inspect::UintArrayValue>("frame_blocked_total_us");
  const auto* gpu_prop = node->node().get_property<inspect::UintArrayValue>("frame_blocked_gpu_us");
  ASSERT_NE(total_prop, nullptr);
  ASSERT_NE(gpu_prop, nullptr);

  const auto ref_buckets = ref_prop->GetBuckets();
  const auto total_buckets = total_prop->GetBuckets();
  const auto gpu_buckets = gpu_prop->GetBuckets();
  ASSERT_EQ(total_buckets.size(), ref_buckets.size());
  ASSERT_EQ(gpu_buckets.size(), ref_buckets.size());
  for (size_t i = 0; i < ref_buckets.size(); ++i) {
    SCOPED_TRACE(::testing::Message() << "bucket=" << i << " floor=" << ref_buckets[i].floor);
    EXPECT_EQ(total_buckets[i].floor, ref_buckets[i].floor);
    EXPECT_EQ(total_buckets[i].upper_limit, ref_buckets[i].upper_limit);
    EXPECT_EQ(total_buckets[i].count, ref_buckets[i].count);
    EXPECT_EQ(gpu_buckets[i].floor, ref_buckets[i].floor);
    EXPECT_EQ(gpu_buckets[i].upper_limit, ref_buckets[i].upper_limit);
    EXPECT_EQ(gpu_buckets[i].count, ref_buckets[i].count);
  }
}

TEST_F(ImageImporterImplTest, OplockOptInDirectToDisplayAndStopOnMainRevocation) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = true;
  CreateImporter(cfg);

  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_FALSE(GetInspectBool(*node, "oplock_revocation_active"));
  }

  auto coll = RegisterCollection();
  ASSERT_TRUE(coll.registered_ok);
  // Wait for `empty_child`'s guaranteed `Release()` (ordered after its `OptInToConstraintsOplock()`
  // on the same channel) before reading `stats`, since `GroupServer::CreateChild()` binds
  // `empty_child` asynchronously. Keep `FlushServerThread()` only for `display_check_token`.
  RunLoopUntil(
      [&] { return fake_sysmem_->GetStats(coll.sysmem_index).empty_child_releases == 1u; });
  fake_sysmem_->FlushServerThread();

  const auto stats = fake_sysmem_->GetStats(coll.sysmem_index);
  EXPECT_EQ(stats.root_oplock_opt_ins, 1u);
  EXPECT_EQ(stats.root_dup_oplock_opt_ins, 0u);
  EXPECT_EQ(stats.group_oplock_opt_ins, 1u);
  EXPECT_EQ(stats.group_opt_in_before_all_children_present, 1u);
  EXPECT_EQ(stats.group_opt_in_before_release, 1u);
  EXPECT_EQ(stats.empty_child_oplock_opt_ins, 1u);
  EXPECT_EQ(stats.empty_child_opt_in_before_release, 1u);
  EXPECT_EQ(stats.child0_dup_oplock_opt_ins, 1u);
  EXPECT_EQ(stats.child0_oplock_opt_ins, 0u);

  const auto peers = fake_sysmem_->TakeOplockPeers(coll.sysmem_index);
  ASSERT_EQ(peers.size(), 4u);
  for (const auto& peer : peers) {
    zx_signals_t observed = 0;
    EXPECT_EQ(peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed),
              ZX_ERR_TIMED_OUT);
  }

  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_TRUE(GetInspectBool(*node, "oplock_revocation_active"));
  }

  importer_->StopOnMain();
  for (const auto& peer : peers) {
    zx_signals_t observed = 0;
    EXPECT_EQ(peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed), ZX_OK);
    EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);
  }

  {
    const auto root = ReadInspectRoot();
    const auto* node = root.GetByPath({"image_import"});
    ASSERT_NE(node, nullptr);
    EXPECT_FALSE(GetInspectBool(*node, "oplock_revocation_active"));
  }

  // Destroying `ImageImporterImpl` on a background thread after `StopOnMain()` must be safe.
  auto importer = std::move(importer_);
  std::thread([imp = std::move(importer)]() mutable { imp.reset(); }).join();
}

TEST_F(ImageImporterImplTest, OplockOptInGpuOnlyOptsInRootOnly) {
  ImageImporterImpl::Config cfg;
  cfg.enable_direct_to_display = false;
  CreateImporter(cfg);

  auto coll = RegisterCollection();
  ASSERT_TRUE(coll.registered_ok);
  fake_sysmem_->FlushServerThread();

  const auto stats = fake_sysmem_->GetStats(coll.sysmem_index);
  EXPECT_EQ(stats.root_oplock_opt_ins, 1u);
  EXPECT_EQ(stats.root_dup_oplock_opt_ins, 0u);
  EXPECT_EQ(stats.group_oplock_opt_ins, 0u);
  EXPECT_EQ(stats.empty_child_oplock_opt_ins, 0u);
  EXPECT_EQ(stats.child0_oplock_opt_ins, 0u);
  EXPECT_EQ(stats.child0_dup_oplock_opt_ins, 0u);

  const auto peers = fake_sysmem_->TakeOplockPeers(coll.sysmem_index);
  ASSERT_EQ(peers.size(), 1u);
  zx_signals_t observed = 0;
  EXPECT_EQ(peers[0].wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed),
            ZX_ERR_TIMED_OUT);

  importer_->StopOnMain();
  EXPECT_EQ(peers[0].wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed),
            ZX_OK);
  EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);
}

TEST_F(ImageImporterImplTest, CollectionStoresAllocatedPixelFormat) {
  ImageImporterImpl::Config cfg;
  cfg.never_shown_imports = NeverShownImports::kWhenFree;
  CreateImporter(cfg);

  for (const bool display_branch_succeeds : {true, false}) {
    SCOPED_TRACE(::testing::Message() << "display_branch_succeeds=" << display_branch_succeeds);
    const auto expected_state = display_branch_succeeds ? ImportedCollection::State::kDisplayCapable
                                                        : ImportedCollection::State::kGpuOnly;

    auto rgba_coll = RegisterCollection(CollectionSpec{
        .display_branch_succeeds = display_branch_succeeds,
        .pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8,
    });
    ASSERT_TRUE(rgba_coll.registered_ok);
    auto rgba_img =
        importer_->ImportImage(MakeMetadata(rgba_coll.id, /*vmo_index=*/0, 16, 16),
                               ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    ASSERT_NE(rgba_img, nullptr);
    RunLoopUntil([&] { return rgba_img->gpu_state() == ImportState::kReady; });
    EXPECT_EQ(rgba_img->collection()->state(), expected_state);
    EXPECT_FALSE(rgba_img->collection()->is_subsampled_yuv());

    auto nv12_coll = RegisterCollection(CollectionSpec{
        .display_branch_succeeds = display_branch_succeeds,
        .pixel_format = fuchsia_images2::PixelFormat::kNv12,
    });
    ASSERT_TRUE(nv12_coll.registered_ok);
    auto nv12_img =
        importer_->ImportImage(MakeMetadata(nv12_coll.id, /*vmo_index=*/0, 16, 16),
                               ImageReadinessPolicy::kWaitForImports, reply_holder_, nullptr);
    ASSERT_NE(nv12_img, nullptr);
    RunLoopUntil([&] { return nv12_img->gpu_state() == ImportState::kReady; });
    EXPECT_EQ(nv12_img->collection()->state(), expected_state);
    EXPECT_TRUE(nv12_img->collection()->is_subsampled_yuv());
  }
}

}  // namespace
}  // namespace flatland
