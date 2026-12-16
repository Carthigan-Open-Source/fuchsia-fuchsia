// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/examples/simplest_sysmem/view_provider.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/test_base.h>
#include <fidl/fuchsia.ui.app/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/ui/scenic/cpp/view_creation_tokens.h>
#include <lib/zx/vmo.h>

#include <algorithm>
#include <array>
#include <condition_variable>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace sysmem_example {
namespace {

struct SolidFillRecord {
  uint64_t rect_id;
  fuchsia_ui_composition::ColorRgba color;
  fuchsia_math::SizeU size;
};

struct TranslationRecord {
  uint64_t transform_id;
  fuchsia_math::Vec translation;
};

struct ContentRecord {
  uint64_t transform_id;
  uint64_t content_id;
};

struct ImageDestSizeRecord {
  uint64_t image_id;
  fuchsia_math::SizeU size;
};

struct AddChildRecord {
  uint64_t parent_transform_id;
  uint64_t child_transform_id;
};

class FakeFlatlandSession final : public fidl::testing::TestBase<fuchsia_ui_composition::Flatland> {
 public:
  void Bind(fidl::ServerEnd<fuchsia_ui_composition::Flatland> server_end,
            async_dispatcher_t* dispatcher) {
    std::lock_guard lock(mutex_);
    binding_.emplace(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void CloseFromBgThread() {
    std::lock_guard lock(mutex_);
    if (binding_.has_value()) {
      binding_->Close(ZX_ERR_PEER_CLOSED);
      binding_.reset();
    }
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Flatland call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_ui_composition::Flatland> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    ADD_FAILURE() << "Unexpected unknown Flatland method: " << metadata.method_ordinal;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void CreateView2(CreateView2Request& request, CreateView2Completer::Sync& completer) override {
    std::lock_guard lock(mutex_);
    create_view2_token_valid_.push_back(request.token().value().is_valid());
    parent_watcher_servers_.push_back(std::move(request.parent_viewport_watcher()));
  }

  void CreateTransform(CreateTransformRequest& request,
                       CreateTransformCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    created_transforms_.push_back(request.transform_id().value());
  }

  void SetRootTransform(SetRootTransformRequest& request,
                        SetRootTransformCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    root_transforms_.push_back(request.transform_id().value());
  }

  void CreateFilledRect(CreateFilledRectRequest& request,
                        CreateFilledRectCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    created_filled_rects_.push_back(request.rect_id().value());
  }

  void SetSolidFill(SetSolidFillRequest& request, SetSolidFillCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    solid_fills_.push_back(SolidFillRecord{
        .rect_id = request.rect_id().value(),
        .color = request.color(),
        .size = request.size(),
    });
  }

  void SetTranslation(SetTranslationRequest& request,
                      SetTranslationCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    translations_.push_back(TranslationRecord{
        .transform_id = request.transform_id().value(),
        .translation = request.translation(),
    });
  }

  void SetContent(SetContentRequest& request, SetContentCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    contents_.push_back(ContentRecord{
        .transform_id = request.transform_id().value(),
        .content_id = request.content_id().value(),
    });
  }

  void CreateImage(CreateImageRequest& request, CreateImageCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    created_images_.push_back(std::move(request));
  }

  void SetImageDestinationSize(SetImageDestinationSizeRequest& request,
                               SetImageDestinationSizeCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    image_destination_sizes_.push_back(ImageDestSizeRecord{
        .image_id = request.image_id().value(),
        .size = request.size(),
    });
  }

  void AddChild(AddChildRequest& request, AddChildCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    added_children_.push_back(AddChildRecord{
        .parent_transform_id = request.parent_transform_id().value(),
        .child_transform_id = request.child_transform_id().value(),
    });
  }

  void Present(PresentRequest& request, PresentCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    ++present_count_;
  }

  size_t PresentCount() const {
    std::lock_guard lock(mutex_);
    return present_count_;
  }

  std::vector<bool> CreateView2TokenValid() const {
    std::lock_guard lock(mutex_);
    return create_view2_token_valid_;
  }

  std::vector<uint64_t> CreatedTransforms() const {
    std::lock_guard lock(mutex_);
    return created_transforms_;
  }

  std::vector<uint64_t> RootTransforms() const {
    std::lock_guard lock(mutex_);
    return root_transforms_;
  }

  std::vector<uint64_t> CreatedFilledRects() const {
    std::lock_guard lock(mutex_);
    return created_filled_rects_;
  }

  std::vector<SolidFillRecord> SolidFills() const {
    std::lock_guard lock(mutex_);
    return solid_fills_;
  }

  std::vector<TranslationRecord> Translations() const {
    std::lock_guard lock(mutex_);
    return translations_;
  }

  std::vector<ContentRecord> Contents() const {
    std::lock_guard lock(mutex_);
    return contents_;
  }

  size_t CreatedImageCount() const {
    std::lock_guard lock(mutex_);
    return created_images_.size();
  }

  std::optional<std::pair<uint64_t, fuchsia_math::SizeU>> LastCreatedImageIdAndSize() const {
    std::lock_guard lock(mutex_);
    if (created_images_.empty()) {
      return std::nullopt;
    }
    const auto& img = created_images_.back();
    if (!img.properties().size().has_value()) {
      return std::nullopt;
    }
    return std::make_pair(img.image_id().value(), img.properties().size().value());
  }

  std::optional<uint32_t> LastCreatedImageVmoIndex() const {
    std::lock_guard lock(mutex_);
    if (created_images_.empty()) {
      return std::nullopt;
    }
    return created_images_.back().vmo_index();
  }

  bool LastCreatedImageImportTokenValid() const {
    std::lock_guard lock(mutex_);
    if (created_images_.empty()) {
      return false;
    }
    return created_images_.back().import_token().value().is_valid();
  }

  std::vector<ImageDestSizeRecord> ImageDestinationSizes() const {
    std::lock_guard lock(mutex_);
    return image_destination_sizes_;
  }

  std::vector<AddChildRecord> AddedChildren() const {
    std::lock_guard lock(mutex_);
    return added_children_;
  }

 private:
  mutable std::mutex mutex_;
  std::optional<fidl::ServerBinding<fuchsia_ui_composition::Flatland>> binding_;
  std::vector<bool> create_view2_token_valid_;
  std::vector<fidl::ServerEnd<fuchsia_ui_composition::ParentViewportWatcher>>
      parent_watcher_servers_;
  std::vector<uint64_t> created_transforms_;
  std::vector<uint64_t> root_transforms_;
  std::vector<uint64_t> created_filled_rects_;
  std::vector<SolidFillRecord> solid_fills_;
  std::vector<TranslationRecord> translations_;
  std::vector<ContentRecord> contents_;
  std::vector<fuchsia_ui_composition::FlatlandCreateImageRequest> created_images_;
  std::vector<ImageDestSizeRecord> image_destination_sizes_;
  std::vector<AddChildRecord> added_children_;
  size_t present_count_ = 0;
};

class FakeCompositionAllocator final
    : public fidl::testing::TestBase<fuchsia_ui_composition::Allocator> {
 public:
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected composition::Allocator call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void RegisterBufferCollection(RegisterBufferCollectionRequest& request,
                                RegisterBufferCollectionCompleter::Sync& completer) override {
    {
      std::lock_guard lock(mutex_);
      ++register_calls_;
      last_export_token_valid_ = request.args().export_token().has_value() &&
                                 request.args().export_token()->value().is_valid();
      last_token2_valid_ = request.args().buffer_collection_token2().has_value() &&
                           request.args().buffer_collection_token2()->is_valid();
      last_usages_ = request.args().usages();
    }
    completer.Reply(fit::ok());
  }

  size_t RegisterCalls() const {
    std::lock_guard lock(mutex_);
    return register_calls_;
  }

  bool LastTokensValid() const {
    std::lock_guard lock(mutex_);
    return last_export_token_valid_ && last_token2_valid_;
  }

  std::optional<fuchsia_ui_composition::RegisterBufferCollectionUsages> LastUsages() const {
    std::lock_guard lock(mutex_);
    return last_usages_;
  }

 private:
  mutable std::mutex mutex_;
  size_t register_calls_ = 0;
  bool last_export_token_valid_ = false;
  bool last_token2_valid_ = false;
  std::optional<fuchsia_ui_composition::RegisterBufferCollectionUsages> last_usages_;
};

class FakeSysmemToken final
    : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollectionToken> {
 public:
  explicit FakeSysmemToken(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void Bind(fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> server_end) {
    bindings_.AddBinding(dispatcher_, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected BufferCollectionToken call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollectionToken> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {
    ADD_FAILURE() << "Unexpected unknown BufferCollectionToken method: " << metadata.method_ordinal;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void Duplicate(DuplicateRequest& request, DuplicateCompleter::Sync& completer) override {
    {
      std::lock_guard lock(mutex_);
      ++duplicate_calls_;
    }
    if (request.token_request().has_value()) {
      Bind(std::move(request.token_request().value()));
    }
  }

  void Sync(SyncCompleter::Sync& completer) override {
    {
      std::lock_guard lock(mutex_);
      ++sync_calls_;
    }
    completer.Reply();
  }

  size_t DuplicateCalls() const {
    std::lock_guard lock(mutex_);
    return duplicate_calls_;
  }

  size_t SyncCalls() const {
    std::lock_guard lock(mutex_);
    return sync_calls_;
  }

 private:
  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollectionToken> bindings_;
  mutable std::mutex mutex_;
  size_t duplicate_calls_ = 0;
  size_t sync_calls_ = 0;
};

struct SysmemAllocationConfig {
  fuchsia_sysmem2::CoherencyDomain coherency_domain = fuchsia_sysmem2::CoherencyDomain::kCpu;
  std::optional<uint32_t> min_bytes_per_row_override;
  uint32_t bytes_per_row_divisor = 4;
};

struct AllocatedBufferRecord {
  zx::vmo vmo;
  uint32_t width = 0;
  uint32_t height = 0;
  uint32_t bytes_per_row = 0;
  uint64_t size_bytes = 0;
  fuchsia_images2::PixelFormat pixel_format = fuchsia_images2::PixelFormat::kInvalid;
};

class FakeBufferCollection final
    : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollection> {
 public:
  FakeBufferCollection(SysmemAllocationConfig config,
                       std::vector<AllocatedBufferRecord>* allocated_records,
                       std::mutex* records_mutex)
      : config_(config), allocated_records_(allocated_records), records_mutex_(records_mutex) {}

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected BufferCollection call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollection> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {
    ADD_FAILURE() << "Unexpected unknown BufferCollection method: " << metadata.method_ordinal;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void SetConstraints(SetConstraintsRequest& request,
                      SetConstraintsCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    ASSERT_TRUE(request.constraints().has_value());
    ASSERT_TRUE(request.constraints()->image_format_constraints().has_value());
    ASSERT_FALSE(request.constraints()->image_format_constraints()->empty());
    const auto& ifc = request.constraints()->image_format_constraints()->at(0);
    ASSERT_TRUE(ifc.required_min_size().has_value());
    ASSERT_TRUE(ifc.pixel_format().has_value());
    width_ = ifc.required_min_size()->width();
    height_ = ifc.required_min_size()->height();
    pixel_format_ = ifc.pixel_format().value();
    set_constraints_called_ = true;
  }

  void WaitForAllBuffersAllocated(WaitForAllBuffersAllocatedCompleter::Sync& completer) override {
    uint32_t width = 0;
    uint32_t height = 0;
    fuchsia_images2::PixelFormat pixel_format = fuchsia_images2::PixelFormat::kInvalid;
    {
      std::lock_guard lock(mutex_);
      if (!set_constraints_called_) {
        ADD_FAILURE() << "SetConstraints() was not called before WaitForAllBuffersAllocated()";
        completer.Close(ZX_ERR_INTERNAL);
        return;
      }
      width = width_;
      height = height_;
      pixel_format = pixel_format_;
    }

    constexpr uint32_t kBytesPerPixel = 4;
    const uint32_t min_bytes_per_row =
        config_.min_bytes_per_row_override.value_or(width * kBytesPerPixel);
    const uint32_t divisor = config_.bytes_per_row_divisor;
    const uint32_t raw_row = std::max(width * kBytesPerPixel, min_bytes_per_row);
    const uint32_t bytes_per_row = ((raw_row + divisor - 1) / divisor) * divisor;
    const uint64_t size_bytes = static_cast<uint64_t>(bytes_per_row) * height;

    zx::vmo vmo;
    if (zx_status_t status = zx::vmo::create(size_bytes, 0, &vmo); status != ZX_OK) {
      ADD_FAILURE() << "zx::vmo::create failed: " << status;
      completer.Close(ZX_ERR_INTERNAL);
      return;
    }
    zx::vmo client_vmo;
    if (zx_status_t status = vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_vmo); status != ZX_OK) {
      ADD_FAILURE() << "vmo.duplicate failed: " << status;
      completer.Close(ZX_ERR_INTERNAL);
      return;
    }

    {
      std::lock_guard lock(*records_mutex_);
      allocated_records_->push_back(AllocatedBufferRecord{
          .vmo = std::move(vmo),
          .width = width,
          .height = height,
          .bytes_per_row = bytes_per_row,
          .size_bytes = size_bytes,
          .pixel_format = pixel_format,
      });
    }

    fuchsia_sysmem2::BufferCollectionInfo info;
    auto& settings = info.settings().emplace();
    auto& buffer_settings = settings.buffer_settings().emplace();
    buffer_settings.coherency_domain(config_.coherency_domain);
    buffer_settings.size_bytes(size_bytes);

    auto& image_constraints = settings.image_format_constraints().emplace();
    image_constraints.pixel_format(pixel_format);
    image_constraints.min_bytes_per_row(min_bytes_per_row);
    image_constraints.bytes_per_row_divisor(divisor);

    fuchsia_sysmem2::VmoBuffer vmo_buffer;
    vmo_buffer.vmo(std::move(client_vmo));
    info.buffers().emplace().push_back(std::move(vmo_buffer));

    fuchsia_sysmem2::BufferCollectionWaitForAllBuffersAllocatedResponse resp;
    resp.buffer_collection_info(std::move(info));
    completer.Reply(fit::ok(std::move(resp)));
  }

  void Release(ReleaseCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    released_ = true;
  }

 private:
  SysmemAllocationConfig config_;
  std::vector<AllocatedBufferRecord>* allocated_records_;
  std::mutex* records_mutex_;
  mutable std::mutex mutex_;
  bool set_constraints_called_ = false;
  uint32_t width_ = 0;
  uint32_t height_ = 0;
  fuchsia_images2::PixelFormat pixel_format_ = fuchsia_images2::PixelFormat::kInvalid;
  bool released_ = false;
};

class FakeSysmemAllocator final : public fidl::testing::TestBase<fuchsia_sysmem2::Allocator> {
 public:
  explicit FakeSysmemAllocator(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void SetNextAllocationConfig(SysmemAllocationConfig config) {
    std::lock_guard lock(mutex_);
    config_ = config;
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected fuchsia.sysmem2.Allocator call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_sysmem2::Allocator> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    ADD_FAILURE() << "Unexpected unknown fuchsia.sysmem2.Allocator method: "
                  << metadata.method_ordinal;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void AllocateSharedCollection(AllocateSharedCollectionRequest& request,
                                AllocateSharedCollectionCompleter::Sync& completer) override {
    ASSERT_TRUE(request.token_request().has_value());
    auto token = std::make_unique<FakeSysmemToken>(dispatcher_);
    token->Bind(std::move(request.token_request().value()));
    std::lock_guard lock(mutex_);
    tokens_.push_back(std::move(token));
  }

  void BindSharedCollection(BindSharedCollectionRequest& request,
                            BindSharedCollectionCompleter::Sync& completer) override {
    ASSERT_TRUE(request.buffer_collection_request().has_value());
    SysmemAllocationConfig config;
    {
      std::lock_guard lock(mutex_);
      config = config_;
    }
    auto collection = std::make_unique<FakeBufferCollection>(config, &allocated_records_, &mutex_);
    collection_bindings_.AddBinding(dispatcher_,
                                    std::move(request.buffer_collection_request().value()),
                                    collection.get(), fidl::kIgnoreBindingClosure);
    std::lock_guard lock(mutex_);
    collections_.push_back(std::move(collection));
  }

  std::vector<AllocatedBufferRecord> TakeAllocatedRecords() {
    std::lock_guard lock(mutex_);
    std::vector<AllocatedBufferRecord> out;
    out.swap(allocated_records_);
    return out;
  }

  size_t TokenCount() const {
    std::lock_guard lock(mutex_);
    return tokens_.size();
  }

  size_t CollectionCount() const {
    std::lock_guard lock(mutex_);
    return collections_.size();
  }

 private:
  async_dispatcher_t* dispatcher_;
  mutable std::mutex mutex_;
  SysmemAllocationConfig config_;
  std::vector<std::unique_ptr<FakeSysmemToken>> tokens_;
  std::vector<std::unique_ptr<FakeBufferCollection>> collections_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollection> collection_bindings_;
  std::vector<AllocatedBufferRecord> allocated_records_;
};

class FakeServiceEnvironment {
 public:
  FakeServiceEnvironment() : bg_loop_(&kAsyncLoopConfigNoAttachToCurrentThread) {
    EXPECT_EQ(bg_loop_.StartThread("fake-fidl-servers"), ZX_OK);
  }

  ~FakeServiceEnvironment() {
    RunOnBgThreadSync([this]() {
      flatland_allocator_bindings_.CloseAll(ZX_ERR_PEER_CLOSED);
      sysmem_allocator_bindings_.CloseAll(ZX_ERR_PEER_CLOSED);
      flatland_allocator_.reset();
      sysmem_allocator_.reset();
      flatland_sessions_.clear();
      svc_outgoing_.reset();
    });
    bg_loop_.Shutdown();
  }

  zx::result<fidl::ClientEnd<fuchsia_io::Directory>> StartAndOpenSvc() {
    auto [root_client, root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    RunOnBgThreadSync([this, root_server = std::move(root_server)]() mutable {
      flatland_allocator_ = std::make_unique<FakeCompositionAllocator>();
      sysmem_allocator_ = std::make_unique<FakeSysmemAllocator>(bg_loop_.dispatcher());
      svc_outgoing_ = std::make_unique<component::OutgoingDirectory>(bg_loop_.dispatcher());

      EXPECT_EQ(svc_outgoing_
                    ->AddUnmanagedProtocol<fuchsia_ui_composition::Flatland>(
                        [this](fidl::ServerEnd<fuchsia_ui_composition::Flatland> server_end) {
                          auto session = std::make_shared<FakeFlatlandSession>();
                          session->Bind(std::move(server_end), bg_loop_.dispatcher());
                          std::lock_guard lock(sessions_mutex_);
                          flatland_sessions_.push_back(std::move(session));
                        })
                    .status_value(),
                ZX_OK);

      EXPECT_EQ(svc_outgoing_
                    ->AddUnmanagedProtocol<fuchsia_ui_composition::Allocator>(
                        [this](fidl::ServerEnd<fuchsia_ui_composition::Allocator> server_end) {
                          flatland_allocator_bindings_.AddBinding(
                              bg_loop_.dispatcher(), std::move(server_end),
                              flatland_allocator_.get(), fidl::kIgnoreBindingClosure);
                        })
                    .status_value(),
                ZX_OK);

      EXPECT_EQ(svc_outgoing_
                    ->AddUnmanagedProtocol<fuchsia_sysmem2::Allocator>(
                        [this](fidl::ServerEnd<fuchsia_sysmem2::Allocator> server_end) {
                          sysmem_allocator_bindings_.AddBinding(
                              bg_loop_.dispatcher(), std::move(server_end), sysmem_allocator_.get(),
                              fidl::kIgnoreBindingClosure);
                        })
                    .status_value(),
                ZX_OK);

      EXPECT_EQ(svc_outgoing_->Serve(std::move(root_server)).status_value(), ZX_OK);
    });

    return component::OpenDirectoryAt(root_client, component::OutgoingDirectory::kServiceDirectory);
  }

  void SetNextAllocationConfig(SysmemAllocationConfig config) {
    sysmem_allocator_->SetNextAllocationConfig(config);
  }

  void CloseFlatlandSession(size_t index) {
    RunOnBgThreadSync([this, index]() {
      std::shared_ptr<FakeFlatlandSession> session;
      {
        std::lock_guard lock(sessions_mutex_);
        ASSERT_LT(index, flatland_sessions_.size());
        session = flatland_sessions_[index];
      }
      session->CloseFromBgThread();
    });
    // ServerBinding::Close() posts an asynchronous teardown task on bg_loop_.
    // Drain it so the peer-closed epitaph is flushed before returning.
    RunOnBgThreadSync([] {});
  }

  size_t FlatlandSessionCount() const {
    std::lock_guard lock(sessions_mutex_);
    return flatland_sessions_.size();
  }

  std::shared_ptr<FakeFlatlandSession> FlatlandSession(size_t index) const {
    std::lock_guard lock(sessions_mutex_);
    return flatland_sessions_.at(index);
  }

  FakeCompositionAllocator* CompositionAllocator() const { return flatland_allocator_.get(); }
  FakeSysmemAllocator* SysmemAllocator() const { return sysmem_allocator_.get(); }

 private:
  template <typename Fn>
  void RunOnBgThreadSync(Fn&& fn) {
    std::mutex done_mutex;
    std::condition_variable done_cv;
    bool done = false;
    async::PostTask(bg_loop_.dispatcher(), [&]() {
      fn();
      std::lock_guard lock(done_mutex);
      done = true;
      done_cv.notify_one();
    });
    std::unique_lock lock(done_mutex);
    done_cv.wait(lock, [&]() { return done; });
  }

  async::Loop bg_loop_;
  std::unique_ptr<component::OutgoingDirectory> svc_outgoing_;
  std::unique_ptr<FakeCompositionAllocator> flatland_allocator_;
  std::unique_ptr<FakeSysmemAllocator> sysmem_allocator_;
  fidl::ServerBindingGroup<fuchsia_ui_composition::Allocator> flatland_allocator_bindings_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::Allocator> sysmem_allocator_bindings_;
  mutable std::mutex sessions_mutex_;
  std::vector<std::shared_ptr<FakeFlatlandSession>> flatland_sessions_;
};

class ViewProviderEventHandler final
    : public fidl::AsyncEventHandler<fuchsia_ui_app::ViewProvider> {
 public:
  void on_fidl_error(fidl::UnbindInfo info) override { error_info_ = info; }

  const std::optional<fidl::UnbindInfo>& error_info() const { return error_info_; }

 private:
  std::optional<fidl::UnbindInfo> error_info_;
};

class ViewProviderTest : public gtest::RealLoopFixture {
 protected:
  void SetUp() override {
    gtest::RealLoopFixture::SetUp();
    fake_env_ = std::make_unique<FakeServiceEnvironment>();
  }

  void TearDown() override {
    fake_env_.reset();
    gtest::RealLoopFixture::TearDown();
  }

  static zx::result<fidl::ClientEnd<fuchsia_io::Directory>> ServeOutgoingAndOpenSvc(
      component::OutgoingDirectory& outgoing) {
    auto [root_client, root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    zx::result serve_result = outgoing.Serve(std::move(root_server));
    if (serve_result.is_error()) {
      return serve_result.take_error();
    }
    return component::OpenDirectoryAt(root_client, component::OutgoingDirectory::kServiceDirectory);
  }

  static fuchsia_ui_app::CreateView2Args MakeCreateView2Args() {
    auto tokens = scenic::cpp::ViewCreationTokenPair::New();
    fuchsia_ui_app::CreateView2Args args;
    args.view_creation_token(std::move(tokens.view_token));
    return args;
  }

  std::unique_ptr<FakeServiceEnvironment> fake_env_;
};

TEST_F(ViewProviderTest, PublishesAndRemovesViewProviderProtocol) {
  component::OutgoingDirectory outgoing(dispatcher());
  auto [app_root_client, app_root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_EQ(outgoing.Serve(std::move(app_root_server)).status_value(), ZX_OK);
  const std::string vp_path = std::string(component::OutgoingDirectory::kServiceDirectory) + "/" +
                              fidl::DiscoverableProtocolName<fuchsia_ui_app::ViewProvider>;

  // Protocol is not published before ViewProviderImpl is constructed.
  {
    zx::result vp_client_end =
        component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_root_client, vp_path);
    ASSERT_TRUE(vp_client_end.is_ok());
    ViewProviderEventHandler event_handler;
    fidl::Client client(std::move(vp_client_end.value()), dispatcher(), &event_handler);
    RunLoopUntil([&]() { return event_handler.error_info().has_value(); });
    EXPECT_EQ(event_handler.error_info()->status(), ZX_ERR_NOT_FOUND);
  }

  zx::result env_svc = fake_env_->StartAndOpenSvc();
  ASSERT_TRUE(env_svc.is_ok());
  std::optional<ViewProviderImpl> view_provider;
  view_provider.emplace(outgoing, std::move(env_svc.value()), dispatcher(), RenderType::RECTANGLE);

  // Protocol is published and handles CreateView2 while ViewProviderImpl is alive.
  {
    zx::result vp_client_end =
        component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_root_client, vp_path);
    ASSERT_TRUE(vp_client_end.is_ok());
    ViewProviderEventHandler event_handler;
    fidl::Client client(std::move(vp_client_end.value()), dispatcher(), &event_handler);
    auto result = client->CreateView2({MakeCreateView2Args()});
    EXPECT_TRUE(result.is_ok());
    RunLoopUntil([&]() {
      return fake_env_->FlatlandSessionCount() == 1 &&
             fake_env_->FlatlandSession(0)->PresentCount() == 1;
    });
    EXPECT_FALSE(event_handler.error_info().has_value());
  }

  // Destroying ViewProviderImpl removes the protocol from OutgoingDirectory.
  view_provider.reset();
  {
    zx::result vp_client_end =
        component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_root_client, vp_path);
    ASSERT_TRUE(vp_client_end.is_ok());
    ViewProviderEventHandler event_handler;
    fidl::Client client(std::move(vp_client_end.value()), dispatcher(), &event_handler);
    RunLoopUntil([&]() { return event_handler.error_info().has_value(); });
    EXPECT_EQ(event_handler.error_info()->status(), ZX_ERR_NOT_FOUND);
  }
}

TEST_F(ViewProviderTest, CreateView2RectangleDrawsFuchsiaRect) {
  component::OutgoingDirectory outgoing(dispatcher());
  zx::result app_svc = ServeOutgoingAndOpenSvc(outgoing);
  ASSERT_TRUE(app_svc.is_ok());
  zx::result env_svc = fake_env_->StartAndOpenSvc();
  ASSERT_TRUE(env_svc.is_ok());
  ViewProviderImpl view_provider(outgoing, std::move(env_svc.value()), dispatcher(),
                                 RenderType::RECTANGLE);

  zx::result vp_client_end = component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_svc.value());
  ASSERT_TRUE(vp_client_end.is_ok());
  fidl::Client client(std::move(vp_client_end.value()), dispatcher());
  ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());

  RunLoopUntil([&]() {
    return fake_env_->FlatlandSessionCount() == 1 &&
           fake_env_->FlatlandSession(0)->PresentCount() == 1;
  });

  auto session = fake_env_->FlatlandSession(0);
  EXPECT_EQ(session->CreateView2TokenValid(), std::vector<bool>({true}));
  EXPECT_EQ(session->CreatedTransforms(), std::vector<uint64_t>({1}));
  EXPECT_EQ(session->RootTransforms(), std::vector<uint64_t>({1}));
  EXPECT_EQ(session->CreatedFilledRects(), std::vector<uint64_t>({1}));

  auto solid_fills = session->SolidFills();
  ASSERT_EQ(solid_fills.size(), 1u);
  EXPECT_EQ(solid_fills[0].rect_id, 1u);
  EXPECT_EQ(solid_fills[0].color, fuchsia_ui_composition::ColorRgba(1, 0, 1, 1));
  EXPECT_EQ(solid_fills[0].size, fuchsia_math::SizeU(200, 100));

  auto translations = session->Translations();
  ASSERT_EQ(translations.size(), 1u);
  EXPECT_EQ(translations[0].transform_id, 1u);
  EXPECT_EQ(translations[0].translation, fuchsia_math::Vec(0, 0));

  auto contents = session->Contents();
  ASSERT_EQ(contents.size(), 1u);
  EXPECT_EQ(contents[0].transform_id, 1u);
  EXPECT_EQ(contents[0].content_id, 1u);
}

TEST_F(ViewProviderTest, CreateView2ColorBlockNegotiatesSysmem2AndWritesPixels) {
  component::OutgoingDirectory outgoing(dispatcher());
  zx::result app_svc = ServeOutgoingAndOpenSvc(outgoing);
  ASSERT_TRUE(app_svc.is_ok());
  zx::result env_svc = fake_env_->StartAndOpenSvc();
  ASSERT_TRUE(env_svc.is_ok());
  ViewProviderImpl view_provider(outgoing, std::move(env_svc.value()), dispatcher(),
                                 RenderType::COLOR_BLOCK);

  zx::result vp_client_end = component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_svc.value());
  ASSERT_TRUE(vp_client_end.is_ok());
  fidl::Client client(std::move(vp_client_end.value()), dispatcher());

  constexpr uint32_t kWidth = 256;
  constexpr uint32_t kHeight = 256;
  constexpr uint32_t kBpp = 4;
  constexpr std::array<uint8_t, 4> kRed = {0, 0, 255, 255};
  constexpr std::array<uint8_t, 4> kGreen = {0, 255, 0, 255};
  constexpr std::array<uint8_t, 4> kBlue = {255, 0, 0, 255};
  constexpr std::array<uint8_t, 4> kYellow = {0, 255, 255, 255};

  auto verify_quadrants = [&](const AllocatedBufferRecord& record) {
    ASSERT_EQ(record.width, kWidth);
    ASSERT_EQ(record.height, kHeight);
    ASSERT_EQ(record.pixel_format, fuchsia_images2::PixelFormat::kB8G8R8A8);

    std::vector<uint8_t> pixels(record.size_bytes, 0);
    ASSERT_EQ(record.vmo.read(pixels.data(), 0, record.size_bytes), ZX_OK);

    auto read_pixel = [&](uint32_t row, uint32_t col) {
      const size_t offset = static_cast<size_t>(row) * record.bytes_per_row + col * kBpp;
      return std::array<uint8_t, 4>{pixels[offset], pixels[offset + 1], pixels[offset + 2],
                                    pixels[offset + 3]};
    };
    EXPECT_EQ(read_pixel(0, 0), kRed);
    EXPECT_EQ(read_pixel(0, kWidth - 1), kGreen);
    EXPECT_EQ(read_pixel(kHeight - 1, 0), kYellow);
    EXPECT_EQ(read_pixel(kHeight - 1, kWidth - 1), kBlue);
  };

  // Case 1: unpadded bytes_per_row (1024) with CoherencyDomain::kRam.
  fake_env_->SetNextAllocationConfig(SysmemAllocationConfig{
      .coherency_domain = fuchsia_sysmem2::CoherencyDomain::kRam,
      .min_bytes_per_row_override = kWidth * kBpp,
      .bytes_per_row_divisor = kBpp,
  });
  ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());
  RunLoopUntil([&]() {
    return fake_env_->FlatlandSessionCount() == 1 &&
           fake_env_->FlatlandSession(0)->PresentCount() == 1;
  });

  EXPECT_EQ(fake_env_->CompositionAllocator()->RegisterCalls(), 1u);
  EXPECT_TRUE(fake_env_->CompositionAllocator()->LastTokensValid());
  EXPECT_EQ(fake_env_->CompositionAllocator()->LastUsages(),
            fuchsia_ui_composition::RegisterBufferCollectionUsages::kDefault);

  auto session0 = fake_env_->FlatlandSession(0);
  ASSERT_EQ(session0->CreatedImageCount(), 1u);
  auto img_info0 = session0->LastCreatedImageIdAndSize();
  ASSERT_TRUE(img_info0.has_value());
  EXPECT_EQ(img_info0->first, 1u);
  EXPECT_EQ(img_info0->second, fuchsia_math::SizeU(kWidth, kHeight));
  EXPECT_EQ(session0->LastCreatedImageVmoIndex(), 0u);
  EXPECT_TRUE(session0->LastCreatedImageImportTokenValid());
  ASSERT_EQ(session0->AddedChildren().size(), 1u);
  EXPECT_EQ(session0->AddedChildren()[0].parent_transform_id, 1u);
  EXPECT_EQ(session0->AddedChildren()[0].child_transform_id, 2u);

  auto records1 = fake_env_->SysmemAllocator()->TakeAllocatedRecords();
  ASSERT_EQ(records1.size(), 1u);
  EXPECT_EQ(records1[0].bytes_per_row, kWidth * kBpp);
  verify_quadrants(records1[0]);

  // Case 2: padded bytes_per_row (1088 > 1024) with CoherencyDomain::kCpu.
  fake_env_->SetNextAllocationConfig(SysmemAllocationConfig{
      .coherency_domain = fuchsia_sysmem2::CoherencyDomain::kCpu,
      .min_bytes_per_row_override = 1088,
      .bytes_per_row_divisor = 64,
  });
  ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());
  RunLoopUntil([&]() {
    return fake_env_->FlatlandSessionCount() == 2 &&
           fake_env_->FlatlandSession(1)->PresentCount() == 1;
  });

  auto records2 = fake_env_->SysmemAllocator()->TakeAllocatedRecords();
  ASSERT_EQ(records2.size(), 1u);
  EXPECT_EQ(records2[0].bytes_per_row, 1088u);
  verify_quadrants(records2[0]);
}

TEST_F(ViewProviderTest, CreateView2PngLoadsSmileyAndUsesRgba) {
  component::OutgoingDirectory outgoing(dispatcher());
  zx::result app_svc = ServeOutgoingAndOpenSvc(outgoing);
  ASSERT_TRUE(app_svc.is_ok());
  zx::result env_svc = fake_env_->StartAndOpenSvc();
  ASSERT_TRUE(env_svc.is_ok());
  ViewProviderImpl view_provider(outgoing, std::move(env_svc.value()), dispatcher(),
                                 RenderType::PNG);

  zx::result vp_client_end = component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_svc.value());
  ASSERT_TRUE(vp_client_end.is_ok());
  fidl::Client client(std::move(vp_client_end.value()), dispatcher());
  ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());

  RunLoopUntil([&]() {
    return fake_env_->FlatlandSessionCount() == 1 &&
           fake_env_->FlatlandSession(0)->PresentCount() == 1;
  });

  auto records = fake_env_->SysmemAllocator()->TakeAllocatedRecords();
  ASSERT_EQ(records.size(), 1u);
  EXPECT_EQ(records[0].pixel_format, fuchsia_images2::PixelFormat::kR8G8B8A8);
  EXPECT_GT(records[0].width, 0u);
  EXPECT_GT(records[0].height, 0u);

  auto session = fake_env_->FlatlandSession(0);
  ASSERT_EQ(session->CreatedImageCount(), 1u);
  auto img_info = session->LastCreatedImageIdAndSize();
  ASSERT_TRUE(img_info.has_value());
  EXPECT_EQ(img_info->first, 1u);
  EXPECT_EQ(img_info->second, fuchsia_math::SizeU(records[0].width, records[0].height));
  ASSERT_EQ(session->ImageDestinationSizes().size(), 1u);
  EXPECT_EQ(session->ImageDestinationSizes()[0].size,
            fuchsia_math::SizeU(records[0].width, records[0].height));

  std::vector<uint8_t> pixels(records[0].size_bytes, 0);
  ASSERT_EQ(records[0].vmo.read(pixels.data(), 0, records[0].size_bytes), ZX_OK);
  EXPECT_TRUE(std::any_of(pixels.begin(), pixels.end(), [](uint8_t b) { return b != 0; }));
}

TEST_F(ViewProviderTest, CreateView2RebindsOnSecondCall) {
  // Part 1: RECTANGLE mode, rebinding after the first Flatland server end closes.
  {
    component::OutgoingDirectory outgoing(dispatcher());
    zx::result app_svc = ServeOutgoingAndOpenSvc(outgoing);
    ASSERT_TRUE(app_svc.is_ok());
    zx::result env_svc = fake_env_->StartAndOpenSvc();
    ASSERT_TRUE(env_svc.is_ok());
    ViewProviderImpl view_provider(outgoing, std::move(env_svc.value()), dispatcher(),
                                   RenderType::RECTANGLE);

    zx::result vp_client_end = component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_svc.value());
    ASSERT_TRUE(vp_client_end.is_ok());
    fidl::Client client(std::move(vp_client_end.value()), dispatcher());

    ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());
    RunLoopUntil([&]() {
      return fake_env_->FlatlandSessionCount() == 1 &&
             fake_env_->FlatlandSession(0)->PresentCount() == 1;
    });

    // Close the first Flatland server end and let ViewProviderImpl process the peer-closed error.
    fake_env_->CloseFlatlandSession(0);
    RunLoopUntilIdle();

    ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());
    RunLoopUntil([&]() {
      return fake_env_->FlatlandSessionCount() == 2 &&
             fake_env_->FlatlandSession(1)->PresentCount() == 1;
    });
    EXPECT_EQ(fake_env_->FlatlandSession(1)->CreateView2TokenValid(), std::vector<bool>({true}));
  }

  // Part 2: COLOR_BLOCK mode, rebinding Flatland, ParentViewportWatcher, and both Allocators.
  {
    fake_env_ = std::make_unique<FakeServiceEnvironment>();
    component::OutgoingDirectory outgoing(dispatcher());
    zx::result app_svc = ServeOutgoingAndOpenSvc(outgoing);
    ASSERT_TRUE(app_svc.is_ok());
    zx::result env_svc = fake_env_->StartAndOpenSvc();
    ASSERT_TRUE(env_svc.is_ok());
    ViewProviderImpl view_provider(outgoing, std::move(env_svc.value()), dispatcher(),
                                   RenderType::COLOR_BLOCK);

    zx::result vp_client_end = component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_svc.value());
    ASSERT_TRUE(vp_client_end.is_ok());
    fidl::Client client(std::move(vp_client_end.value()), dispatcher());

    ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());
    RunLoopUntil([&]() {
      return fake_env_->FlatlandSessionCount() == 1 &&
             fake_env_->FlatlandSession(0)->PresentCount() == 1;
    });

    ASSERT_TRUE(client->CreateView2({MakeCreateView2Args()}).is_ok());
    RunLoopUntil([&]() {
      return fake_env_->FlatlandSessionCount() == 2 &&
             fake_env_->FlatlandSession(1)->PresentCount() == 1;
    });
    EXPECT_EQ(fake_env_->FlatlandSession(1)->CreateView2TokenValid(), std::vector<bool>({true}));
    EXPECT_EQ(fake_env_->FlatlandSession(1)->CreatedImageCount(), 1u);
    EXPECT_EQ(fake_env_->CompositionAllocator()->RegisterCalls(), 2u);
  }
}

TEST_F(ViewProviderTest, CreateView2MissingTokenClosesWithInvalidArgs) {
  component::OutgoingDirectory outgoing(dispatcher());
  zx::result app_svc = ServeOutgoingAndOpenSvc(outgoing);
  ASSERT_TRUE(app_svc.is_ok());
  zx::result env_svc = fake_env_->StartAndOpenSvc();
  ASSERT_TRUE(env_svc.is_ok());
  ViewProviderImpl view_provider(outgoing, std::move(env_svc.value()), dispatcher(),
                                 RenderType::RECTANGLE);

  zx::result vp_client_end = component::ConnectAt<fuchsia_ui_app::ViewProvider>(app_svc.value());
  ASSERT_TRUE(vp_client_end.is_ok());
  ViewProviderEventHandler event_handler;
  fidl::Client client(std::move(vp_client_end.value()), dispatcher(), &event_handler);

  ASSERT_TRUE(client->CreateView2({fuchsia_ui_app::CreateView2Args{}}).is_ok());
  RunLoopUntil([&]() { return event_handler.error_info().has_value(); });

  EXPECT_EQ(event_handler.error_info()->status(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(fake_env_->FlatlandSessionCount(), 0u);
}

}  // namespace
}  // namespace sysmem_example
