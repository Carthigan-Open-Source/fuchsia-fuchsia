// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/engine/display_compositor.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/test_base.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/cpp/task.h>
#include <lib/async/cpp/time.h>
#include <lib/async/default.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/cpp/completion.h>
#include <lib/syslog/cpp/log_level.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/clock.h>
#include <lib/zx/counter.h>
#include <lib/zx/time.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <memory>
#include <span>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <gmock/gmock.h>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/display/util.h"
#include "src/ui/scenic/lib/flatland/engine/engine.h"
#include "src/ui/scenic/lib/flatland/engine/tests/mock_display_coordinator.h"
#include "src/ui/scenic/lib/flatland/flatland_display.h"
#include "src/ui/scenic/lib/flatland/flatland_presenter_impl.h"
#include "src/ui/scenic/lib/flatland/flatland_types.h"
#include "src/ui/scenic/lib/flatland/image_import/image_importer_impl.h"
#include "src/ui/scenic/lib/flatland/image_import/testing/image_import_test_peer.h"
#include "src/ui/scenic/lib/flatland/image_import/testing/image_importer_impl_test_peer.h"
#include "src/ui/scenic/lib/flatland/link_system.h"
#include "src/ui/scenic/lib/flatland/renderer/mock_renderer.h"
#include "src/ui/scenic/lib/flatland/uber_struct_system.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"
#include "src/ui/scenic/lib/utils/check_is_on_thread.h"
#include "src/ui/scenic/lib/utils/dispatcher_holder.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/lib/utils/logging.h"
#include "src/ui/scenic/lib/utils/pmr_stack_arena.h"
#include "src/ui/scenic/lib/view_tree/view_tree_snapshotter.h"
#include "src/ui/scenic/tests/utils/promise.h"

#include <glm/gtx/matrix_transform_2d.hpp>

using ::testing::_;
using ::testing::Eq;
using ::testing::Return;

using allocation::BufferCollectionUsage;
using allocation::ImageMetadata;
using flatland::MockDisplayCoordinator;
using flatland::SrcToDest;

using fuchsia_ui_composition::ImageFlip;
using fuchsia_ui_composition::Orientation;
using integration_tests::ReturnPromise;

namespace fuchsia_hardware_display::wire {

bool operator==(const BufferCollectionId& a, const BufferCollectionId& b) {
  return a.value == b.value;
}

bool operator==(const ImageId& a, const ImageId& b) { return a.value == b.value; }

bool operator==(const LayerId& a, const LayerId& b) { return a.value == b.value; }

}  // namespace fuchsia_hardware_display::wire

namespace fuchsia_hardware_display_types::wire {

bool operator==(const DisplayId& a, const DisplayId& b) { return a.value == b.value; }

}  // namespace fuchsia_hardware_display_types::wire

namespace fuchsia_math::wire {

bool operator==(const RectU& a, const RectU& b) {
  return a.x == b.x && a.y == b.y && a.width == b.width && a.height == b.height;
}

}  // namespace fuchsia_math::wire

namespace flatland::test {

namespace {

constexpr uint32_t kMaxDisplayLayersCount = 2;

// `AddDisplay()` creates the empty-scene layer before the pool layers, and layer ids
// start at 1.
constexpr display::WireLayerId kEmptySceneLayer{.value = 1};

// Returns a matcher matching the `field` from [`fuchsia.hardware.display/Coordinator.FunctionName`]
// FIDL request.
#define MatchRequestField(FunctionName, field, matcher)                                          \
  testing::Field(&fidl::WireRequest<fuchsia_hardware_display::Coordinator::FunctionName>::field, \
                 (matcher))

fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> DuplicateToken(
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>& token) {
  fidl::Arena arena;
  uint32_t mask = ZX_RIGHT_SAME_RIGHTS;
  auto result = fidl::WireCall(token)->DuplicateSync(
      fuchsia_sysmem2::wire::BufferCollectionTokenDuplicateSyncRequest::Builder(arena)
          .rights_attenuation_masks(fidl::VectorView<uint32_t>::FromExternal(&mask, 1))
          .Build());
  FX_CHECK(result.ok());
  FX_CHECK(result->tokens().size() == 1u);
  return std::move(result->tokens()[0]);
}

void SetConstraintsAndClose(fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                            fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                            fuchsia_sysmem2::BufferCollectionConstraints constraints) {
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(token))
          .buffer_collection_request(std::move(server_end))
          .Build());
  ASSERT_TRUE(result.ok());

  fidl::WireSyncClient<fuchsia_sysmem2::BufferCollection> collection(std::move(client_end));
  auto set_result = collection->SetConstraints(
      fuchsia_sysmem2::wire::BufferCollectionSetConstraintsRequest::Builder(arena)
          .constraints(fidl::ToWire(arena, std::move(constraints)))
          .Build());
  ASSERT_TRUE(set_result.ok());
  auto release_result = collection->Release();
  ASSERT_TRUE(release_result.ok());
}

class FakeFrameScheduler : public scheduling::FrameScheduler {
 public:
  void SetRenderContinuously(bool render_continuously) override {}
  void ScheduleUpdateForSession(zx::time requested_presentation_time,
                                scheduling::SchedulingIdPair id_pair, bool squashable,
                                bool schedule_asap) override {}
  void NotifyExpectedPresent(scheduling::SessionId session_id, zx::time expected_present_time,
                             zx::duration frame_interval, bool schedule_asap) override {}
  std::vector<scheduling::FuturePresentationInfo> GetFuturePresentationInfos(
      zx::duration requested_prediction_span) override {
    return {};
  }
  void SetSessionSkipsOnFramePresented(scheduling::SessionId session_id) override {}
  void RemoveSession(scheduling::SessionId session_id) override {}
};

class DummyGpuCollection final : public ImportedCollection::GpuCollection {};

class DummyGpuImage final : public ImportedImage::GpuImage {};

// Self-contained `ImportedImage` + `ImportedCollection` pair configured with terminal states via
// `ImageImportTestPeer` for tests that inspect scene/layer handling without sysmem round-trips.
struct StubClientImage {
  std::shared_ptr<ImportedCollection> collection;
  std::shared_ptr<ImportedImage> image;

  static StubClientImage MakeDisplayReady(
      ImageMetadata metadata = {.collection_id = allocation::GenerateUniqueBufferCollectionId(),
                                .identifier = allocation::GenerateUniqueImageId(),
                                .vmo_index = 0,
                                .width = 128,
                                .height = 256}) {
    StubClientImage stub;
    stub.collection = std::make_shared<ImportedCollection>(metadata.collection_id);
    ImageImportTestPeer::SetCollectionState(
        *stub.collection, ImportedCollection::State::kDisplayCapable,
        fuchsia_hardware_display_types::kImageTilingTypeLinear, /*per_buffer_bytes=*/4096);
    ImageImportTestPeer::SetGpuCollection(*stub.collection, std::make_unique<DummyGpuCollection>());
    ImageImportTestPeer::SetCollectionLiveImages(*stub.collection, 1);

    stub.image = std::make_shared<ImportedImage>(metadata, ImageReadinessPolicy::kOptimistic,
                                                 /*reply_dispatcher=*/nullptr,
                                                 /*on_failure=*/nullptr);
    ImageImportTestPeer::SetCollection(*stub.image, stub.collection);
    ImageImportTestPeer::SetReadyGpuImage(*stub.image, std::make_unique<DummyGpuImage>());
    ImageImportTestPeer::SetWord(*stub.image, ImportWord{
                                                  .display = ImportState::kReady,
                                                  .gpu = ImportState::kReady,
                                                  .released = false,
                                                  .allocated = true,
                                              });
    return stub;
  }

  StubClientImage() = default;
  StubClientImage(const StubClientImage&) = delete;
  StubClientImage& operator=(const StubClientImage&) = delete;
  StubClientImage(StubClientImage&&) noexcept = default;
  StubClientImage& operator=(StubClientImage&&) noexcept = default;

  ~StubClientImage() {
    if (image) {
      ImageImportTestPeer::ClearForDestruction(*image);
    }
    if (collection) {
      ImageImportTestPeer::ClearCollectionForDestruction(*collection);
    }
  }
};

}  // namespace

class DisplayCompositorTest : public gtest::RealLoopFixture {
 public:
  void SetUp() override {
    gtest::RealLoopFixture::SetUp();
    async_set_default_dispatcher(dispatcher());
    dispatcher_setter_.emplace(dispatcher(), dispatcher());

    sysmem_allocator_ = utils::CreateSysmemAllocatorClient(dispatcher(), "DisplayCompositorTest");

    renderer_ = std::make_shared<flatland::MockRenderer>();

    zx::result endpoints_result = fidl::CreateEndpoints<fuchsia_hardware_display::Coordinator>();
    FX_CHECK(endpoints_result.is_ok())
        << "Failed to create FIDL endpoints for the display coordinator: "
        << endpoints_result.status_string();
    auto [coordinator_client, coordinator_server] = std::move(endpoints_result).value();

    mock_display_coordinator_ =
        std::make_unique<testing::StrictMock<flatland::MockDisplayCoordinator>>();
    // The `fidl::Server` requires the binding and teardown to occur on the
    // same thread where the FIDL server runs.
    libsync::Completion completion;
    async::PostTask(
        display_coordinator_loop_.dispatcher(),
        [this, &completion, coordinator_server = std::move(coordinator_server)]() mutable {
          mock_display_coordinator_->Bind(std::move(coordinator_server),
                                          display_coordinator_loop_.dispatcher());
          completion.Signal();
        });
    display_coordinator_loop_.StartThread("display-coordinator-loop");
    completion.Wait();

    coordinator_proxy_ = std::make_shared<display::CoordinatorProxy>(std::move(coordinator_client),
                                                                     reply_loop_.dispatcher());
    RebuildCompositor();
  }

  void TearDown() override {
    display_compositor_.reset();
    if (image_importer_) {
      image_importer_->StopOnMain();
      image_importer_.reset();
    }
    renderer_.reset();
    coordinator_proxy_.reset();

    // Ensure main, reply, and coordinator loops finish handling all pending tasks before
    // destroying `mock_display_coordinator_`.
    RunLoopUntilIdle();
    reply_loop_.RunUntilIdle();
    libsync::Completion completion;
    async::PostTask(display_coordinator_loop_.dispatcher(), [this, &completion]() mutable {
      display_coordinator_loop_.RunUntilIdle();
      mock_display_coordinator_.reset();
      completion.Signal();
    });
    completion.Wait();
    display_coordinator_loop_.Quit();
    display_coordinator_loop_.JoinThreads();

    dispatcher_setter_.reset();
    gtest::RealLoopFixture::TearDown();
  }

  void RebuildCompositor(ImageImporterImpl::Config importer_config = {.worker_pool_size = 0},
                         DisplayCompositorConfig compositor_config = {}) {
    if (display_compositor_) {
      EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
      display_compositor_.reset();
    }
    if (image_importer_) {
      image_importer_->StopOnMain();
      image_importer_.reset();
    }
    inspector_ = inspect::Inspector();
    image_importer_ = flatland::ImageImporterImpl::New(
        importer_config, dispatcher(), coordinator_proxy_, reply_loop_, renderer_,
        []() -> std::optional<zx::time> { return std::nullopt; },
        inspector_.GetRoot().CreateChild("ImageImporter"), "");
    display_compositor_ = std::make_shared<flatland::DisplayCompositor>(
        dispatcher(), coordinator_proxy_, renderer_,
        utils::CreateSysmemAllocatorClient(dispatcher(), "display_compositor_unittest"),
        image_importer_, compositor_config);
  }

  void FlushCoordinatorLoop() {
    libsync::Completion completion;
    async::PostTask(display_coordinator_loop_.dispatcher(),
                    [&completion]() { completion.Signal(); });
    completion.Wait();
  }

  // Issues a synchronous two-way FIDL call on the coordinator channel so that all preceding
  // one-way calls (such as `SetLayerImage2`, `CommitConfig`, and `DiscardConfig`) are dequeued and
  // dispatched on `mock_display_coordinator_` before registering subsequent `EXPECT_CALL`s.
  void SyncCoordinatorChannel() {
    EXPECT_CALL(*mock_display_coordinator_, GetLatestCommittedConfigStamp(_))
        .WillOnce(testing::Invoke(
            [](MockDisplayCoordinator::GetLatestCommittedConfigStampCompleter::Sync& completer) {
              completer.Reply({.value = 1});
            }));
    ASSERT_TRUE(coordinator_proxy_->raw().sync()->GetLatestCommittedConfigStamp().ok());
  }

  void PumpLoops() {
    for (int i = 0; i < 4; ++i) {
      FlushCoordinatorLoop();
      reply_loop_.RunUntilIdle();
      RunLoopUntilIdle();
    }
    reply_loop_.RunUntilIdle();
  }

  fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> CreateToken() {
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    fidl::Arena arena;
    fidl::OneWayStatus result = sysmem_allocator_->AllocateSharedCollection(
        fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
            .token_request(std::move(server_end))
            .Build());
    FX_DCHECK(result.ok());
    auto sync_result = fidl::WireCall(client_end)->Sync();
    FX_DCHECK(sync_result.ok());
    return std::move(client_end);
  }

  void SendOnVsyncEvent(display::WireConfigStamp stamp) {
    SendOnVsyncEvent(display::DisplayId(1), stamp);
  }

  void SendOnVsyncEvent(display::DisplayId display_id, display::WireConfigStamp stamp) {
    SendOnVsyncEventAt(display_id, stamp, zx::time_monotonic());
  }

  void SendOnVsyncEventAt(display::WireConfigStamp stamp, zx::time_monotonic timestamp) {
    SendOnVsyncEventAt(display::DisplayId(1), stamp, timestamp);
  }

  void SendOnVsyncEventAt(display::DisplayId display_id, display::WireConfigStamp stamp,
                          zx::time_monotonic timestamp) {
    display_compositor_->OnConfigLatched(display_id, timestamp, stamp);
  }

  std::deque<DisplayCompositor::ApplyConfigInfo> GetPendingApplyConfigs() {
    return display_compositor_->pending_apply_configs_;
  }

  bool TryDirectToDisplay(std::span<const RenderData> render_data_list) {
    utils::PmrStackArena<32 * sizeof(ImportedImage*)> arena;
    std::pmr::vector<ImportedImage*> raw_images(arena.resource());
    for (const auto& data : render_data_list) {
      for (const auto& layer : data.layers) {
        if (const auto* img = std::get_if<ResolvedLayer::ImageContent>(&layer.content)) {
          FX_CHECK(img->image != nullptr);
          raw_images.push_back(img->image);
        }
      }
    }
    std::pmr::vector<ImportedImage*> unique_images(arena.resource());
    DeduplicateImages(raw_images, unique_images);
    return display_compositor_
               ->TryDirectToDisplay(render_data_list, unique_images, /*frame_number=*/1,
                                    /*trace_flow_id=*/1)
               .outcome == FrameOutcome::kDirect;
  }

  fpromise::promise<> ImportRenderTargetImage(const ImageMetadata& metadata, uint32_t tiling_type) {
    return display_compositor_->ImportRenderTargetImage(metadata, tiling_type);
  }

  // Populates `display_engine_data_map_[display_id]` with a synthetic render target and wait
  // event so `PerformGpuComposition()` can run without going through `AddDisplay()` sysmem
  // allocation.
  void AddSyntheticRenderTarget(display::DisplayId display_id, const ImageMetadata& render_target) {
    auto& display_engine_data = display_compositor_->display_engine_data_map_.at(display_id);
    display_engine_data.vmo_count += 1;
    display_engine_data.render_targets.push_back(render_target);
    display_engine_data.render_target_tiling_type =
        fuchsia_hardware_display_types::kImageTilingTypeLinear;
    zx::event wait_event;
    FX_CHECK(zx::event::create(0, &wait_event) == ZX_OK);
    display_engine_data.frame_event_datas.push_back({
        .wait_id = display::EventId(display_engine_data.vmo_count),
        .wait_event = std::move(wait_event),
    });
  }

  // Clears the synthetic render target added by `AddSyntheticRenderTarget()` before teardown so
  // `~DisplayCompositor()` does not call `ReleaseEvent()` on the synthetic wait event.
  void ClearSyntheticRenderTargets(display::DisplayId display_id) {
    auto& display_engine_data = display_compositor_->display_engine_data_map_.at(display_id);
    display_engine_data.frame_event_datas.clear();
    display_engine_data.render_targets.clear();
    display_engine_data.vmo_count = 0;
  }

  void SetDisplayVsyncTiming(display::DisplayId display_id,
                             std::shared_ptr<const scheduling::VsyncTiming> vsync_timing) {
    display_compositor_->display_engine_data_map_.at(display_id).vsync_timing =
        std::move(vsync_timing);
  }

  uint32_t GetCurrVmo(display::DisplayId display_id) const {
    return display_compositor_->display_engine_data_map_.at(display_id).curr_vmo;
  }

  std::vector<display::LayerId>& GetDisplayLayersForTest(display::DisplayId display_id) {
    return display_compositor_->display_engine_data_map_.at(display_id).layers;
  }

  std::optional<display::WireConfigStamp> CallPerformGpuCompositionForTest(
      uint64_t frame_number, zx::time_monotonic presentation_time,
      std::span<const RenderData> render_data_list) {
    return display_compositor_->PerformGpuComposition(
        frame_number, /*trace_flow_id=*/0, presentation_time, render_data_list, {}, {}, {},
        [](const scheduling::Timestamps&) {}, /*out_omitted_counts=*/nullptr);
  }

  // Registers and allocates a sysmem2 client collection through `image_importer_`. When
  // `display_capable` is false, the coordinator token sets incompatible constraints so sysmem2
  // prunes the display child branch and the collection finishes as `kGpuOnly`.
  void ImportClientCollectionForTest(allocation::GlobalBufferCollectionId collection_id,
                                     bool display_capable = true, uint32_t buffer_count = 2) {
    auto compositor_token = CreateToken();
    auto client_token = DuplicateToken(compositor_token);

    EXPECT_CALL(*renderer_, CreateGpuCollection(collection_id, _))
        .Times(1)
        .WillOnce([this](allocation::GlobalBufferCollectionId,
                         fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> gpu_token)
                      -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuCollection>> {
          fuchsia_sysmem2::BufferCollectionConstraints gpu_constraints;
          fuchsia_sysmem2::BufferUsage gpu_usage;
          gpu_usage.none(fuchsia_sysmem2::kNoneUsage);
          gpu_constraints.usage(std::move(gpu_usage));
          gpu_constraints.min_buffer_count_for_camping(1);
          SetConstraintsAndClose(sysmem_allocator_, std::move(gpu_token),
                                 std::move(gpu_constraints));
          return fit::ok(std::make_unique<DummyGpuCollection>());
        });

    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> captured_display_token;
    if (image_importer_->SupportsDirectToDisplay()) {
      const display::WireBufferCollectionId display_collection_id =
          display::ToDisplayFidlBufferCollectionId(collection_id);
      EXPECT_CALL(
          *mock_display_coordinator_,
          ImportBufferCollection(MatchRequestField(ImportBufferCollection, buffer_collection_id,
                                                   Eq(display_collection_id)),
                                 _))
          .Times(1)
          .WillOnce(testing::Invoke(
              [&captured_display_token](
                  fuchsia_hardware_display::wire::CoordinatorImportBufferCollectionRequest* request,
                  MockDisplayCoordinator::ImportBufferCollectionCompleter::Sync& completer) {
                captured_display_token = std::move(request->buffer_collection_token);
                completer.Reply(fit::ok());
              }));
      EXPECT_CALL(*mock_display_coordinator_,
                  SetBufferCollectionConstraints(
                      MatchRequestField(SetBufferCollectionConstraints, buffer_collection_id,
                                        Eq(display_collection_id)),
                      _))
          .Times(1)
          .WillOnce(testing::Invoke(
              [](fuchsia_hardware_display::wire::CoordinatorSetBufferCollectionConstraintsRequest*,
                 MockDisplayCoordinator::SetBufferCollectionConstraintsCompleter::Sync& completer) {
                completer.Reply(fit::ok());
              }));
      EXPECT_CALL(
          *mock_display_coordinator_,
          ReleaseBufferCollection(MatchRequestField(ReleaseBufferCollection, buffer_collection_id,
                                                    Eq(display_collection_id)),
                                  _))
          .Times(1)
          .WillOnce(Return());
    }

    EXPECT_TRUE(RunPromise(image_importer_->ImportBufferCollection(
        collection_id, sysmem_allocator_, std::move(compositor_token),
        BufferCollectionUsage::kClientImage)));

    fuchsia_sysmem2::BufferCollectionConstraints client_constraints;
    fuchsia_sysmem2::BufferUsage client_usage;
    client_usage.cpu(fuchsia_sysmem2::kCpuUsageWriteOften);
    client_constraints.usage(std::move(client_usage));
    client_constraints.min_buffer_count(buffer_count);
    fuchsia_sysmem2::BufferMemoryConstraints bmc;
    bmc.cpu_domain_supported(true);
    bmc.ram_domain_supported(true);
    client_constraints.buffer_memory_constraints(std::move(bmc));
    fuchsia_sysmem2::ImageFormatConstraints ifc;
    ifc.pixel_format(fuchsia_images2::PixelFormat::kB8G8R8A8);
    ifc.pixel_format_modifier(fuchsia_images2::PixelFormatModifier::kLinear);
    ifc.color_spaces(std::vector{fuchsia_images2::ColorSpace::kSrgb});
    ifc.min_size(fuchsia_math::SizeU{{.width = 1, .height = 1}});
    ifc.max_size(fuchsia_math::SizeU{{.width = 1024, .height = 1024}});
    ifc.required_max_size_list(std::vector{fuchsia_math::SizeU{{.width = 1024, .height = 1024}}});
    client_constraints.image_format_constraints(std::vector{std::move(ifc)});
    SetConstraintsAndClose(sysmem_allocator_, std::move(client_token),
                           std::move(client_constraints));

    if (captured_display_token.is_valid()) {
      fuchsia_sysmem2::BufferCollectionConstraints disp_constraints;
      fuchsia_sysmem2::BufferUsage disp_usage;
      disp_usage.none(fuchsia_sysmem2::kNoneUsage);
      disp_constraints.usage(std::move(disp_usage));
      disp_constraints.min_buffer_count_for_camping(1);
      if (!display_capable) {
        fuchsia_sysmem2::ImageFormatConstraints disp_ifc;
        disp_ifc.pixel_format(fuchsia_images2::PixelFormat::kR8G8B8A8);
        disp_ifc.pixel_format_modifier(fuchsia_images2::PixelFormatModifier::kLinear);
        disp_ifc.color_spaces(std::vector{fuchsia_images2::ColorSpace::kSrgb});
        disp_ifc.min_size(fuchsia_math::SizeU{{.width = 2048, .height = 2048}});
        disp_ifc.max_size(fuchsia_math::SizeU{{.width = 4096, .height = 4096}});
        disp_constraints.image_format_constraints(std::vector{std::move(disp_ifc)});
      }
      SetConstraintsAndClose(sysmem_allocator_, std::move(captured_display_token),
                             std::move(disp_constraints));
    }
  }

  std::shared_ptr<ImportedImage> ImportClientImageForTest(
      ImageMetadata& metadata, ImageReadinessPolicy policy = ImageReadinessPolicy::kOptimistic) {
    metadata.identifier = allocation::kInvalidImageId;
    auto img = image_importer_->ImportImage(
        metadata, policy, std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()),
        /*on_failure=*/nullptr);
    FX_CHECK(img != nullptr);
    metadata.identifier = img->id();
    RunLoopUntil([this, &img] {
      reply_loop_.RunUntilIdle();
      return img->word().allocated;
    });
    return img;
  }

  void ExpectDisplayImportAndRelease(display::WireBufferCollectionId collection_id,
                                     uint32_t buffer_index, display::WireImageId image_id) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        ImportImage(
            testing::AllOf(MatchRequestField(ImportImage, buffer_collection_id, Eq(collection_id)),
                           MatchRequestField(ImportImage, buffer_index, Eq(buffer_index)),
                           MatchRequestField(ImportImage, image_id, Eq(image_id))),
            _))
        .Times(1)
        .WillOnce(
            testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                               MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
              completer.Reply(fit::ok());
            }));
    EXPECT_CALL(*mock_display_coordinator_,
                ReleaseImage(MatchRequestField(ReleaseImage, image_id, Eq(image_id)), _))
        .Times(1)
        .WillOnce(Return());
  }

  // Builds a full-image `ResolvedLayer` for `image`.
  static ResolvedLayer MakeImageLayer(ImportedImage* image) {
    FX_CHECK(image != nullptr);
    const auto& metadata = image->metadata();
    return ResolvedLayer{
        .geometry = SrcToDest(types::RectangleF({.x = 0,
                                                 .y = 0,
                                                 .width = static_cast<float>(metadata.width),
                                                 .height = static_cast<float>(metadata.height)}),
                              types::RectangleF({.x = 0,
                                                 .y = 0,
                                                 .width = static_cast<float>(metadata.width),
                                                 .height = static_cast<float>(metadata.height)}),
                              types::RotateFlip::kIdentity()),
        .multiply_color = {1.f, 1.f, 1.f, 1.f},
        .blend_mode = BlendMode::kReplace(),
        .content = ResolvedLayer::ImageContent{
            .image_id = metadata.identifier,
            .width = metadata.width,
            .height = metadata.height,
            .image = image,
        },
    };
  }

  // `AddDisplay()` with the mock expectations it needs. Layer ids are 1 (the
  // empty-scene layer) through `kMaxDisplayLayersCount + 1`.
  void AddDisplayWithExpectations(display::Display* display, const DisplayInfo& display_info) {
    next_layer_id_ = 1;
    EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
        .Times(kMaxDisplayLayersCount + 1)
        .WillRepeatedly(testing::Invoke(
            [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                       request,
                   MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
              EXPECT_EQ(request->layer_id.value, next_layer_id_++);
              completer.Reply(fit::ok());
            }));
    EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));
    display_compositor_->AddDisplay(display, display_info, /*num_vmos*/ 0,
                                    /*out_buffer_collection*/ nullptr);
  }

  // Expectations for the `DisplayCompositor` destructor after `AddDisplayWithExpectations()`.
  void ExpectDisplayCleanup(uint32_t num_displays = 1) {
    const uint64_t total_layers =
        static_cast<uint64_t>(num_displays) * (kMaxDisplayLayersCount + 1);
    for (uint64_t i = 1; i <= total_layers; ++i) {
      EXPECT_CALL(
          *mock_display_coordinator_,
          DestroyLayer(
              MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
          .Times(1)
          .WillOnce(Return());
    }
    EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  }

  struct SingleDisplayGpuDamageSetup {
    display::DisplayId display_id{1};
    glm::uvec2 resolution{1024, 768};
    std::unique_ptr<display::Display> display;
    std::vector<ImageMetadata> render_targets;
    StubClientImage stub;
    ResolvedLayer layer;
    RenderData render_data;
  };

  std::unique_ptr<SingleDisplayGpuDamageSetup> CreateSingleDisplayGpuDamageSetup(
      uint32_t vmo_count) {
    auto setup = std::make_unique<SingleDisplayGpuDamageSetup>();
    const DisplayInfo kDisplayInfo = {setup->resolution, {kPixelFormat}, kMaxDisplayLayersCount};
    setup->display =
        std::make_unique<display::Display>(setup->display_id.ToFidl(), setup->resolution.x,
                                           setup->resolution.y, kMaxDisplayLayersCount);
    AddDisplayWithExpectations(setup->display.get(), kDisplayInfo);

    setup->render_targets.reserve(vmo_count);
    for (uint32_t i = 0; i < vmo_count; ++i) {
      ImageMetadata rt = {
          .collection_id = allocation::GenerateUniqueBufferCollectionId(),
          .identifier = allocation::GenerateUniqueImageId(),
          .vmo_index = i,
          .width = setup->resolution.x,
          .height = setup->resolution.y,
      };
      AddSyntheticRenderTarget(setup->display_id, rt);
      setup->render_targets.push_back(rt);
    }

    setup->stub = StubClientImage::MakeDisplayReady();
    setup->layer = MakeImageLayer(setup->stub.image.get());
    setup->layer.layer_handle = LayerHandle(1, 1);
    std::get<ResolvedLayer::ImageContent>(setup->layer.content).content_serial = 1;
    setup->render_data = {
        .display_id = setup->display_id,
        .layers = std::span<const ResolvedLayer>(&setup->layer, 1),
    };

    EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillRepeatedly(Return(false));
    return setup;
  }

  uint64_t ReadImageImporterUintProperty(const std::string& name) {
    auto result = fpromise::run_single_threaded(inspect::ReadFromInspector(inspector_));
    FX_CHECK(result.is_ok());
    const auto hierarchy = result.take_value();
    const auto* importer_node = hierarchy.GetByPath({"ImageImporter"});
    FX_CHECK(importer_node);
    const auto* prop = importer_node->node().get_property<inspect::UintPropertyValue>(name);
    FX_CHECK(prop) << "Missing ImageImporter Inspect property: " << name;
    return prop->value();
  }

  // One `SetDisplayPowerMode()` call on the mock, replying `reply`. Set this up right
  // before each `DisplayCompositor::SetDisplayPowerMode()` call.
  void ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode expected_mode,
                                 zx_status_t reply) {
    EXPECT_CALL(*mock_display_coordinator_, SetDisplayPowerMode(_, _))
        .Times(1)
        .WillOnce(testing::Invoke(
            [expected_mode, reply](
                fuchsia_hardware_display::wire::CoordinatorSetDisplayPowerModeRequest* request,
                MockDisplayCoordinator::SetDisplayPowerModeCompleter::Sync& completer) {
              EXPECT_EQ(request->power_mode, expected_mode);
              if (reply == ZX_OK) {
                completer.Reply(fit::ok());
              } else {
                completer.Reply(fit::error(reply));
              }
            }));
  }

 protected:
  uint64_t next_layer_id_ = 1;

  bool RunPromise(fpromise::promise<> promise) {
    async::Executor executor(dispatcher());
    bool done = false;
    bool success = false;
    executor.schedule_task(promise.then([&done, &success](fpromise::result<>& result) {
      done = true;
      success = result.is_ok();
    }));
    RunLoopUntil([this, &done] {
      reply_loop_.RunUntilIdle();
      return done;
    });
    return success;
  }

  static constexpr fuchsia_images2::PixelFormat kPixelFormat =
      fuchsia_images2::PixelFormat::kB8G8R8A8;

  async::Loop display_coordinator_loop_{&kAsyncLoopConfigNeverAttachToThread};
  std::unique_ptr<flatland::MockDisplayCoordinator> mock_display_coordinator_;
  async::Loop reply_loop_{&kAsyncLoopConfigNeverAttachToThread};
  std::shared_ptr<display::CoordinatorProxy> coordinator_proxy_;
  std::shared_ptr<flatland::MockRenderer> renderer_;
  inspect::Inspector inspector_;
  std::shared_ptr<flatland::ImageImporterImpl> image_importer_;
  std::shared_ptr<flatland::DisplayCompositor> display_compositor_;

  // Only for use on the main thread. Establish a new connection when on the
  // `MockDisplayCoordinator` thread.
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;

  std::optional<utils::ScopedThreadDispatcherSetter> dispatcher_setter_;
  FakeFrameScheduler fake_frame_scheduler_;

  void HardwareFrameCorrectnessWithRotationTester(
      fuchsia_math::wire::RectU expected_dst,
      display::WireCoordinateTransformation expected_transform);
};

// This test checks that `DisplayCompositor` properly processes `ConfigStamp` from Vsync.
TEST_F(DisplayCompositorTest, VsyncConfigStampAreProcessed) {
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillRepeatedly(
          testing::Invoke([&](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));

  static constexpr display::WireConfigStamp kConfigStamp1(1);
  static constexpr display::WireConfigStamp kConfigStamp2(2);
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(2).WillRepeatedly(Return());
  display_compositor_->RenderFrame(1, zx::time_monotonic(1), std::span<const RenderData>(), {}, {},
                                   {}, [](const scheduling::Timestamps&) {});
  display_compositor_->RenderFrame(2, zx::time_monotonic(2), std::span<const RenderData>(), {}, {},
                                   {}, [](const scheduling::Timestamps&) {});

  EXPECT_EQ(2u, GetPendingApplyConfigs().size());

  // Sending another vsync should be skipped.
  static constexpr display::WireConfigStamp kConfigStamp3(3);
  SendOnVsyncEvent({kConfigStamp3});
  EXPECT_EQ(2u, GetPendingApplyConfigs().size());

  // Sending later vsync should signal and remove the earlier one too.
  SendOnVsyncEvent(kConfigStamp2);
  EXPECT_EQ(0u, GetPendingApplyConfigs().size());
}

// When compositing directly to a hardware display layer, the display coordinator
// takes in source and destination `Frame` object types, which mirrors flatland usage.
// The source frames are nonnormalized UV coordinates and the destination frames are
// screenspace coordinates given in pixels. So this test makes sure that the rectangle
// and frame data that is generated by flatland sends along to the display coordinator
// the proper source and destination frame data. Each source and destination frame pair
// should be added to its own layer on the display.
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessTest) {
  const uint64_t kGlobalBufferCollectionId = allocation::GenerateUniqueBufferCollectionId();
  const display::WireBufferCollectionId kDisplayBufferCollectionId =
      display::ToDisplayFidlBufferCollectionId(kGlobalBufferCollectionId);

  // Add an image.
  ImageMetadata parent_image_metadata = ImageMetadata{
      .collection_id = kGlobalBufferCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };

  // Add an image.
  ImageMetadata child_image_metadata = ImageMetadata{
      .collection_id = kGlobalBufferCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 1,
      .width = 512,
      .height = 1024,
  };

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);

  // We will end up with 2 source frames, 2 destination frames, and two layers being sent to the
  // display.
  const fuchsia_math::wire::RectU kExpectedSources[2] = {
      {.x = 0u, .y = 0u, .width = 512, .height = 1024u},
      {.x = 0u, .y = 0u, .width = 128u, .height = 256u},
  };

  const fuchsia_math::wire::RectU kExpectedDestinations[2] = {
      {.x = 5u, .y = 7u, .width = 30, .height = 40u},
      {.x = 9u, .y = 13u, .width = 10u, .height = 20u},
  };

  auto MakeRect = [](const fuchsia_math::wire::RectU& src, const fuchsia_math::wire::RectU& dst) {
    return SrcToDest(types::RectangleF({.x = static_cast<float>(src.x),
                                        .y = static_cast<float>(src.y),
                                        .width = static_cast<float>(src.width),
                                        .height = static_cast<float>(src.height)}),
                     types::RectangleF({.x = static_cast<float>(dst.x),
                                        .y = static_cast<float>(dst.y),
                                        .width = static_cast<float>(dst.width),
                                        .height = static_cast<float>(dst.height)}),
                     types::RotateFlip::kIdentity());
  };

  ImportClientCollectionForTest(kGlobalBufferCollectionId, /*display_capable=*/true,
                                /*buffer_count=*/2);

  auto parent_image = ImportClientImageForTest(parent_image_metadata);
  const display::WireImageId fidl_parent_image_id = parent_image_metadata.identifier.ToFidl();
  EXPECT_CALL(*renderer_, CreateGpuImage(parent_image_metadata, _, _)).Times(0);
  ExpectDisplayImportAndRelease(kDisplayBufferCollectionId, /*buffer_index=*/0,
                                fidl_parent_image_id);

  auto child_image = ImportClientImageForTest(child_image_metadata);
  const display::WireImageId fidl_child_image_id = child_image_metadata.identifier.ToFidl();
  EXPECT_CALL(*renderer_, CreateGpuImage(child_image_metadata, _, _)).Times(0);
  ExpectDisplayImportAndRelease(kDisplayBufferCollectionId, /*buffer_index=*/1,
                                fidl_child_image_id);

  EXPECT_CALL(*renderer_, SetColorConversionValues(_, _, _)).WillOnce(Return());
  display_compositor_->SetColorConversionValues({1, 0, 0, 0, 1, 0, 0, 0, 1}, {0.1f, 0.2f, 0.3f},
                                                {-0.3f, -0.2f, -0.1f});

  // Setup the `EXPECT_CALL`s for gmock.
  uint64_t layer_id_value = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(3)
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, layer_id_value++);
            completer.Reply(fit::ok());
          }));
  // The empty-scene layer is not displayed, so the proxy does not send its color config.
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(0);

  std::vector<display::WireLayerId> layers = {{.value = 2}, {.value = 3}};

  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(
              MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
              MatchRequestField(SetDisplayLayers, layer_ids, testing::ElementsAreArray(layers))),
          _))
      .Times(1)
      .WillOnce(Return());

  // Make sure each layer has all of its components set properly.
  display::WireImageId fidl_image_ids[] = {child_image_metadata.identifier.ToFidl(),
                                           parent_image_metadata.identifier.ToFidl()};
  for (uint32_t i = 0; i < 2; i++) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        SetLayerPrimaryConfig(MatchRequestField(SetLayerPrimaryConfig, layer_id, Eq(layers[i])), _))
        .Times(1)
        .WillOnce(Return());

    EXPECT_CALL(
        *mock_display_coordinator_,
        SetLayerPrimaryPosition(
            testing::AllOf(MatchRequestField(SetLayerPrimaryPosition, layer_id, Eq(layers[i])),
                           MatchRequestField(SetLayerPrimaryPosition, image_source_transformation,
                                             Eq(display::WireCoordinateTransformation::kIdentity))),
            _))
        .Times(1)
        .WillOnce(testing::Invoke(
            [kExpectedSources, kExpectedDestinations, index = i](
                fuchsia_hardware_display::wire::CoordinatorSetLayerPrimaryPositionRequest* request,
                MockDisplayCoordinator::SetLayerPrimaryPositionCompleter::Sync& completer) {
              EXPECT_EQ(request->image_source, kExpectedSources[index]);
              EXPECT_EQ(request->display_destination, kExpectedDestinations[index]);
            }));

    EXPECT_CALL(
        *mock_display_coordinator_,
        SetLayerPrimaryAlpha(MatchRequestField(SetLayerPrimaryAlpha, layer_id, Eq(layers[i])), _))
        .Times(1)
        .WillOnce(Return());

    EXPECT_CALL(
        *mock_display_coordinator_,
        SetLayerImage2(
            testing::AllOf(MatchRequestField(SetLayerImage2, layer_id, Eq(layers[i])),
                           MatchRequestField(SetLayerImage2, image_id, Eq(fidl_image_ids[i]))),
            _))
        .Times(1)
        .WillOnce(Return());
  }

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1);
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayColorConversion(_, _)).Times(1);
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1);

  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([&](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));

  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));

  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);
  display_compositor_->AddDisplay(&display, display_info, /*num_vmos*/ 0,
                                  /*out_buffer_collection*/ nullptr);

  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  ResolvedLayer child_layer = {
      .geometry = MakeRect(kExpectedSources[0], kExpectedDestinations[0]),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::ImageContent{.image_id = child_image_metadata.identifier,
                                             .width = child_image_metadata.width,
                                             .height = child_image_metadata.height,
                                             .image = child_image.get()},
  };
  ResolvedLayer parent_layer = {
      .geometry = MakeRect(kExpectedSources[1], kExpectedDestinations[1]),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::ImageContent{.image_id = parent_image_metadata.identifier,
                                             .width = parent_image_metadata.width,
                                             .height = parent_image_metadata.height,
                                             .image = parent_image.get()},
  };
  std::array resolved_layers = {child_layer, parent_layer};
  RenderData render_data = {.display_id = kDisplayId, .layers = resolved_layers};
  std::span<const RenderData> render_data_list(&render_data, 1);

  display_compositor_->RenderFrame(1, zx::time_monotonic(1), render_data_list, {}, {}, {},
                                   [](const scheduling::Timestamps&) {});

  // Cleanup: All layers should be destroyed.
  for (uint64_t i = 1; i < layer_id_value; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
}

// The rotation and flip tests below share the following setup:
// the layer draws a 128×256 image (full sample region) into a 10×20 destination rect
// at the origin; each test below varies only the rotation/flip.
void DisplayCompositorTest::HardwareFrameCorrectnessWithRotationTester(
    const fuchsia_math::wire::RectU expected_dst,
    display::WireCoordinateTransformation expected_transform) {
  const uint64_t kGlobalBufferCollectionId = allocation::GenerateUniqueBufferCollectionId();
  const display::WireBufferCollectionId kDisplayBufferCollectionId =
      display::ToDisplayFidlBufferCollectionId(kGlobalBufferCollectionId);

  // Add an image.
  ImageMetadata parent_image_metadata = ImageMetadata{
      .collection_id = kGlobalBufferCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);

  // We will end up with 1 source frame, 1 destination frame, and one layer being sent to the
  // display.
  const fuchsia_math::wire::RectU kExpectedSource = {
      .x = 0u, .y = 0u, .width = 128u, .height = 256u};

  ImportClientCollectionForTest(kGlobalBufferCollectionId, /*display_capable=*/true,
                                /*buffer_count=*/1);

  auto parent_image = ImportClientImageForTest(parent_image_metadata);
  const display::WireImageId fidl_parent_image_id = parent_image_metadata.identifier.ToFidl();
  EXPECT_CALL(*renderer_, CreateGpuImage(parent_image_metadata, _, _)).Times(0);
  ExpectDisplayImportAndRelease(kDisplayBufferCollectionId, /*buffer_index=*/0,
                                fidl_parent_image_id);

  EXPECT_CALL(*renderer_, SetColorConversionValues(_, _, _)).WillOnce(Return());

  display_compositor_->SetColorConversionValues({1, 0, 0, 0, 1, 0, 0, 0, 1}, {0.1f, 0.2f, 0.3f},
                                                {-0.3f, -0.2f, -0.1f});

  // Setup the `EXPECT_CALL`s for gmock.
  // Note that a couple of layers are created upfront for the display.
  uint64_t layer_id_value = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(3)
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, layer_id_value++);
            completer.Reply(fit::ok());
          }));
  // The empty-scene layer is not displayed, so the proxy does not send its color config.
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(0);

  // However, we only set one display layer for the image.
  const std::vector<fuchsia_hardware_display::wire::LayerId> layers = {{.value = 2}};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(
              MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
              MatchRequestField(SetDisplayLayers, layer_ids, testing::ElementsAreArray(layers))),
          _))
      .Times(1)
      .WillOnce(Return());

  const display::WireImageId fidl_collection_image_id = parent_image_metadata.identifier.ToFidl();
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerPrimaryConfig(MatchRequestField(SetLayerPrimaryConfig, layer_id, Eq(layers[0])), _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerPrimaryPosition(
          testing::AllOf(MatchRequestField(SetLayerPrimaryPosition, layer_id, Eq(layers[0])),
                         MatchRequestField(SetLayerPrimaryPosition, image_source_transformation,
                                           Eq(expected_transform))),
          _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [kExpectedSource, expected_dst](
              fuchsia_hardware_display::wire::CoordinatorSetLayerPrimaryPositionRequest* request,
              MockDisplayCoordinator::SetLayerPrimaryPositionCompleter::Sync& completer) {
            EXPECT_EQ(request->image_source, kExpectedSource);
            EXPECT_EQ(request->display_destination, expected_dst);
          }));
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerPrimaryAlpha(MatchRequestField(SetLayerPrimaryAlpha, layer_id, Eq(layers[0])), _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerImage2(
          testing::AllOf(MatchRequestField(SetLayerImage2, layer_id, Eq(layers[0])),
                         MatchRequestField(SetLayerImage2, image_id, Eq(fidl_collection_image_id))),
          _))
      .Times(1)
      .WillOnce(Return());

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayColorConversion(_, _)).Times(1);
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1);

  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([&](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));

  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));

  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);
  display_compositor_->AddDisplay(&display, display_info, /*num_vmos*/ 0,
                                  /*out_buffer_collection*/ nullptr);

  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  ResolvedLayer layer = {
      .geometry =
          SrcToDest(types::RectangleF({.x = 0.f, .y = 0.f, .width = 128.f, .height = 256.f}),
                    types::RectangleF({.x = static_cast<float>(expected_dst.x),
                                       .y = static_cast<float>(expected_dst.y),
                                       .width = static_cast<float>(expected_dst.width),
                                       .height = static_cast<float>(expected_dst.height)}),
                    types::RotateFlip::From(expected_transform)),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::ImageContent{.image_id = parent_image_metadata.identifier,
                                             .width = parent_image_metadata.width,
                                             .height = parent_image_metadata.height,
                                             .image = parent_image.get()},
  };
  RenderData render_data = {.display_id = kDisplayId,
                            .layers = std::span<const ResolvedLayer>(&layer, 1)};
  std::span<const RenderData> render_data_list(&render_data, 1);

  display_compositor_->RenderFrame(1, zx::time_monotonic(1), render_data_list, {}, {}, {},
                                   [](const scheduling::Timestamps&) {});

  for (uint64_t i = 1; i < layer_id_value; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1);
}

// With90DegreeRotationTest
//   90° CCW rotation swaps the destination's W/H: 10×20 -> 20×10 at the origin.
//   Display transform: rotate CCW 90°.
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWith90DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 20u, .height = 10u};
  HardwareFrameCorrectnessWithRotationTester(kExpectedDest,
                                             display::WireCoordinateTransformation::kRotateCcw90);
}

// With180DegreeRotationTest
//   180° rotation preserves W/H: destination stays 10×20 at the origin.
//   Display transform: rotate CCW 180°.
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWith180DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 10u, .height = 20u};
  HardwareFrameCorrectnessWithRotationTester(kExpectedDest,
                                             display::WireCoordinateTransformation::kRotateCcw180);
}

// With270DegreeRotationTest
//   270° CCW rotation swaps W/H: 10×20 -> 20×10 at the origin.
//   Display transform: rotate CCW 270°.
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWith270DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 20u, .height = 10u};
  HardwareFrameCorrectnessWithRotationTester(kExpectedDest,
                                             display::WireCoordinateTransformation::kRotateCcw270);
}

// WithLeftRightFlipTest
//   No rotation: destination stays 10×20.  A left-right (horizontal) mirror is a
//   reflection across the Y axis (`kReflectY`); the flip rides `ImageFlip`.
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithLeftRightFlipTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 10u, .height = 20u};
  HardwareFrameCorrectnessWithRotationTester(kExpectedDest,
                                             display::WireCoordinateTransformation::kReflectY);
}

// WithUpDownFlipTest
//   No rotation: destination stays 10×20.  An up-down (vertical) mirror reflects
//   across the X axis (`kReflectX`); the flip rides `ImageFlip`.
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithUpDownFlipTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 10u, .height = 20u};
  HardwareFrameCorrectnessWithRotationTester(kExpectedDest,
                                             display::WireCoordinateTransformation::kReflectX);
}

// WithLeftRightFlip90DegreeRotationTest
//   Left-right flip combined with 90° CCW rotation; destination 10×20 -> 20×10.
//   Display transform `ROTATE_CCW_90_REFLECT_X`: "`ROTATE_CCW_90`, followed by
//   `REFLECT_X`" (`coordinator.fidl` / `fuchsia.hardware.display.types.CoordinateTransformation` :
//   the combined enums rotate first, then reflect).  Note the reflection is
//   `REFLECT_X` here, whereas a left-right flip *without* rotation is `REFLECT_Y`
//   (`kReflectY`): the display reflects in the post-rotation frame.
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithLeftRightFlip90DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 20u, .height = 10u};
  HardwareFrameCorrectnessWithRotationTester(
      kExpectedDest, display::WireCoordinateTransformation::kRotateCcw90ReflectX);
}

// WithUpDownFlip90DegreeRotationTest
//   Up-down flip combined with 90° CCW rotation; destination 10×20 -> 20×10.
//   Display transform `ROTATE_CCW_90_REFLECT_Y`: "`ROTATE_CCW_90`, followed by
//   `REFLECT_Y`" (same rotate-then-reflect order, `coordinator.fidl`).
TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithUpDownFlip90DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 20u, .height = 10u};
  HardwareFrameCorrectnessWithRotationTester(
      kExpectedDest, display::WireCoordinateTransformation::kRotateCcw90ReflectY);
}

TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithLeftRightFlip180DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 10u, .height = 20u};
  HardwareFrameCorrectnessWithRotationTester(kExpectedDest,
                                             display::WireCoordinateTransformation::kReflectX);
}

TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithUpDownFlip180DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 10u, .height = 20u};
  HardwareFrameCorrectnessWithRotationTester(kExpectedDest,
                                             display::WireCoordinateTransformation::kReflectY);
}

TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithLeftRightFlip270DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 20u, .height = 10u};
  HardwareFrameCorrectnessWithRotationTester(
      kExpectedDest, display::WireCoordinateTransformation::kRotateCcw90ReflectY);
}

TEST_F(DisplayCompositorTest, HardwareFrameCorrectnessWithUpDownFlip270DegreeRotationTest) {
  const fuchsia_math::wire::RectU kExpectedDest = {.x = 0u, .y = 0u, .width = 20u, .height = 10u};
  HardwareFrameCorrectnessWithRotationTester(
      kExpectedDest, display::WireCoordinateTransformation::kRotateCcw90ReflectX);
}

TEST_F(DisplayCompositorTest, SetDisplayLayers_WithNoImages_UsesEmptySceneLayer) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(testing::AnyNumber());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillRepeatedly(
          testing::Invoke([&](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));

  // Setup the `EXPECT_CALL`s for gmock.
  // We expect 1 layer for empty scene, and 2 layers for the pool (configured in `SetUp`).
  uint64_t layer_id_value = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(3)
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, layer_id_value++);
            completer.Reply(fit::ok());
          }));

  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());

  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);
  display_compositor_->AddDisplay(&display, display_info, /*num_vmos*/ 0,
                                  /*out_buffer_collection*/ nullptr);

  // We expect `SetDisplayLayers` to be called with the FIRST layer created (empty scene layer).
  std::vector<display::WireLayerId> expected_layers = {{.value = 1}};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
                         MatchRequestField(SetDisplayLayers, layer_ids,
                                           testing::ElementsAreArray(expected_layers))),
          _))
      .Times(1)
      .WillOnce(Return());

  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  // `RenderFrame` with empty render data list for the display.
  // This triggers `SetRenderDataOnDisplay()` with 0 images.
  RenderData render_data = {.display_id = kDisplayId, .layers = {}};
  std::span<const RenderData> render_data_list(&render_data, 1);
  display_compositor_->RenderFrame(1, zx::time_monotonic(1), render_data_list, {}, {}, {},
                                   [](const scheduling::Timestamps&) {});

  // Cleanup: All layers should be destroyed.
  for (uint64_t i = 1; i < layer_id_value; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
}

// If showing the empty scene fails `CheckConfig()`, the proxy discards the empty-scene layer's
// draft color config.  The compositor sets the config again each time it shows the empty scene, so
// the next attempt has the same config, which the proxy's cache already knows fails.  Without that,
// the next attempt would check, and could commit, a config whose empty-scene layer was never
// configured.
TEST_F(DisplayCompositorTest, EmptySceneColorConfigIsSetEachTimeItIsShown) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  uint64_t layer_id_value = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, layer_id_value++);
            completer.Reply(fit::ok());
          }));
  display_compositor_->AddDisplay(&display, display_info, /*num_vmos*/ 0,
                                  /*out_buffer_collection*/ nullptr);

  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(testing::AnyNumber());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kUnsupportedConfig);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(0);
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(testing::AnyNumber());

  RenderData render_data = {.display_id = kDisplayId, .layers = {}};
  EXPECT_FALSE(TryDirectToDisplay(std::span<const RenderData>(&render_data, 1)));
  EXPECT_FALSE(TryDirectToDisplay(std::span<const RenderData>(&render_data, 1)));

  // Cleanup: All layers should be destroyed.
  for (uint64_t i = 1; i < layer_id_value; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
}

TEST_F(DisplayCompositorTest, TryDirectToDisplayExceedsHardwareLayerLimitFallbackToGpu) {
  static constexpr display::DisplayId kDisplayId(1);
  static constexpr glm::uvec2 resolution(1024, 768);
  static constexpr uint32_t kMaxDisplayLayersCount = 1;
  const DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};

  // Note: Scenic creates `display->max_layer_count()` layers for the pool PLUS
  // one additional layer for the empty scene. Total = `kMaxDisplayLayersCount + 1`.
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(
          testing::Invoke([&](auto, MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));

  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);
  display_compositor_->AddDisplay(&display, display_info, /* num_vmos= */ 0,
                                  /* out_buffer_collection= */ nullptr);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = resolution.x,
      .height = resolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  auto stub1 = StubClientImage::MakeDisplayReady();
  auto stub2 = StubClientImage::MakeDisplayReady();

  ResolvedLayer layer1 = MakeImageLayer(stub1.image.get());
  ResolvedLayer layer2 = MakeImageLayer(stub2.image.get());
  std::array layers = {layer1, layer2};
  RenderData render_data = {.display_id = kDisplayId, .layers = layers};
  std::span<const RenderData> render_data_list(&render_data, 1);

  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _)).Times(1).WillOnce(Return());
  // `SetDisplayLayers()` runs only once (for the GPU render target), never for direct-to-display.
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  ASSERT_EQ(render_data_list[0].layers.size(), 2u);
  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1), render_data_list, {}, {}, {},
                                             [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_fallback_too_many_layers"), 1u);

  ClearSyntheticRenderTargets(kDisplayId);

  // Cleanup: All layers (`kMaxDisplayLayersCount` + 1 empty scene layer) should be destroyed.
  for (uint64_t i = 1; i <= kMaxDisplayLayersCount + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

struct SolidColorAlphaByteParam {
  BlendMode blend_mode;
  uint8_t expected_alpha;
};

class DisplayCompositorSolidColorAlphaTest
    : public DisplayCompositorTest,
      public testing::WithParamInterface<SolidColorAlphaByteParam> {};

// A `kReplace` fill is sent opaque, even if its color is translucent: the GPU path draws a
// `kReplace` layer opaque, and the fill must not change when Scenic switches between the paths. A
// premultiplied-alpha fill keeps its alpha, so the Coordinator blends it.
TEST_P(DisplayCompositorSolidColorAlphaTest, SolidColorAlphaByteFollowsBlendMode) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  uint64_t layer_id_value = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, layer_id_value++);
            completer.Reply(fit::ok());
          }));

  display_compositor_->AddDisplay(&display, display_info, /*num_vmos*/ 0,
                                  /*out_buffer_collection*/ nullptr);

  // A premultiplied half-opaque orange, at layer opacity 1, in the blend mode under test. Red and
  // blue differ, so the expected bytes and format also check the channel order.
  ResolvedLayer layer = {
      .geometry = SrcToDest(types::RectangleF({.x = 0,
                                               .y = 0,
                                               .width = static_cast<float>(resolution.x),
                                               .height = static_cast<float>(resolution.y)})),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = GetParam().blend_mode,
      .content = ResolvedLayer::SolidColorContent{.color = {0.5f, 0.25f, 0.f, 0.5f}},
  };
  RenderData render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&layer, 1),
  };

  // Only the displayed solid-color layer's config is sent.  The empty-scene layer, whose color
  // config `AddDisplay()` set to black, is not displayed, so the proxy does not send that config.
  std::vector<std::array<uint8_t, 4>> sent_color_bytes;
  std::vector<fuchsia_images2::wire::PixelFormat> sent_color_formats;
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&](fidl::WireServer<
                  fuchsia_hardware_display::Coordinator>::SetLayerColorConfigRequestView request,
              MockDisplayCoordinator::SetLayerColorConfigCompleter::Sync& completer) {
            const fidl::Array<uint8_t, 8>& bytes = request->color.bytes;
            sent_color_bytes.push_back({bytes[0], bytes[1], bytes[2], bytes[3]});
            sent_color_formats.push_back(request->color.format);
          }));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(0);
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(0);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  bool result = TryDirectToDisplay(std::span<const RenderData>(&render_data, 1));
  EXPECT_TRUE(result);

  EXPECT_THAT(sent_color_formats,
              testing::ElementsAre(fuchsia_images2::wire::PixelFormat::kB8G8R8A8));
  EXPECT_THAT(sent_color_bytes,
              testing::ElementsAre(testing::ElementsAre(uint8_t{0}, uint8_t{63}, uint8_t{127},
                                                        GetParam().expected_alpha)));

  // Cleanup: All layers should be destroyed.
  for (uint64_t i = 1; i <= kMaxDisplayLayersCount + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

INSTANTIATE_TEST_SUITE_P(
    BlendModes, DisplayCompositorSolidColorAlphaTest,
    testing::Values(SolidColorAlphaByteParam{.blend_mode = BlendMode::kReplace(),
                                             .expected_alpha = 255},
                    SolidColorAlphaByteParam{.blend_mode = BlendMode::kPremultipliedAlpha(),
                                             .expected_alpha = 127}));

TEST_F(DisplayCompositorTest, ImageContentTakesImageLayerPath) {
  const uint64_t kGlobalBufferCollectionId = allocation::GenerateUniqueBufferCollectionId();
  const display::WireBufferCollectionId kDisplayBufferCollectionId =
      display::ToDisplayFidlBufferCollectionId(kGlobalBufferCollectionId);

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  uint64_t layer_id_value = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, layer_id_value++);
            completer.Reply(fit::ok());
          }));

  display_compositor_->AddDisplay(&display, display_info, /*num_vmos*/ 0,
                                  /*out_buffer_collection*/ nullptr);

  ImportClientCollectionForTest(kGlobalBufferCollectionId, /*display_capable=*/true,
                                /*buffer_count=*/1);

  ImageMetadata image_metadata = ImageMetadata{
      .collection_id = kGlobalBufferCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };

  auto imported_image = ImportClientImageForTest(image_metadata);
  const display::WireImageId fidl_image_id = image_metadata.identifier.ToFidl();
  EXPECT_CALL(*renderer_, CreateGpuImage(image_metadata, _, _)).Times(0);
  ExpectDisplayImportAndRelease(kDisplayBufferCollectionId, /*buffer_index=*/0, fidl_image_id);

  ResolvedLayer layer = {
      .geometry = SrcToDest(types::RectangleF({.x = 0, .y = 0, .width = 128.f, .height = 256.f}),
                            types::RectangleF({.x = 0, .y = 0, .width = 128.f, .height = 256.f}),
                            types::RotateFlip::kIdentity()),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::ImageContent{
          .image_id = image_metadata.identifier,
          .width = image_metadata.width,
          .height = image_metadata.height,
          .image = imported_image.get(),
      },
  };
  RenderData render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&layer, 1),
  };

  // The empty-scene layer is not displayed, so the proxy does not send its color config.
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(0);
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  bool result = TryDirectToDisplay(std::span<const RenderData>(&render_data, 1));
  EXPECT_TRUE(result);

  // Cleanup: All layers should be destroyed.
  for (uint64_t i = 1; i <= kMaxDisplayLayersCount + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, GoingDarkFlushesPendingConfigsAndStagesBlack) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  AddDisplayWithExpectations(&display, display_info);

  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(2)
      .WillRepeatedly(
          testing::Invoke([&](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(3).WillRepeatedly(Return());

  std::vector<display::WireLayerId> expected_layers = {kEmptySceneLayer};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
                         MatchRequestField(SetDisplayLayers, layer_ids,
                                           testing::ElementsAreArray(expected_layers))),
          _))
      .Times(1)
      .WillOnce(Return());

  bool frame_1_callback_fired = false;
  bool frame_2_callback_fired = false;
  zx::event release_fence = utils::CreateEvent();
  zx::event release_fence_copy;
  ASSERT_EQ(release_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &release_fence_copy), ZX_OK);

  std::vector<zx::event> frame_2_release_fences;
  frame_2_release_fences.push_back(std::move(release_fence));

  display_compositor_->RenderFrame(
      1, zx::time_monotonic(1), std::span<const RenderData>(), {}, {}, {},
      [&frame_1_callback_fired](const scheduling::Timestamps&) { frame_1_callback_fired = true; });

  display_compositor_->RenderFrame(
      2, zx::time_monotonic(2), std::span<const RenderData>(), std::move(frame_2_release_fences),
      {}, {},
      [&frame_2_callback_fired](const scheduling::Timestamps&) { frame_2_callback_fired = true; });

  EXPECT_EQ(GetPendingApplyConfigs().size(), 2u);

  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId));

  EXPECT_TRUE(utils::IsEventSignalled(release_fence_copy, ZX_EVENT_SIGNALED));
  EXPECT_TRUE(frame_1_callback_fired);
  EXPECT_TRUE(frame_2_callback_fired);
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, LateVsyncAfterGoingDarkIsIgnored) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  AddDisplayWithExpectations(&display, display_info);

  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(2)
      .WillRepeatedly(
          testing::Invoke([&](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(3).WillRepeatedly(Return());

  std::vector<display::WireLayerId> expected_layers = {kEmptySceneLayer};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
                         MatchRequestField(SetDisplayLayers, layer_ids,
                                           testing::ElementsAreArray(expected_layers))),
          _))
      .Times(1)
      .WillOnce(Return());

  bool frame_1_callback_fired = false;
  bool frame_2_callback_fired = false;
  zx::event release_fence = utils::CreateEvent();
  zx::event release_fence_copy;
  ASSERT_EQ(release_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &release_fence_copy), ZX_OK);

  std::vector<zx::event> frame_2_release_fences;
  frame_2_release_fences.push_back(std::move(release_fence));

  display_compositor_->RenderFrame(
      1, zx::time_monotonic(1), std::span<const RenderData>(), {}, {}, {},
      [&frame_1_callback_fired](const scheduling::Timestamps&) { frame_1_callback_fired = true; });

  display_compositor_->RenderFrame(
      2, zx::time_monotonic(2), std::span<const RenderData>(), std::move(frame_2_release_fences),
      {}, {},
      [&frame_2_callback_fired](const scheduling::Timestamps&) { frame_2_callback_fired = true; });

  EXPECT_EQ(GetPendingApplyConfigs().size(), 2u);

  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId));

  EXPECT_TRUE(utils::IsEventSignalled(release_fence_copy, ZX_EVENT_SIGNALED));
  EXPECT_TRUE(frame_1_callback_fired);
  EXPECT_TRUE(frame_2_callback_fired);
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  static constexpr display::WireConfigStamp kConfigStamp1(1);
  SendOnVsyncEvent(kConfigStamp1);
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  static constexpr display::WireConfigStamp kConfigStamp3(3);
  SendOnVsyncEvent(kConfigStamp3);
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, SetDisplayPowerModeWithoutDisplayIsNotFound) {
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                display::DisplayId(1), fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_ERR_NOT_FOUND);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(display::DisplayId(1)));

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, SetDisplayPowerModeReportsCoordinatorError) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  AddDisplayWithExpectations(&display, display_info);

  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_ERR_NOT_SUPPORTED);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_ERR_NOT_SUPPORTED);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId));
  EXPECT_TRUE(GetPendingApplyConfigs().empty());

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, SetDisplayPowerModeMapsCoordinatorErrors) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  AddDisplayWithExpectations(&display, display_info);

  // The coordinator lost the display before this compositor heard about it.
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_ERR_NOT_FOUND);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_ERR_NOT_FOUND);

  // An error the coordinator does not document.
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_ERR_BAD_STATE);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_ERR_INTERNAL);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId));

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, DozeModesKeepDisplayingContent) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  AddDisplayWithExpectations(&display, display_info);

  // 1. `kDoze`
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kDoze, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kDoze),
            ZX_OK);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId));
  EXPECT_TRUE(GetPendingApplyConfigs().empty());

  // 2. `kOff`
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  std::vector<display::WireLayerId> expected_layers = {kEmptySceneLayer};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
                         MatchRequestField(SetDisplayLayers, layer_ids,
                                           testing::ElementsAreArray(expected_layers))),
          _))
      .Times(1)
      .WillOnce(Return());

  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  // 3. `kDozeSuspend`
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kDozeSuspend, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kDozeSuspend),
            ZX_OK);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, SetDisplayPowerModeForwardsToCoordinator) {
  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  DisplayInfo display_info = {resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, resolution.x, resolution.y,
                           kMaxDisplayLayersCount);

  AddDisplayWithExpectations(&display, display_info);

  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kDoze, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kDoze),
            ZX_OK);
  EXPECT_TRUE(GetPendingApplyConfigs().empty());

  ExpectDisplayCleanup();
}

// The first view tree is always generated; after that, with no session requesting a
// recomputation and no link change, `GenerateViewTreeSnapshot()` answers "no diff".
TEST_F(DisplayCompositorTest, ViewTreeSnapshotIsNoDiffWhenNothingChanged) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  auto first = engine.GenerateViewTreeSnapshot(flatland::TransformHandle(1, 1));
  EXPECT_TRUE(std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(first));

  auto second = engine.GenerateViewTreeSnapshot(flatland::TransformHandle(1, 1));
  EXPECT_TRUE(std::holds_alternative<view_tree::SubtreeSnapshotNoDiff>(second));

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, RenderScheduledFrameWithoutDisplayLeavesViewTreeEmpty) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  bool callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/1, /*presentation_time=*/zx::time(1000), /*display=*/nullptr,
      [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(callback_called);

  auto snapshot_variant = engine.GenerateViewTreeSnapshot(flatland::TransformHandle(1, 1));
  EXPECT_TRUE(
      std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant));
  auto& snapshot = std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant);
  ASSERT_NE(snapshot, nullptr);
  EXPECT_EQ(snapshot->root, ZX_KOID_INVALID);
  EXPECT_TRUE(snapshot->view_tree.empty());

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest,
       RenderScheduledFrameWhenDisplayIsDarkSkipsRenderAndPreservesViewTree) {
  auto stub_image = StubClientImage::MakeDisplayReady({
      .collection_id = 1,
      .identifier = allocation::GlobalImageId(1),
      .vmo_index = 0,
      .width = 100,
      .height = 100,
  });
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  // Set up mock coordinator expectations for AddDisplay().
  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  // Create an UberStruct with a ViewRef and a layer with image content.
  auto uber_struct = std::make_unique<flatland::UberStruct>();
  zx::eventpair endpoint1, endpoint2;
  ASSERT_EQ(zx::eventpair::create(0, &endpoint1, &endpoint2), ZX_OK);
  auto view_ref = std::make_shared<const flatland::ViewRef>(std::move(endpoint1));
  const zx_koid_t expected_koid = view_ref->koid();
  uber_struct->view_ref = view_ref;
  uber_struct->local_topology = {{flatland_display->root_transform(), 0}};

  flatland::LayerHandle layer_handle(session_id, 1);
  uber_struct->layer_stacks[flatland_display->root_transform()] =
      std::pmr::vector<flatland::LayerHandle>({layer_handle}, uber_struct->resource());
  flatland::UberStructLayer layer;
  layer.common.display_rect = types::Rectangle::From(types::Point2({.x = 0, .y = 0}),
                                                     types::Extent2({.width = 100, .height = 100}));
  layer.content = flatland::UberStructLayer::ImageModeProperties{
      .sample_rect = types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                             types::Extent2F({.width = 100.f, .height = 100.f})),
      .image_id = allocation::GlobalImageId(1),
      .image_width = 100,
      .image_height = 100,
      .image = stub_image.image,
  };
  uber_struct->layers[layer_handle] = layer;

  uber_struct_queue->Push(/*present_id=*/1, std::move(uber_struct), /*recompute_view_tree=*/true);
  uber_struct_system->ForceUpdateAllSessions();

  // Transition display to dark mode (kOff).
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  std::vector<display::WireLayerId> expected_layers = {kEmptySceneLayer};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
                         MatchRequestField(SetDisplayLayers, layer_ids,
                                           testing::ElementsAreArray(expected_layers))),
          _))
      .Times(1)
      .WillOnce(Return());

  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId));

  // RenderScheduledFrame() while display is dark.
  // This must NOT invoke RenderFrame() on DisplayCompositor (no unexpected mock calls),
  // but must invoke the frame presented callback and preserve the populated ViewTree.
  bool callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/1, /*presentation_time=*/zx::time(1000), flatland_display.get(),
      [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(callback_called);

  // Verify that the ViewTree snapshot was generated with the expected view.
  auto snapshot_variant = engine.GenerateViewTreeSnapshot(flatland_display->root_transform());
  EXPECT_TRUE(
      std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant));
  auto& snapshot = std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant);
  ASSERT_NE(snapshot, nullptr);
  EXPECT_EQ(snapshot->root, expected_koid);
  EXPECT_TRUE(snapshot->view_tree.contains(expected_koid));

  flatland_display.reset();
  RunLoopUntilIdle();

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderAfterSkippedDarkFrame) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  const auto flush_coordinator_loop = [this]() {
    libsync::Completion completion;
    async::PostTask(display_coordinator_loop_.dispatcher(),
                    [&completion]() { completion.Signal(); });
    completion.Wait();
  };

  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  // Register one-way coordinator expectations upfront so background FIDL dispatch on
  // `display_coordinator_loop_` cannot race mid-test `EXPECT_CALL` registration:
  //   - `SetDisplayLayers`: frames 1 and 3 set the direct-scanout layer; power-off sets
  //     `kEmptySceneLayer`.
  //   - `CheckConfig`: frame 1 and power-off check configs; frame 3 hits the config cache.
  //   - `CommitConfig`: frame 1, power-off, and frame 3 each commit once.
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(2).WillRepeatedly(Return());
  const std::vector<display::WireLayerId> expected_empty_layers = {kEmptySceneLayer};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId.ToFidl())),
                         MatchRequestField(SetDisplayLayers, layer_ids,
                                           testing::ElementsAreArray(expected_empty_layers))),
          _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(2)
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(3).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  auto uber_struct = std::make_unique<flatland::UberStruct>();
  uber_struct->local_topology = {{flatland_display->root_transform(), 0}};
  flatland::LayerHandle layer_handle(session_id, 1);
  uber_struct->layer_stacks[flatland_display->root_transform()] =
      std::pmr::vector<flatland::LayerHandle>({layer_handle}, uber_struct->resource());
  flatland::UberStructLayer layer;
  layer.common.display_rect = types::Rectangle::From(types::Point2({.x = 0, .y = 0}),
                                                     types::Extent2({.width = 100, .height = 100}));
  layer.content = flatland::UberStructLayer::SolidColorModeProperties{
      .color = {1.f, 0.f, 0.f, 1.f},
  };
  uber_struct->layers[layer_handle] = layer;
  uber_struct_queue->Push(/*present_id=*/1, std::move(uber_struct), /*recompute_view_tree=*/true);
  uber_struct_system->ForceUpdateAllSessions();

  // Frame 1: direct scanout on an active display (config stamp 1).
  bool frame_1_callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/1, /*presentation_time=*/zx::time(1000), flatland_display.get(),
      [&frame_1_callback_called](const scheduling::Timestamps&) {
        frame_1_callback_called = true;
      });
  EXPECT_FALSE(frame_1_callback_called);

  // Power display off: commits the empty-scene config (config stamp 2) and flushes frame 1.
  flush_coordinator_loop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId));
  EXPECT_TRUE(frame_1_callback_called);

  // Frame 2 while dark: skips rendering, forwards fences/callback through `DisplayCompositor`, and
  // signals both immediately because nothing of the client's is on screen.
  auto frame_2_fences = utils::CreateEventArray(1);
  flatland_presenter->ScheduleUpdateForSession(zx::time(0), {session_id, 2}, /*unsquashable=*/false,
                                               utils::CopyZxHandleVector(frame_2_fences), {}, {},
                                               /*schedule_asap=*/false);
  RunLoopUntilIdle();
  flatland_presenter->AccumulateFences({{session_id, 2}});

  bool frame_2_callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/2, /*presentation_time=*/zx::time(2000), flatland_display.get(),
      [&frame_2_callback_called](const scheduling::Timestamps&) {
        frame_2_callback_called = true;
      });
  RunLoopUntilIdle();
  EXPECT_TRUE(frame_2_callback_called);
  EXPECT_TRUE(utils::IsEventSignalled(frame_2_fences[0], ZX_EVENT_SIGNALED));

  // Power display back on.
  flush_coordinator_loop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOn, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOn),
            ZX_OK);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId));

  // Frame 3 after power-on (config stamp 3): must succeed cleanly after the skipped dark frame,
  // signaling its release fence immediately and invoking its callback on `OnConfigLatched`.
  auto frame_3_fences = utils::CreateEventArray(1);
  flatland_presenter->ScheduleUpdateForSession(zx::time(0), {session_id, 3}, /*unsquashable=*/false,
                                               utils::CopyZxHandleVector(frame_3_fences), {}, {},
                                               /*schedule_asap=*/false);
  RunLoopUntilIdle();
  flatland_presenter->AccumulateFences({{session_id, 3}});

  bool frame_3_callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/3, /*presentation_time=*/zx::time(3000), flatland_display.get(),
      [&frame_3_callback_called](const scheduling::Timestamps&) {
        frame_3_callback_called = true;
      });
  EXPECT_TRUE(utils::IsEventSignalled(frame_3_fences[0], ZX_EVENT_SIGNALED));
  EXPECT_FALSE(frame_3_callback_called);

  SendOnVsyncEvent(display::WireConfigStamp(3));
  EXPECT_TRUE(frame_3_callback_called);

  flatland_display.reset();
  RunLoopUntilIdle();
  flush_coordinator_loop();

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderScheduledFrameWithoutDisplayClearsViewTree) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  // Set up mock coordinator expectations for AddDisplay().
  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  // Create an UberStruct with a ViewRef. It has no image layer, so the first frame prepares the
  // scene state and then skips instead of submitting a frame to the DisplayCompositor.
  auto uber_struct = std::make_unique<flatland::UberStruct>();
  zx::eventpair endpoint1, endpoint2;
  ASSERT_EQ(zx::eventpair::create(0, &endpoint1, &endpoint2), ZX_OK);
  auto view_ref = std::make_shared<const flatland::ViewRef>(std::move(endpoint1));
  const zx_koid_t expected_koid = view_ref->koid();
  uber_struct->view_ref = view_ref;
  uber_struct->local_topology = {{flatland_display->root_transform(), 0}};

  uber_struct_queue->Push(/*present_id=*/1, std::move(uber_struct), /*recompute_view_tree=*/true);
  uber_struct_system->ForceUpdateAllSessions();

  // A frame with the FlatlandDisplay populates the scene state; a following frame without one
  // must clear it.
  bool first_callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/1, /*presentation_time=*/zx::time(1000), flatland_display.get(),
      [&first_callback_called](const scheduling::Timestamps&) { first_callback_called = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(first_callback_called);

  // Generate the ViewTree snapshot for Frame 1, consuming `MustRecomputeViewTree()`.
  auto first_snapshot_variant = engine.GenerateViewTreeSnapshot(flatland_display->root_transform());
  ASSERT_TRUE(
      std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(first_snapshot_variant));
  const auto& first_snapshot =
      std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(first_snapshot_variant);
  ASSERT_NE(first_snapshot, nullptr);
  EXPECT_EQ(first_snapshot->root, expected_koid);
  EXPECT_TRUE(first_snapshot->view_tree.contains(expected_koid));

  bool second_callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/2, /*presentation_time=*/zx::time(2000), /*display=*/nullptr,
      [&second_callback_called](const scheduling::Timestamps&) { second_callback_called = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(second_callback_called);

  // Frame 1 consumed `MustRecomputeViewTree()`, but `SceneState::Clear()` reset
  // `link_topology_generation` to 0, so the generator produces a snapshot of the cleared scene
  // state rather than `SubtreeSnapshotNoDiff`.
  auto snapshot_variant = engine.GenerateViewTreeSnapshot(flatland_display->root_transform());
  EXPECT_TRUE(
      std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant));
  auto& snapshot = std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant);
  ASSERT_NE(snapshot, nullptr);
  EXPECT_EQ(snapshot->root, ZX_KOID_INVALID);
  EXPECT_TRUE(snapshot->view_tree.empty());

  flatland_display.reset();
  RunLoopUntilIdle();

  ExpectDisplayCleanup();
}

// `RenderScheduledFrame()` rebuilds the `SceneState` on the first frame, on a frame whose
// session requested it, and on a frame where a link changed, and reuses it on a frame where
// none of those happened. The scene has topology but no layers, so every frame prepares the
// `SceneState` and then skips rendering.
TEST_F(DisplayCompositorTest, LayerOnlyFrameReusesSceneState) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  // Set up mock coordinator expectations for AddDisplay().
  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  const flatland::TransformHandle root = flatland_display->root_transform();
  const flatland::TransformHandle child(root.GetInstanceId(), root.GetTransformId() + 1);

  // Frame 1: the session requests a rebuild, and the cache describes no frame yet.
  {
    auto uber_struct = std::make_unique<flatland::UberStruct>();
    uber_struct->local_topology = {{root, 0}};
    uber_struct_queue->Push(/*present_id=*/1, std::move(uber_struct),
                            /*recompute_view_tree=*/false, /*recompute_scene_state=*/true);
    uber_struct_system->ForceUpdateAllSessions();

    bool callback_called = false;
    engine.RenderScheduledFrame(
        /*frame_number=*/1, /*presentation_time=*/zx::time(1000), flatland_display.get(),
        [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_called);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 1u);
    EXPECT_FALSE(engine.scene_state_for_test().cleared);
  }

  // Frame 2: the same topology without a rebuild request reuses the cached state; the reuse arm
  // still swaps in the new snapshot.
  {
    auto uber_struct = std::make_unique<flatland::UberStruct>();
    uber_struct->local_topology = {{root, 0}};
    const flatland::UberStruct* const frame2_uber_struct = uber_struct.get();
    uber_struct_queue->Push(/*present_id=*/2, std::move(uber_struct),
                            /*recompute_view_tree=*/false, /*recompute_scene_state=*/false);
    uber_struct_system->ForceUpdateAllSessions();

    bool callback_called = false;
    engine.RenderScheduledFrame(
        /*frame_number=*/2, /*presentation_time=*/zx::time(2000), flatland_display.get(),
        [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_called);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 1u);
    const auto& snapshot_map = engine.scene_state_for_test().snapshot.map;
    ASSERT_TRUE(snapshot_map.contains(session_id));
    EXPECT_EQ(snapshot_map.at(session_id).get(), frame2_uber_struct);
  }

  // Frame 3: a transform-graph change with a rebuild request rebuilds the cached state.
  {
    auto uber_struct = std::make_unique<flatland::UberStruct>();
    uber_struct->local_topology = {{root, 1}, {child, 0}};
    uber_struct->local_matrices[child] = glm::translate(glm::mat3(1.f), {10.f, 20.f});
    uber_struct_queue->Push(/*present_id=*/3, std::move(uber_struct),
                            /*recompute_view_tree=*/false, /*recompute_scene_state=*/true);
    uber_struct_system->ForceUpdateAllSessions();

    bool callback_called = false;
    engine.RenderScheduledFrame(
        /*frame_number=*/3, /*presentation_time=*/zx::time(3000), flatland_display.get(),
        [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_called);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 2u);
  }

  // Frame 4: a link resolves in `link_system` without a session publishing a rebuild request
  // (`MustRecomputeSceneState()` is false); `links_changed` triggers a rebuild.
  {
    auto dispatcher_holder = std::make_shared<utils::UnownedDispatcherHolder>(dispatcher());
    zx::channel endpoint1, endpoint2;
    ASSERT_EQ(zx::channel::create(0, &endpoint1, &endpoint2), ZX_OK);
    fuchsia_ui_views::ViewCreationToken child_token({.value = std::move(endpoint1)});
    fuchsia_ui_views::ViewportCreationToken parent_token({.value = std::move(endpoint2)});

    auto [parent_client_end, parent_server_end] =
        fidl::Endpoints<fuchsia_ui_composition::ParentViewportWatcher>::Create();
    fidl::Client<fuchsia_ui_composition::ParentViewportWatcher> parent_viewport_watcher(
        std::move(parent_client_end), dispatcher());
    const flatland::TransformHandle child_transform(uber_struct_system->GetNextInstanceId(), 1);
    auto link_to_parent = link_system->CreateLinkToParent(
        dispatcher_holder, std::move(child_token), /*view_identity=*/std::nullopt,
        std::move(parent_server_end), child_transform,
        [](const std::string& error_log) { GTEST_FAIL() << error_log; });

    auto [child_client_end, child_server_end] =
        fidl::Endpoints<fuchsia_ui_composition::ChildViewWatcher>::Create();
    fidl::Client<fuchsia_ui_composition::ChildViewWatcher> child_view_watcher(
        std::move(child_client_end), dispatcher());
    fuchsia_ui_composition::ViewportProperties properties;
    properties.logical_size(fuchsia_math::SizeU{{.width = 1, .height = 2}});
    properties.inset(fuchsia_math::Inset{{.top = 0, .right = 0, .bottom = 0, .left = 0}});
    const flatland::TransformHandle parent_transform(uber_struct_system->GetNextInstanceId(), 2);
    auto link_to_child = link_system->CreateLinkToChild(
        dispatcher_holder, std::move(parent_token), std::move(properties),
        std::move(child_server_end), parent_transform,
        [](const std::string& error_log) { GTEST_FAIL() << error_log; });

    EXPECT_FALSE(uber_struct_system->MustRecomputeSceneState());

    bool callback_called = false;
    engine.RenderScheduledFrame(
        /*frame_number=*/4, /*presentation_time=*/zx::time(4000), flatland_display.get(),
        [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_called);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 3u);
  }

  flatland_display.reset();
  RunLoopUntilIdle();

  ExpectDisplayCleanup();
}

// A link change that lands after `RenderScheduledFrame()` but before `GenerateViewTreeSnapshot()`
// still reaches the view tree on the next frame.
TEST_F(DisplayCompositorTest, ViewTreeRegeneratesForLinkChangeAfterRender) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  // Set up mock coordinator expectations for AddDisplay().
  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  const flatland::TransformHandle root = flatland_display->root_transform();

  // Render frame 1 and generate a view tree (full snapshot).
  auto uber_struct = std::make_unique<flatland::UberStruct>();
  uber_struct->local_topology = {{root, 0}};
  uber_struct_queue->Push(/*present_id=*/1, std::move(uber_struct),
                          /*recompute_view_tree=*/false, /*recompute_scene_state=*/true);
  uber_struct_system->ForceUpdateAllSessions();

  bool callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/1, /*presentation_time=*/zx::time(1000), flatland_display.get(),
      [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(callback_called);

  auto first_snapshot = engine.GenerateViewTreeSnapshot(root);
  EXPECT_TRUE(std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(first_snapshot));

  // Resolve a link through the engine's LinkSystem synchronously.
  auto dispatcher_holder = std::make_shared<utils::UnownedDispatcherHolder>(dispatcher());
  zx::channel endpoint1, endpoint2;
  ASSERT_EQ(zx::channel::create(0, &endpoint1, &endpoint2), ZX_OK);
  fuchsia_ui_views::ViewCreationToken child_token({.value = std::move(endpoint1)});
  fuchsia_ui_views::ViewportCreationToken parent_token({.value = std::move(endpoint2)});

  auto [parent_client_end, parent_server_end] =
      fidl::Endpoints<fuchsia_ui_composition::ParentViewportWatcher>::Create();
  fidl::Client<fuchsia_ui_composition::ParentViewportWatcher> parent_viewport_watcher(
      std::move(parent_client_end), dispatcher());
  const flatland::TransformHandle child_transform(uber_struct_system->GetNextInstanceId(), 1);
  auto link_to_parent = link_system->CreateLinkToParent(
      dispatcher_holder, std::move(child_token), /*view_identity=*/std::nullopt,
      std::move(parent_server_end), child_transform,
      [](const std::string& error_log) { GTEST_FAIL() << error_log; });

  auto [child_client_end, child_server_end] =
      fidl::Endpoints<fuchsia_ui_composition::ChildViewWatcher>::Create();
  fidl::Client<fuchsia_ui_composition::ChildViewWatcher> child_view_watcher(
      std::move(child_client_end), dispatcher());
  fuchsia_ui_composition::ViewportProperties properties;
  properties.logical_size(fuchsia_math::SizeU{{.width = 1, .height = 2}});
  properties.inset(fuchsia_math::Inset{{.top = 0, .right = 0, .bottom = 0, .left = 0}});
  const flatland::TransformHandle parent_transform(uber_struct_system->GetNextInstanceId(), 2);
  auto link_to_child = link_system->CreateLinkToChild(
      dispatcher_holder, std::move(parent_token), std::move(properties),
      std::move(child_server_end), parent_transform,
      [](const std::string& error_log) { GTEST_FAIL() << error_log; });

  // Generate a view tree: expected "no diff", since scene_state_ has not changed.
  auto intermediate_snapshot = engine.GenerateViewTreeSnapshot(root);
  EXPECT_TRUE(std::holds_alternative<view_tree::SubtreeSnapshotNoDiff>(intermediate_snapshot));

  // Render frame 2 and generate a view tree (expected: full snapshot).
  callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/2, /*presentation_time=*/zx::time(2000), flatland_display.get(),
      [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(callback_called);

  auto second_snapshot = engine.GenerateViewTreeSnapshot(root);
  EXPECT_TRUE(std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(second_snapshot));

  flatland_display.reset();
  RunLoopUntilIdle();

  ExpectDisplayCleanup();
}

// Verifies that `Engine` regenerates the `ViewTree` while reusing `SceneState` when a leaf
// session publishes `recompute_view_tree = true` and `recompute_scene_state = false` (hit-region
// or debug-name updates), returns no-diff when both are false, and rebuilds both when a transform
// moves.
TEST_F(DisplayCompositorTest, LeafSessionHitRegionAndTransformUpdatesRegenerateViewTree) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  // Set up mock coordinator expectations for AddDisplay().
  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  const flatland::TransformHandle root = flatland_display->root_transform();
  const flatland::TransformHandle child(root.GetInstanceId(), root.GetTransformId() + 1);

  zx::eventpair endpoint1, endpoint2;
  ASSERT_EQ(zx::eventpair::create(0, &endpoint1, &endpoint2), ZX_OK);
  const auto view_ref = std::make_shared<const flatland::ViewRef>(std::move(endpoint1));
  const zx_koid_t view_koid = view_ref->koid();

  // Publishes an `UberStruct` for a view that hit-tests only through `child`, renders a frame,
  // and returns the generated view tree snapshot. The scene has no layers, so every frame prepares
  // the `SceneState` and then skips rendering.
  const auto present_and_generate = [&](uint64_t frame_number, types::RectangleF hit_region,
                                        const char* debug_name, glm::vec2 child_translation,
                                        bool recompute_view_tree, bool recompute_scene_state) {
    auto uber_struct = std::make_unique<flatland::UberStruct>();
    uber_struct->view_ref = view_ref;
    uber_struct->debug_name = debug_name;
    uber_struct->local_topology = {{root, 1}, {child, 0}};
    uber_struct->local_matrices[child] = glm::translate(glm::mat3(1.f), child_translation);
    uber_struct->local_hit_regions_map[child] = {flatland::HitRegion(hit_region)};
    uber_struct_queue->Push(/*present_id=*/frame_number, std::move(uber_struct),
                            recompute_view_tree, recompute_scene_state);
    uber_struct_system->ForceUpdateAllSessions();

    bool callback_called = false;
    engine.RenderScheduledFrame(
        frame_number, /*presentation_time=*/zx::time(static_cast<zx_time_t>(frame_number) * 1000),
        flatland_display.get(),
        [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
    // A skipped frame posts its callback to the dispatcher. Run it while `callback_called` is
    // alive.
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_called);
    return engine.GenerateViewTreeSnapshot(root);
  };

  // Returns the views hit at `point`, front-most first.
  const auto hit_test = [view_koid](const view_tree::SubtreeSnapshot& snapshot, glm::vec2 point) {
    return snapshot.hit_tester(view_koid, point, /*is_semantic_hit_test=*/false).hits;
  };
  const types::RectangleF kInitialHitRegion({.x = 0.f, .y = 0.f, .width = 50.f, .height = 50.f});
  const types::RectangleF kMovedHitRegion({.x = 60.f, .y = 60.f, .width = 50.f, .height = 50.f});

  // Frame 1: the first frame builds the `SceneState` and the view tree.
  {
    auto snapshot_variant = present_and_generate(/*frame_number=*/1, kInitialHitRegion, "v1",
                                                 /*child_translation=*/{0.f, 0.f},
                                                 /*recompute_view_tree=*/true,
                                                 /*recompute_scene_state=*/true);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 1u);
    ASSERT_TRUE(
        std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant));
    const auto& snapshot = std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant);
    ASSERT_NE(snapshot, nullptr);
    EXPECT_EQ(snapshot->root, view_koid);
    ASSERT_TRUE(snapshot->view_tree.contains(view_koid));
    EXPECT_EQ(snapshot->view_tree.at(view_koid).debug_name, "v1");
    EXPECT_THAT(hit_test(*snapshot, {25.f, 25.f}), testing::ElementsAre(view_koid));
    EXPECT_TRUE(hit_test(*snapshot, {85.f, 85.f}).empty());
  }

  // Frame 2: an unchanged `UberStruct` that requests neither recomputation reuses the
  // `SceneState` and answers "no diff".
  {
    auto snapshot_variant = present_and_generate(/*frame_number=*/2, kInitialHitRegion, "v1",
                                                 /*child_translation=*/{0.f, 0.f},
                                                 /*recompute_view_tree=*/false,
                                                 /*recompute_scene_state=*/false);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 1u);
    EXPECT_TRUE(std::holds_alternative<view_tree::SubtreeSnapshotNoDiff>(snapshot_variant));
  }

  // Frame 3: new hit region and debug name, as published by a leaf session's `SetHitRegions()`
  // and `SetDebugName()`. The `SceneState` is reused, but the view tree reads the new values.
  {
    auto snapshot_variant = present_and_generate(/*frame_number=*/3, kMovedHitRegion, "v2",
                                                 /*child_translation=*/{0.f, 0.f},
                                                 /*recompute_view_tree=*/true,
                                                 /*recompute_scene_state=*/false);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 1u);
    ASSERT_TRUE(
        std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant));
    const auto& snapshot = std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant);
    ASSERT_NE(snapshot, nullptr);
    ASSERT_TRUE(snapshot->view_tree.contains(view_koid));
    EXPECT_EQ(snapshot->view_tree.at(view_koid).debug_name, "v2");
    EXPECT_TRUE(hit_test(*snapshot, {25.f, 25.f}).empty());
    EXPECT_THAT(hit_test(*snapshot, {85.f, 85.f}), testing::ElementsAre(view_koid));
  }

  // Frame 4: a translation, as published by a leaf session's `SetTranslation()`, rebuilds the
  // `SceneState` and moves the hit region with the transform.
  {
    auto snapshot_variant = present_and_generate(/*frame_number=*/4, kMovedHitRegion, "v2",
                                                 /*child_translation=*/{100.f, 100.f},
                                                 /*recompute_view_tree=*/true,
                                                 /*recompute_scene_state=*/true);
    EXPECT_EQ(engine.scene_state_for_test().rebuild_count, 2u);
    ASSERT_TRUE(
        std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant));
    const auto& snapshot = std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snapshot_variant);
    ASSERT_NE(snapshot, nullptr);
    EXPECT_TRUE(hit_test(*snapshot, {85.f, 85.f}).empty());
    EXPECT_THAT(hit_test(*snapshot, {185.f, 185.f}), testing::ElementsAre(view_koid));
  }

  flatland_display.reset();
  RunLoopUntilIdle();

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest,
       EnginePrepareRenderablesForGpuComposition_PreparesGpuImagesAndDropsReleasedLayers) {
  RebuildCompositor(ImageImporterImpl::Config{
      .never_shown_imports = NeverShownImports::kNever,
      .worker_pool_size = 0,
  });

  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const uint64_t kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/2);

  ImageMetadata live_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 100,
      .height = 100,
  };
  ImageMetadata released_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 1,
      .width = 100,
      .height = 100,
  };
  auto live_image = ImportClientImageForTest(live_metadata);
  auto released_image = ImportClientImageForTest(released_metadata);

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  auto uber_struct = std::make_unique<flatland::UberStruct>();
  uber_struct->local_topology = {{flatland_display->root_transform(), 0}};
  flatland::LayerHandle live_handle(session_id, 1);
  flatland::LayerHandle released_handle(session_id, 2);
  uber_struct->layer_stacks[flatland_display->root_transform()] =
      std::pmr::vector<flatland::LayerHandle>({live_handle, released_handle},
                                              uber_struct->resource());

  flatland::UberStructLayer live_layer;
  live_layer.common.display_rect = types::Rectangle::From(
      types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
  live_layer.content = flatland::UberStructLayer::ImageModeProperties{
      .sample_rect = types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                             types::Extent2F({.width = 100.f, .height = 100.f})),
      .image_id = live_metadata.identifier,
      .image_width = live_metadata.width,
      .image_height = live_metadata.height,
      .image = live_image,
  };
  uber_struct->layers[live_handle] = live_layer;

  flatland::UberStructLayer released_layer;
  released_layer.common.display_rect = types::Rectangle::From(
      types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
  released_layer.content = flatland::UberStructLayer::ImageModeProperties{
      .sample_rect = types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                             types::Extent2F({.width = 100.f, .height = 100.f})),
      .image_id = released_metadata.identifier,
      .image_width = released_metadata.width,
      .image_height = released_metadata.height,
      .image = released_image,
  };
  uber_struct->layers[released_handle] = released_layer;

  uber_struct_queue->Push(/*present_id=*/1, std::move(uber_struct), /*recompute_view_tree=*/false,
                          /*recompute_scene_state=*/true);
  uber_struct_system->ForceUpdateAllSessions();

  // Simulate an unfenced trusted release after the snapshot was published.
  image_importer_->ReleaseImage(released_image);
  PumpLoops();

  // `Engine::PrepareRenderablesForGpuComposition()` must drop the released layer and realize the
  // GPU import on the remaining live image without importing it to the display coordinator.
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _)).Times(0);
  EXPECT_CALL(*renderer_, CreateGpuImage(released_metadata, _, _)).Times(0);
  EXPECT_CALL(*renderer_, CreateGpuImage(live_metadata, _, _))
      .Times(1)
      .WillOnce([](const ImageMetadata&, Renderer::GpuCollection&,
                   uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
        return fit::ok(std::make_unique<DummyGpuImage>());
      });

  Renderables renderables = engine.PrepareRenderablesForGpuComposition(*flatland_display);
  ASSERT_EQ(renderables.size(), 1u);
  const auto* content = std::get_if<ResolvedLayer::ImageContent>(&renderables[0].content);
  ASSERT_NE(content, nullptr);
  EXPECT_EQ(content->image_id, live_metadata.identifier);
  EXPECT_EQ(live_image->gpu_state(), ImportState::kReady);

  flatland_display.reset();
  PumpLoops();

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, EngineHasRenderables_NonReleasedLayersAndGpuImports) {
  RebuildCompositor(ImageImporterImpl::Config{
      .never_shown_imports = NeverShownImports::kNever,
      .worker_pool_size = 0,
  });

  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const uint64_t kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/2);

  ImageMetadata live_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 100,
      .height = 100,
  };
  ImageMetadata released_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 1,
      .width = 100,
      .height = 100,
  };
  auto live_image = ImportClientImageForTest(live_metadata);
  auto released_image = ImportClientImageForTest(released_metadata);

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  // 1. Empty scene (no published `UberStruct`): `HasRenderables()` returns `false`.
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _)).Times(0);
  EXPECT_CALL(*renderer_, CreateGpuImage(_, _, _)).Times(0);
  EXPECT_FALSE(engine.HasRenderables(*flatland_display));

  // 2. Scene where all layers have zero/offscreen destination regions: `HasRenderables()` returns
  // `false`.
  {
    auto culled_us = std::make_unique<flatland::UberStruct>();
    culled_us->local_topology = {{flatland_display->root_transform(), 0}};
    flatland::LayerHandle zero_handle(session_id, 10);
    flatland::LayerHandle offscreen_handle(session_id, 11);
    culled_us->layer_stacks[flatland_display->root_transform()] =
        std::pmr::vector<flatland::LayerHandle>({zero_handle, offscreen_handle},
                                                culled_us->resource());

    flatland::UberStructLayer zero_layer;
    zero_layer.common.display_rect = types::Rectangle::From(
        types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 0, .height = 100}));
    zero_layer.content = flatland::UberStructLayer::SolidColorModeProperties{
        .color = {1.f, 0.f, 0.f, 1.f},
    };
    culled_us->layers[zero_handle] = zero_layer;

    flatland::UberStructLayer offscreen_layer;
    offscreen_layer.common.display_rect = types::Rectangle::From(
        types::Point2({.x = 2000, .y = 2000}), types::Extent2({.width = 100, .height = 100}));
    offscreen_layer.content = flatland::UberStructLayer::SolidColorModeProperties{
        .color = {0.f, 1.f, 0.f, 1.f},
    };
    culled_us->layers[offscreen_handle] = offscreen_layer;
    culled_us->local_clip_regions[flatland_display->root_transform()] =
        types::Rectangle::From(types::Point2({.x = 0, .y = 0}),
                               types::Extent2({.width = static_cast<int32_t>(resolution.x),
                                               .height = static_cast<int32_t>(resolution.y)}));

    uber_struct_queue->Push(/*present_id=*/1, std::move(culled_us), /*recompute_view_tree=*/false,
                            /*recompute_scene_state=*/true);
    uber_struct_system->ForceUpdateAllSessions();
    EXPECT_FALSE(engine.HasRenderables(*flatland_display));
  }

  // 3. Visible `SolidColorModeProperties` layer alone: `HasRenderables()` returns `true`.
  {
    auto solid_us = std::make_unique<flatland::UberStruct>();
    solid_us->local_topology = {{flatland_display->root_transform(), 0}};
    flatland::LayerHandle solid_handle(session_id, 12);
    solid_us->layer_stacks[flatland_display->root_transform()] =
        std::pmr::vector<flatland::LayerHandle>({solid_handle}, solid_us->resource());

    flatland::UberStructLayer solid_layer;
    solid_layer.common.display_rect = types::Rectangle::From(
        types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
    solid_layer.content = flatland::UberStructLayer::SolidColorModeProperties{
        .color = {1.f, 0.f, 0.f, 1.f},
    };
    solid_us->layers[solid_handle] = solid_layer;

    uber_struct_queue->Push(/*present_id=*/2, std::move(solid_us), /*recompute_view_tree=*/false,
                            /*recompute_scene_state=*/true);
    uber_struct_system->ForceUpdateAllSessions();
    EXPECT_TRUE(engine.HasRenderables(*flatland_display));
  }

  auto uber_struct = std::make_unique<flatland::UberStruct>();
  uber_struct->local_topology = {{flatland_display->root_transform(), 0}};
  flatland::LayerHandle live_handle(session_id, 1);
  flatland::LayerHandle released_handle(session_id, 2);
  uber_struct->layer_stacks[flatland_display->root_transform()] =
      std::pmr::vector<flatland::LayerHandle>({live_handle, released_handle},
                                              uber_struct->resource());

  flatland::UberStructLayer live_layer;
  live_layer.common.display_rect = types::Rectangle::From(
      types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
  live_layer.content = flatland::UberStructLayer::ImageModeProperties{
      .sample_rect = types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                             types::Extent2F({.width = 100.f, .height = 100.f})),
      .image_id = live_metadata.identifier,
      .image_width = live_metadata.width,
      .image_height = live_metadata.height,
      .image = live_image,
  };
  uber_struct->layers[live_handle] = live_layer;

  flatland::UberStructLayer released_layer;
  released_layer.common.display_rect = types::Rectangle::From(
      types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
  released_layer.content = flatland::UberStructLayer::ImageModeProperties{
      .sample_rect = types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                             types::Extent2F({.width = 100.f, .height = 100.f})),
      .image_id = released_metadata.identifier,
      .image_width = released_metadata.width,
      .image_height = released_metadata.height,
      .image = released_image,
  };
  uber_struct->layers[released_handle] = released_layer;

  uber_struct_queue->Push(/*present_id=*/3, std::move(uber_struct), /*recompute_view_tree=*/false,
                          /*recompute_scene_state=*/true);
  uber_struct_system->ForceUpdateAllSessions();

  // Engine::HasRenderables() must return true without invoking CreateGpuImage() or
  // importing to the coordinator.
  EXPECT_TRUE(engine.HasRenderables(*flatland_display));

  // Release the first image. The second image is still live, so HasRenderables() is still true.
  image_importer_->ReleaseImage(released_image);
  PumpLoops();
  EXPECT_TRUE(engine.HasRenderables(*flatland_display));

  // Release the second image. Now all layers are released, so HasRenderables() must return false.
  image_importer_->ReleaseImage(live_image);
  PumpLoops();
  EXPECT_FALSE(engine.HasRenderables(*flatland_display));

  // 4. Visible `SolidColorModeProperties` layer alongside a released image layer:
  // `HasRenderables()` returns `true`.
  {
    auto mixed_us = std::make_unique<flatland::UberStruct>();
    mixed_us->local_topology = {{flatland_display->root_transform(), 0}};
    flatland::LayerHandle solid_handle(session_id, 13);
    mixed_us->layer_stacks[flatland_display->root_transform()] =
        std::pmr::vector<flatland::LayerHandle>({released_handle, solid_handle},
                                                mixed_us->resource());
    mixed_us->layers[released_handle] = released_layer;
    flatland::UberStructLayer solid_layer;
    solid_layer.common.display_rect = types::Rectangle::From(
        types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
    solid_layer.content = flatland::UberStructLayer::SolidColorModeProperties{
        .color = {0.f, 0.f, 1.f, 1.f},
    };
    mixed_us->layers[solid_handle] = solid_layer;

    uber_struct_queue->Push(/*present_id=*/4, std::move(mixed_us), /*recompute_view_tree=*/false,
                            /*recompute_scene_state=*/true);
    uber_struct_system->ForceUpdateAllSessions();
    EXPECT_TRUE(engine.HasRenderables(*flatland_display));
  }

  flatland_display.reset();
  PumpLoops();

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, EngineFullScreenReleasedLayerDoesNotCullUnderlyingLiveLayer) {
  RebuildCompositor(ImageImporterImpl::Config{
      .never_shown_imports = NeverShownImports::kNever,
      .worker_pool_size = 0,
  });

  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[]() -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         kResolution.x, kResolution.y, kMaxDisplayLayersCount);

  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const uint64_t kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/2);

  ImageMetadata live_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  ImageMetadata released_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 1,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  auto live_image = ImportClientImageForTest(live_metadata);
  auto released_image = ImportClientImageForTest(released_metadata);

  image_importer_->ReleaseImage(released_image);
  PumpLoops();
  ASSERT_TRUE(released_image->released());

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display,
      /*destroy_display_function=*/[] {}, flatland_presenter, link_system, uber_struct_queue);

  auto make_fullscreen_replace = [&](const ImageMetadata& md,
                                     const std::shared_ptr<ImportedImage>& img) {
    flatland::UberStructLayer layer;
    layer.common.display_rect =
        types::Rectangle::From(types::Point2({.x = 0, .y = 0}),
                               types::Extent2({.width = static_cast<int32_t>(kResolution.x),
                                               .height = static_cast<int32_t>(kResolution.y)}));
    layer.common.opacity = 1.f;
    layer.common.blend_mode = BlendMode::kReplace();
    layer.content = flatland::UberStructLayer::ImageModeProperties{
        .sample_rect =
            types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                    types::Extent2F({.width = static_cast<float>(kResolution.x),
                                                     .height = static_cast<float>(kResolution.y)})),
        .image_id = md.identifier,
        .image_width = md.width,
        .image_height = md.height,
        .image = img,
    };
    return layer;
  };

  // Startup scene with ONLY a full-screen released image layer must skip `RenderFrame()` and keep
  // `first_frame_with_image_is_rendered_` false.
  {
    auto startup_us = std::make_unique<flatland::UberStruct>();
    startup_us->local_topology = {{flatland_display->root_transform(), 0}};
    flatland::LayerHandle released_handle(session_id, 2);
    startup_us->layer_stacks[flatland_display->root_transform()] =
        std::pmr::vector<flatland::LayerHandle>({released_handle}, startup_us->resource());
    startup_us->layers[released_handle] =
        make_fullscreen_replace(released_metadata, released_image);
    uber_struct_queue->Push(/*present_id=*/1, std::move(startup_us), /*recompute_view_tree=*/false,
                            /*recompute_scene_state=*/true);
    uber_struct_system->ForceUpdateAllSessions();

    EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_)).Times(0);
    EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(0);
    bool callback_invoked = false;
    engine.RenderScheduledFrame(/*frame_number=*/1, zx::time(1), flatland_display.get(),
                                [&](const scheduling::Timestamps&) { callback_invoked = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_invoked);
  }

  // Scene with a full-screen `BlendMode::kReplace()` released foreground layer on top of a
  // full-screen live background layer must NOT cull the live background layer.
  {
    auto stacked_us = std::make_unique<flatland::UberStruct>();
    stacked_us->local_topology = {{flatland_display->root_transform(), 0}};
    flatland::LayerHandle live_handle(session_id, 1);
    flatland::LayerHandle released_handle(session_id, 2);
    stacked_us->layer_stacks[flatland_display->root_transform()] =
        std::pmr::vector<flatland::LayerHandle>({live_handle, released_handle},
                                                stacked_us->resource());
    stacked_us->layers[live_handle] = make_fullscreen_replace(live_metadata, live_image);
    stacked_us->layers[released_handle] =
        make_fullscreen_replace(released_metadata, released_image);
    uber_struct_queue->Push(/*present_id=*/2, std::move(stacked_us), /*recompute_view_tree=*/false,
                            /*recompute_scene_state=*/true);
    uber_struct_system->ForceUpdateAllSessions();
  }

  // 1. `HasRenderables()` returns `true` without importing GPU state on `live_image`.
  EXPECT_CALL(*renderer_, CreateGpuImage(_, _, _)).Times(0);
  EXPECT_TRUE(engine.HasRenderables(*flatland_display));
  EXPECT_EQ(live_image->gpu_state(), ImportState::kQueued);

  // 2. `RenderScheduledFrame()` forwards `live_image` to `DisplayCompositor` for D2D scanout.
  ExpectDisplayImportAndRelease(display::ToDisplayFidlBufferCollectionId(kCollectionId),
                                /*buffer_index=*/0, live_metadata.identifier.ToFidl());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerImage2(
          MatchRequestField(SetLayerImage2, image_id, Eq(live_metadata.identifier.ToFidl())), _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  engine.RenderScheduledFrame(/*frame_number=*/2, zx::time(2), flatland_display.get(),
                              [](const scheduling::Timestamps&) {});

  // 3. `PrepareRenderablesForGpuComposition()` returns `live_image` ready for GPU composition.
  EXPECT_CALL(*renderer_, CreateGpuImage(live_metadata, _, _))
      .Times(1)
      .WillOnce([](const ImageMetadata&, Renderer::GpuCollection&,
                   uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
        return fit::ok(std::make_unique<DummyGpuImage>());
      });
  Renderables renderables = engine.PrepareRenderablesForGpuComposition(*flatland_display);
  ASSERT_EQ(renderables.size(), 1u);
  const auto* content = std::get_if<ResolvedLayer::ImageContent>(&renderables[0].content);
  ASSERT_NE(content, nullptr);
  EXPECT_EQ(content->image_id, live_metadata.identifier);
  EXPECT_EQ(live_image->gpu_state(), ImportState::kReady);

  flatland_display.reset();
  PumpLoops();

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderFrame_BeginFrameResetsWaitAccumulatorsFromPriorCalls) {
  // Directly verify that BeginFrame() zeroes any wait accumulators accumulated from
  // prior off-frame calls (or failed RenderFrame calls).
  flatland::ImageImporterImplTestPeer::SetCurrentFrameWaits(*image_importer_, zx::usec(100),
                                                            zx::usec(200), zx::usec(300));
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameGpuWait(*image_importer_),
            zx::usec(100));
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameDisplaySentWait(*image_importer_),
            zx::usec(200));
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameDisplayInflightWait(*image_importer_),
            zx::usec(300));

  image_importer_->BeginFrame();
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameGpuWait(*image_importer_),
            zx::duration{0});
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameDisplaySentWait(*image_importer_),
            zx::duration{0});
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameDisplayInflightWait(*image_importer_),
            zx::duration{0});

  // Verify RenderFrame() also resets them at frame entry (before OnFrameCommitted() runs).
  flatland::ImageImporterImplTestPeer::SetCurrentFrameWaits(*image_importer_, zx::usec(50),
                                                            zx::usec(60), zx::usec(70));
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillOnce(
          testing::Invoke([this](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameGpuWait(*image_importer_),
                      zx::duration{0});
            EXPECT_EQ(
                flatland::ImageImporterImplTestPeer::CurrentFrameDisplaySentWait(*image_importer_),
                zx::duration{0});
            EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameDisplayInflightWait(
                          *image_importer_),
                      zx::duration{0});
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(testing::AnyNumber());
  display_compositor_->RenderFrame(/*frame_number=*/1, zx::time(1), {}, {}, {}, {},
                                   [](const auto&) {});
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameGpuWait(*image_importer_),
            zx::duration{0});
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameDisplaySentWait(*image_importer_),
            zx::duration{0});
  EXPECT_EQ(flatland::ImageImporterImplTestPeer::CurrentFrameDisplayInflightWait(*image_importer_),
            zx::duration{0});
}

TEST_F(DisplayCompositorTest, ImportRenderTargetImage_EagerImportAndRollbackOnDisplayFailure) {
  const allocation::GlobalBufferCollectionId kGlobalBufferCollectionId =
      allocation::GenerateUniqueBufferCollectionId();
  const display::WireBufferCollectionId kDisplayBufferCollectionId =
      display::ToDisplayFidlBufferCollectionId(kGlobalBufferCollectionId);

  const ImageMetadata render_target_metadata = {
      .collection_id = kGlobalBufferCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  const display::WireImageId fidl_image_id = render_target_metadata.identifier.ToFidl();
  constexpr uint32_t kNonLinearTilingType = 2u;

  // Case 1: Display coordinator `ImportImage()` fails for `kRenderTarget`;
  // `ImportRenderTargetImage()` must roll back the renderer import via
  // `renderer_->ReleaseBufferImage()` and return an error.
  EXPECT_CALL(*renderer_,
              ImportBufferImage(render_target_metadata, BufferCollectionUsage::kRenderTarget))
      .Times(1)
      .WillOnce(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(
      *mock_display_coordinator_,
      ImportImage(
          testing::AllOf(
              MatchRequestField(ImportImage, buffer_collection_id, Eq(kDisplayBufferCollectionId)),
              MatchRequestField(ImportImage, image_id, Eq(fidl_image_id)),
              MatchRequestField(
                  ImportImage, image_metadata,
                  testing::Field(&fuchsia_hardware_display_types::wire::ImageMetadata::tiling_type,
                                 Eq(kNonLinearTilingType)))),
          _))
      .Times(1)
      .WillOnce(testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                                   MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
        completer.Reply(fit::error(ZX_ERR_INVALID_ARGS));
      }));
  EXPECT_CALL(*renderer_, ReleaseBufferImage(render_target_metadata.identifier))
      .Times(1)
      .WillOnce(Return());
  EXPECT_FALSE(RunPromise(ImportRenderTargetImage(render_target_metadata, kNonLinearTilingType)));
  testing::Mock::VerifyAndClearExpectations(mock_display_coordinator_.get());
  testing::Mock::VerifyAndClearExpectations(renderer_.get());

  // Case 2: Both renderer and display coordinator imports succeed eagerly for `kRenderTarget`.
  EXPECT_CALL(*renderer_,
              ImportBufferImage(render_target_metadata, BufferCollectionUsage::kRenderTarget))
      .Times(1)
      .WillOnce(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(
      *mock_display_coordinator_,
      ImportImage(
          testing::AllOf(
              MatchRequestField(ImportImage, buffer_collection_id, Eq(kDisplayBufferCollectionId)),
              MatchRequestField(ImportImage, image_id, Eq(fidl_image_id)),
              MatchRequestField(
                  ImportImage, image_metadata,
                  testing::Field(&fuchsia_hardware_display_types::wire::ImageMetadata::tiling_type,
                                 Eq(kNonLinearTilingType)))),
          _))
      .Times(1)
      .WillOnce(testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                                   MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
        completer.Reply(fit::ok());
      }));
  EXPECT_TRUE(RunPromise(ImportRenderTargetImage(render_target_metadata, kNonLinearTilingType)));

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

namespace {

class FakeRenderTargetToken final
    : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollectionToken> {
 public:
  explicit FakeRenderTargetToken(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void Bind(fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> server_end) {
    bindings_.AddBinding(dispatcher_, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void DuplicateSync(DuplicateSyncRequest& request,
                     DuplicateSyncCompleter::Sync& completer) override {
    const size_t n =
        request.rights_attenuation_masks() ? request.rights_attenuation_masks()->size() : 0u;
    std::vector<fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>> out;
    out.reserve(n);
    for (size_t i = 0; i < n; ++i) {
      auto [c, s] = fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
      Bind(std::move(s));
      out.push_back(std::move(c));
    }
    fuchsia_sysmem2::BufferCollectionTokenDuplicateSyncResponse resp;
    resp.tokens(std::move(out));
    completer.Reply(std::move(resp));
  }

  void SetDebugClientInfo(SetDebugClientInfoRequest&, SetDebugClientInfoCompleter::Sync&) override {
  }
  void Release(ReleaseCompleter::Sync& completer) override { completer.Close(ZX_OK); }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollectionToken>,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Token call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollectionToken> bindings_;
};

class FakeRenderTargetCollection final
    : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollection> {
 public:
  void SetName(SetNameRequest&, SetNameCompleter::Sync&) override {}

  void SetConstraints(SetConstraintsRequest& request, SetConstraintsCompleter::Sync&) override {
    if (request.constraints() && request.constraints()->buffer_memory_constraints() &&
        request.constraints()->buffer_memory_constraints()->secure_required().value_or(false)) {
      secure_required_ = true;
    }
  }

  void WaitForAllBuffersAllocated(WaitForAllBuffersAllocatedCompleter::Sync& completer) override {
    fuchsia_sysmem2::ImageFormatConstraints ifc;
    ifc.pixel_format(fuchsia_images2::PixelFormat::kB8G8R8A8);
    // Return distinct non-linear modifiers for unprotected (`tiling_type == 1`) vs. protected
    // (`tiling_type == 2`) render target collections.
    ifc.pixel_format_modifier(secure_required_
                                  ? fuchsia_images2::PixelFormatModifier::kIntelI915YTiled
                                  : fuchsia_images2::PixelFormatModifier::kIntelI915XTiled);
    fuchsia_sysmem2::SingleBufferSettings settings;
    settings.image_format_constraints(std::move(ifc));
    fuchsia_sysmem2::BufferCollectionInfo info;
    info.settings(std::move(settings));
    std::vector<fuchsia_sysmem2::VmoBuffer> buffers(1);
    info.buffers(std::move(buffers));

    fuchsia_sysmem2::BufferCollectionWaitForAllBuffersAllocatedResponse resp;
    resp.buffer_collection_info(std::move(info));
    completer.Reply(fit::ok(std::move(resp)));
  }

  void Release(ReleaseCompleter::Sync& completer) override { completer.Close(ZX_OK); }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollection>,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected BufferCollection call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  bool secure_required_ = false;
};

class FakeRenderTargetSysmem final : public fidl::testing::TestBase<fuchsia_sysmem2::Allocator> {
 public:
  explicit FakeRenderTargetSysmem(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void Bind(fidl::ServerEnd<fuchsia_sysmem2::Allocator> server_end) {
    bindings_.AddBinding(dispatcher_, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void AllocateSharedCollection(AllocateSharedCollectionRequest& request,
                                AllocateSharedCollectionCompleter::Sync&) override {
    auto token = std::make_unique<FakeRenderTargetToken>(dispatcher_);
    token->Bind(std::move(*request.token_request()));
    tokens_.push_back(std::move(token));
  }

  void BindSharedCollection(BindSharedCollectionRequest& request,
                            BindSharedCollectionCompleter::Sync&) override {
    auto collection = std::make_unique<FakeRenderTargetCollection>();
    collection_bindings_.AddBinding(dispatcher_, std::move(*request.buffer_collection_request()),
                                    collection.get(), fidl::kIgnoreBindingClosure);
    collections_.push_back(std::move(collection));
  }

  void SetDebugClientInfo(SetDebugClientInfoRequest&, SetDebugClientInfoCompleter::Sync&) override {
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_sysmem2::Allocator>,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Allocator call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::Allocator> bindings_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollection> collection_bindings_;
  std::vector<std::unique_ptr<FakeRenderTargetToken>> tokens_;
  std::vector<std::unique_ptr<FakeRenderTargetCollection>> collections_;
};

}  // namespace

TEST_F(DisplayCompositorTest, RenderTargetTilingType_ForwardsNormalAndProtectedTilingTypes) {
  constexpr uint32_t kNormalTilingType = 1u;     // kIntelI915XTiled
  constexpr uint32_t kProtectedTilingType = 2u;  // kIntelI915YTiled

  std::unique_ptr<FakeRenderTargetSysmem> fake_rt_sysmem;
  auto [sysmem_client_end, sysmem_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
  {
    libsync::Completion bound;
    async::PostTask(display_coordinator_loop_.dispatcher(),
                    [&, server_end = std::move(sysmem_server_end)]() mutable {
                      fake_rt_sysmem = std::make_unique<FakeRenderTargetSysmem>(
                          display_coordinator_loop_.dispatcher());
                      fake_rt_sysmem->Bind(std::move(server_end));
                      bound.Signal();
                    });
    bound.Wait();
  }
  fidl::WireClient<fuchsia_sysmem2::Allocator> fake_sysmem_client(std::move(sysmem_client_end),
                                                                  dispatcher());

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_ = std::make_shared<flatland::DisplayCompositor>(
      dispatcher(), coordinator_proxy_, renderer_, std::move(fake_sysmem_client), image_importer_,
      DisplayCompositorConfig{});

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);

  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).WillOnce(Return(kPixelFormat));
  EXPECT_CALL(*renderer_, SupportsRenderInProtected()).WillOnce(Return(true));
  EXPECT_CALL(*renderer_, ImportBufferCollection(_, _, _, BufferCollectionUsage::kRenderTarget, _))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_display_coordinator_, ImportBufferCollection(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorImportBufferCollectionRequest*,
             MockDisplayCoordinator::ImportBufferCollectionCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, SetBufferCollectionConstraints(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorSetBufferCollectionConstraintsRequest*,
             MockDisplayCoordinator::SetBufferCollectionConstraintsCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ImportBufferImage(_, BufferCollectionUsage::kRenderTarget))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  std::vector<uint32_t> imported_tiling_types;
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [&](fuchsia_hardware_display::wire::CoordinatorImportImageRequest* request,
              MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
            imported_tiling_types.push_back(request->image_metadata.tiling_type);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, ImportEvent(_, _)).Times(1).WillOnce(Return());

  EXPECT_TRUE(RunPromise(display_compositor_->AddDisplay(&display, kDisplayInfo, /*num_vmos=*/1,
                                                         /*out_info=*/nullptr)));
  EXPECT_THAT(imported_tiling_types,
              testing::UnorderedElementsAre(kNormalTilingType, kProtectedTilingType));

  RenderData empty_render_data = {.display_id = kDisplayId, .layers = {}};

  // 1. Unprotected GPU composition forwards `kNormalTilingType` to `SetLayerPrimaryConfig()`.
  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  zx::event frame1_render_finished;
  EXPECT_CALL(*renderer_, Render(_, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&frame1_render_finished](const ImageMetadata&,
                                                          std::span<const ResolvedLayer>,
                                                          const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        ASSERT_EQ(
            render_args.release_fences[1].duplicate(ZX_RIGHT_SAME_RIGHTS, &frame1_render_finished),
            ZX_OK);
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerPrimaryConfig(
          MatchRequestField(
              SetLayerPrimaryConfig, image_metadata,
              testing::Field(&fuchsia_hardware_display_types::wire::ImageMetadata::tiling_type,
                             Eq(kNormalTilingType))),
          _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(testing::AtLeast(1))
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
      .Times(testing::AtLeast(1))
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time(1), std::span<const RenderData>(&empty_render_data, 1), {}, {}, {},
                [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  // Signal Frame 1's render-finished fence and drain the loop so `HasInFlightGpuRender()` is false
  // before Frame 2. That ensures Frame 2's switch to `RequiresRenderInProtected() == true` with
  // unchanged layers is what disables `SkipRender` and forces full-frame GPU composition.
  ASSERT_TRUE(frame1_render_finished.is_valid());
  EXPECT_EQ(frame1_render_finished.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();

  // `SetLayerImage2()` and `CommitConfig()` are one-way calls, so make a two-way call to ensure the
  // mock has handled frame 1's calls before frame 2's expectations are set.
  EXPECT_CALL(*mock_display_coordinator_, GetLatestCommittedConfigStamp(_))
      .WillOnce(testing::Invoke(
          [](MockDisplayCoordinator::GetLatestCommittedConfigStampCompleter::Sync& completer) {
            completer.Reply({.value = 1});
          }));
  ASSERT_TRUE(coordinator_proxy_->raw().sync()->GetLatestCommittedConfigStamp().ok());

  // 2. Protected GPU composition forwards `kProtectedTilingType` to `SetLayerPrimaryConfig()` and
  // forces a full-frame render (`damage_rects.empty()`, non-invalid `wait_event_id`).
  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(true));
  EXPECT_CALL(*renderer_, Render(_, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        EXPECT_TRUE(render_args.damage_rects.empty());
      }));
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerPrimaryConfig(
          MatchRequestField(
              SetLayerPrimaryConfig, image_metadata,
              testing::Field(&fuchsia_hardware_display_types::wire::ImageMetadata::tiling_type,
                             Eq(kProtectedTilingType))),
          _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_,
              SetLayerImage2(
                  MatchRequestField(SetLayerImage2, wait_event_id,
                                    testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                                   testing::Ne(display::kInvalidEventId.value()))),
                  _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time(2), std::span<const RenderData>(&empty_render_data, 1), {}, {}, {},
                [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
  display_compositor_.reset();
  FlushCoordinatorLoop();

  libsync::Completion destroyed;
  async::PostTask(display_coordinator_loop_.dispatcher(), [&]() {
    fake_rt_sysmem.reset();
    destroyed.Signal();
  });
  destroyed.Wait();
}

TEST_F(DisplayCompositorTest,
       FiveStepDirectToDisplay_GpuOnlyImageSkipsLayoutCheckAndFallsBackToGpu) {
  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(0);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  const auto kGpuOnlyCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kGpuOnlyCollectionId, /*display_capable=*/false,
                                /*buffer_count=*/1);
  ImageMetadata client_metadata = {
      .collection_id = kGpuOnlyCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  auto gpu_only_image = ImportClientImageForTest(client_metadata);
  ASSERT_EQ(gpu_only_image->display_state(), ImportState::kUnsupported);

  // `CheckDisplayStates()` rejects the GPU-only image before `ValidateDraftLayout()`, so
  // `ImportImage()` is never sent for the client image and `CheckConfig()` runs only once (for the
  // GPU render target).
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _)).Times(0);
  EXPECT_CALL(*renderer_, CreateGpuImage(client_metadata, _, _))
      .Times(1)
      .WillOnce([](const ImageMetadata&, Renderer::GpuCollection&,
                   uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
        return fit::ok(std::make_unique<DummyGpuImage>());
      });
  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _)).Times(1).WillOnce(Return());

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  ResolvedLayer layer = MakeImageLayer(gpu_only_image.get());
  RenderData render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&layer, 1),
  };

  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1),
                                             std::span<const RenderData>(&render_data, 1), {}, {},
                                             {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_fallback_gpu_only_image"), 1u);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest,
       FiveStepDirectToDisplay_LayoutRejectionSkipsDisplayImportAndFallsBackToGpu) {
  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(0);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  const auto kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/1);
  ImageMetadata client_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  auto client_image = ImportClientImageForTest(client_metadata);
  ASSERT_EQ(client_image->display_state(), ImportState::kQueued);

  // `ValidateDraftLayout()` rejects the direct-to-display layout before
  // `PrepareForDirectToDisplay()` runs, so `ImportImage()` is never sent for `client_image`.
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _)).Times(0);
  EXPECT_CALL(*renderer_, CreateGpuImage(client_metadata, _, _))
      .Times(1)
      .WillOnce([](const ImageMetadata&, Renderer::GpuCollection&,
                   uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
        return fit::ok(std::make_unique<DummyGpuImage>());
      });
  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _)).Times(1).WillOnce(Return());

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(2).WillRepeatedly(Return());

  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
        .Times(1)
        .WillOnce(
            testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
              completer.Reply(display::WireConfigResult::kUnsupportedConfig);
            }));
    EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
    EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
        .Times(1)
        .WillOnce(
            testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
              completer.Reply(display::WireConfigResult::kOk);
            }));
    EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
    EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  }

  ResolvedLayer layer = MakeImageLayer(client_image.get());
  RenderData render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&layer, 1),
  };

  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1),
                                             std::span<const RenderData>(&render_data, 1), {}, {},
                                             {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(client_image->display_state(), ImportState::kQueued);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_fallback_config_rejected"), 1u);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest,
       FiveStepDirectToDisplay_DisplayImportFailureDiscardsValidatedLayoutAndFallsBackToGpu) {
  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(0);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  const auto kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/1);
  ImageMetadata client_metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  auto client_image = ImportClientImageForTest(client_metadata);

  EXPECT_CALL(*renderer_, CreateGpuImage(client_metadata, _, _))
      .Times(1)
      .WillOnce([](const ImageMetadata&, Renderer::GpuCollection&,
                   uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
        return fit::ok(std::make_unique<DummyGpuImage>());
      });
  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _)).Times(1).WillOnce(Return());

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(2).WillRepeatedly(Return());

  // `ValidateDraftLayout()` validates the client layout first; when `PrepareForDirectToDisplay()`
  // fails `ImportImage()`, `DiscardValidatedLayout()` must send `DiscardConfig()` before
  // `PerformGpuComposition()` stages and commits the GPU render target.
  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
        .Times(1)
        .WillOnce(
            testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
              completer.Reply(display::WireConfigResult::kOk);
            }));
    EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _))
        .Times(1)
        .WillOnce(
            testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                               MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
              completer.Reply(fit::error(ZX_ERR_INVALID_ARGS));
            }));
    EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
    EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
        .Times(1)
        .WillOnce(
            testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
              completer.Reply(display::WireConfigResult::kOk);
            }));
    EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
    EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  }

  ResolvedLayer layer = MakeImageLayer(client_image.get());
  RenderData render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&layer, 1),
  };

  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1),
                                             std::span<const RenderData>(&render_data, 1), {}, {},
                                             {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(client_image->display_state(), ImportState::kFailed);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_fallback_display_import_failed"), 1u);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderFrame_DropsReleasedLayersBeforeDirectToDisplayChoice) {
  static constexpr display::DisplayId kDisplayId(1);
  static constexpr glm::uvec2 kResolution(1024, 768);
  static constexpr uint32_t kSingleLayerLimit = 1;
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kSingleLayerLimit};

  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kSingleLayerLimit + 1)
      .WillRepeatedly(
          testing::Invoke([](auto, MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y, kSingleLayerLimit);
  display_compositor_->AddDisplay(&display, kDisplayInfo, /*num_vmos=*/0,
                                  /*out_buffer_collection=*/nullptr);

  const auto kDisplayCollectionId = allocation::GenerateUniqueBufferCollectionId();
  const auto kGpuOnlyCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kDisplayCollectionId, /*display_capable=*/true, /*buffer_count=*/1);
  ImportClientCollectionForTest(kGpuOnlyCollectionId, /*display_capable=*/false,
                                /*buffer_count=*/1);

  ImageMetadata live_metadata = {
      .collection_id = kDisplayCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  ImageMetadata released_gpu_only_metadata = {
      .collection_id = kGpuOnlyCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  auto live_image = ImportClientImageForTest(live_metadata);
  auto released_gpu_only_image = ImportClientImageForTest(released_gpu_only_metadata);

  // Release the GPU-only image before `RenderFrame()`. Without dropping released layers at the top
  // of `RenderFrame()`, both the 1-layer hardware limit and the GPU-only state would force GPU
  // fallback (which would fail because the display has 0 render targets).
  image_importer_->ReleaseImage(released_gpu_only_image);
  PumpLoops();

  ExpectDisplayImportAndRelease(display::ToDisplayFidlBufferCollectionId(kDisplayCollectionId),
                                /*buffer_index=*/0, live_metadata.identifier.ToFidl());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  std::array layers = {MakeImageLayer(live_image.get()),
                       MakeImageLayer(released_gpu_only_image.get())};
  RenderData render_data = {.display_id = kDisplayId, .layers = layers};
  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1),
                                             std::span<const RenderData>(&render_data, 1), {}, {},
                                             {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);

  for (uint64_t i = 1; i <= kSingleLayerLimit + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, RenderFrame_DeduplicatesRepeatedImageAcrossLayers) {
  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(0);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const auto kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/1);
  ImageMetadata metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  auto shared_image = ImportClientImageForTest(metadata);

  // When two layers reference the same `ImportedImage*`, `RenderFrame()` deduplicates once so
  // `ImportImage()` runs once while both hardware layers bind `metadata.identifier`. The importer's
  // frame methods `FX_DCHECK` unique input, so in a debug build this test fails if `RenderFrame()`
  // stops deduplicating.
  ExpectDisplayImportAndRelease(display::ToDisplayFidlBufferCollectionId(kCollectionId),
                                /*buffer_index=*/0, metadata.identifier.ToFidl());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_,
              SetLayerImage2(
                  MatchRequestField(SetLayerImage2, image_id, Eq(metadata.identifier.ToFidl())), _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  std::array layers = {MakeImageLayer(shared_image.get()), MakeImageLayer(shared_image.get())};
  RenderData render_data = {.display_id = kDisplayId, .layers = layers};
  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1),
                                             std::span<const RenderData>(&render_data, 1), {}, {},
                                             {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_direct"), 1u);

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest,
       OnConfigLatched_IdleTimerDispatchesDeferredImportWithoutRepeatedLatch) {
  RebuildCompositor(ImageImporterImpl::Config{
      .never_shown_imports = NeverShownImports::kWhenIdle,
      .idle_after = zx::sec(10),
      .worker_pool_size = 0,
  });

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  // Pre-allocate the sysmem collection before `RenderFrame()` arms the real-time `idle_after`
  // timer so collection setup latency cannot race with the initial `kQueued` assertion.
  const auto kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/1);

  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  RenderData empty_render_data = {.display_id = kDisplayId, .layers = {}};
  const zx::time_monotonic t0 = async::Now(dispatcher());
  EXPECT_EQ(
      display_compositor_->RenderFrame(1, t0, std::span<const RenderData>(&empty_render_data, 1),
                                       {}, {}, {}, [](const scheduling::Timestamps&) {}),
      DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  image_importer_->OnCpuWorkDone();

  // First config latch for `kConfigStamp1` marks the config presented while `idle_after` has not
  // elapsed.
  static constexpr display::WireConfigStamp kConfigStamp1(1);
  SendOnVsyncEventAt(kConfigStamp1, t0);
  PumpLoops();

  // Import a never-shown client image (`frame_stamp == 0`). Under `kWhenIdle`, its display import
  // stays queued while Scenic is not yet idle.
  ImageMetadata metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  auto never_shown_image = ImportClientImageForTest(metadata);
  PumpLoops();
  EXPECT_EQ(never_shown_image->display_state(), ImportState::kQueued);

  // Without any further latch or VSync events, firing the idle timer past `idle_after` transitions
  // `ImageImporterImpl` to idle and dispatches the deferred stamp-0 import deterministically.
  EXPECT_CALL(*renderer_, CreateGpuImage(metadata, _, _))
      .WillRepeatedly(
          [](const ImageMetadata&, Renderer::GpuCollection&,
             uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
            return fit::ok(std::make_unique<DummyGpuImage>());
          });
  ExpectDisplayImportAndRelease(display::ToDisplayFidlBufferCollectionId(kCollectionId),
                                /*buffer_index=*/0, metadata.identifier.ToFidl());
  const zx::time_monotonic last_frame_time =
      flatland::ImageImporterImplTestPeer::LastFrameTime(*image_importer_);
  flatland::ImageImporterImplTestPeer::RunIdleTimer(*image_importer_,
                                                    last_frame_time + zx::sec(15));
  RunLoopUntil([this, &never_shown_image] {
    reply_loop_.RunUntilIdle();
    return never_shown_image->display_state() == ImportState::kReady;
  });
  EXPECT_EQ(never_shown_image->display_state(), ImportState::kReady);

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, OnVsyncNotifiesImageImporterAfterFramePresentedCallback) {
  std::vector<std::string> events;
  class RecordingImageImporter final : public EngineImageImporter {
   public:
    RecordingImageImporter(std::shared_ptr<EngineImageImporter> inner,
                           std::vector<std::string>* events)
        : inner_(std::move(inner)), events_(events) {}

    bool SupportsDirectToDisplay() const override { return inner_->SupportsDirectToDisplay(); }
    void BeginFrame() override { inner_->BeginFrame(); }
    FrameOutcome CheckDisplayStates(std::span<ImportedImage* const> images) const override {
      return inner_->CheckDisplayStates(images);
    }
    FrameOutcome PrepareForDirectToDisplay(std::span<ImportedImage* const> images) override {
      return inner_->PrepareForDirectToDisplay(images);
    }
    void PrepareForGpuComposition(std::span<ImportedImage* const> images) override {
      inner_->PrepareForGpuComposition(images);
    }
    void OnFrameCommitted(const FrameReport& report) override { inner_->OnFrameCommitted(report); }
    void OnDisplayConfigLatched(display::WireConfigStamp stamp) override {
      events_->push_back("importer_on_vsync");
      inner_->OnDisplayConfigLatched(stamp);
    }

   private:
    std::shared_ptr<EngineImageImporter> inner_;
    std::vector<std::string>* events_;
  };

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_.reset();
  display_compositor_ = std::make_shared<flatland::DisplayCompositor>(
      dispatcher(), coordinator_proxy_, renderer_,
      utils::CreateSysmemAllocatorClient(dispatcher(), "display_compositor_unittest"),
      std::make_shared<RecordingImageImporter>(image_importer_, &events),
      DisplayCompositorConfig{});

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {
      .dimensions = kResolution,
      .formats = {kPixelFormat},
      .max_layer_count = kMaxDisplayLayersCount,
  };
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  RenderData empty_render_data = {.display_id = kDisplayId, .layers = {}};
  const zx::time_monotonic t0 = async::Now(dispatcher());
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, t0, std::span<const RenderData>(&empty_render_data, 1), {}, {}, {},
                [&events](const scheduling::Timestamps&) { events.push_back("frame_presented"); }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);

  static constexpr display::WireConfigStamp kConfigStamp1(1);
  SendOnVsyncEventAt(kConfigStamp1, t0);
  EXPECT_THAT(events, testing::ElementsAre("frame_presented", "importer_on_vsync"));

  // Repeated-stamp early return must still forward to `image_importer_->OnVsync()`.
  SendOnVsyncEventAt(kConfigStamp1, t0 + zx::msec(16));
  EXPECT_THAT(events,
              testing::ElementsAre("frame_presented", "importer_on_vsync", "importer_on_vsync"));

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, OmittedLayerTracking_RecordsGpuOmissionsAndRecoversOnDirectFrames) {
  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  // Frame 1 falls back to GPU via a display-unsupported image; `MockRenderer::Render()` reports
  // 2 omitted layers for `kGpuImportFailed`.
  StubClientImage gpu_failed_stub = StubClientImage::MakeDisplayReady();
  ImageImportTestPeer::SetWord(*gpu_failed_stub.image, ImportWord{
                                                           .display = ImportState::kUnsupported,
                                                           .gpu = ImportState::kFailed,
                                                           .released = false,
                                                           .allocated = true,
                                                       });
  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        ASSERT_NE(render_args.omitted_layer_counts, nullptr);
        (*render_args.omitted_layer_counts)[OmittedLayerTracker::ReasonIndex(
            OmittedLayerReason::kGpuImportFailed)] += 2;
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  libsync::Completion frame1_commit_completion;
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&frame1_commit_completion](auto*, auto&) { frame1_commit_completion.Signal(); }));

  ResolvedLayer failed_layer = MakeImageLayer(gpu_failed_stub.image.get());
  RenderData gpu_render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&failed_layer, 1),
  };
  const zx::time_monotonic t_before = async::Now(dispatcher());
  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1),
                                             std::span<const RenderData>(&gpu_render_data, 1), {},
                                             {}, {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  const zx::time_monotonic t_after = async::Now(dispatcher());

  // Wait for frame 1's one-way CommitConfig to arrive on `display_coordinator_loop_` before
  // registering expectations for subsequent frames.
  frame1_commit_completion.Wait();
  testing::Mock::VerifyAndClearExpectations(mock_display_coordinator_.get());

  const OmittedLayerTracker& tracker = display_compositor_->omitted_layer_tracker();
  EXPECT_EQ(tracker.RecentFramesWithOmittedLayers(), 1u);
  EXPECT_EQ(tracker.RecentOmittedLayers(OmittedLayerReason::kGpuImportFailed), 2u);
  EXPECT_EQ(tracker.total_frames_with_omitted_layers(), 1u);
  EXPECT_EQ(tracker.TotalOmittedLayers(OmittedLayerReason::kGpuImportFailed), 2u);
  EXPECT_GE(tracker.last_omitted_frame_time(), t_before);
  EXPECT_LE(tracker.last_omitted_frame_time(), t_after);

  // Follow with `kWindowSize` clean direct-to-display frames so the 10-frame ring rotates clean.
  // `CoordinatorProxy` deduplicates unchanged draft state after the first empty-scene frame, so
  // layout/layer diff calls and `CheckConfig()` happen once while `CommitConfig()` runs every
  // frame.
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _))
      .Times(OmittedLayerTracker::kWindowSize)
      .WillRepeatedly(Return());

  RenderData direct_render_data = {.display_id = kDisplayId, .layers = {}};
  for (size_t i = 0; i < OmittedLayerTracker::kWindowSize; ++i) {
    const uint64_t frame_num = 2 + i;
    EXPECT_EQ(display_compositor_->RenderFrame(frame_num, zx::time_monotonic(frame_num),
                                               std::span<const RenderData>(&direct_render_data, 1),
                                               {}, {}, {}, [](const scheduling::Timestamps&) {}),
              DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  }
  EXPECT_EQ(tracker.RecentFramesWithOmittedLayers(), 0u);
  EXPECT_EQ(tracker.RecentOmittedLayers(OmittedLayerReason::kGpuImportFailed), 0u);
  EXPECT_EQ(tracker.TotalOmittedLayers(OmittedLayerReason::kGpuImportFailed), 2u);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, OmittedLayerTracking_AccumulatesCountsAcrossMultipleRenderPasses) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});

  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display1, kDisplayInfo);
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));
  display_compositor_->AddDisplay(&display2, kDisplayInfo, /*num_vmos=*/0,
                                  /*out_buffer_collection=*/nullptr);

  const ImageMetadata render_target1 = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  const ImageMetadata render_target2 = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId1, render_target1);
  AddSyntheticRenderTarget(kDisplayId2, render_target2);

  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).Times(2).WillRepeatedly(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target1, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        ASSERT_NE(render_args.omitted_layer_counts, nullptr);
        (*render_args.omitted_layer_counts)[OmittedLayerTracker::ReasonIndex(
            OmittedLayerReason::kGpuImportFailed)] += 2;
      }));
  EXPECT_CALL(*renderer_, Render(render_target2, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        ASSERT_NE(render_args.omitted_layer_counts, nullptr);
        (*render_args.omitted_layer_counts)[OmittedLayerTracker::ReasonIndex(
            OmittedLayerReason::kGpuImportFailed)] += 3;
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  std::array<RenderData, 2> render_data_list = {{
      {.display_id = kDisplayId1, .layers = {}},
      {.display_id = kDisplayId2, .layers = {}},
  }};
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), render_data_list, {}, {}, {},
                [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);

  const OmittedLayerTracker& tracker = display_compositor_->omitted_layer_tracker();
  EXPECT_EQ(tracker.RecentFramesWithOmittedLayers(), 1u);
  EXPECT_EQ(tracker.RecentOmittedLayers(OmittedLayerReason::kGpuImportFailed), 5u);
  EXPECT_EQ(tracker.TotalOmittedLayers(OmittedLayerReason::kGpuImportFailed), 5u);

  ClearSyntheticRenderTargets(kDisplayId1);
  ClearSyntheticRenderTargets(kDisplayId2);
  ExpectDisplayCleanup(/*num_displays=*/2);
}

TEST_F(DisplayCompositorTest, RenderFrame_ForceGpuCompositionReportsGpuForced) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  auto stub = StubClientImage::MakeDisplayReady();
  ResolvedLayer layer = MakeImageLayer(stub.image.get());
  RenderData render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&layer, 1),
  };

  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), std::span<const RenderData>(&render_data, 1), {}, {}, {},
                [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_gpu_forced"), 1u);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderFrame_FrameCounterOverlayReportsGpuForced) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0},
                    DisplayCompositorConfig{.enable_frame_counter_overlay = true});

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  auto stub = StubClientImage::MakeDisplayReady();
  ResolvedLayer layer = MakeImageLayer(stub.image.get());
  RenderData render_data = {
      .display_id = kDisplayId,
      .layers = std::span<const ResolvedLayer>(&layer, 1),
  };

  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillRepeatedly(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        EXPECT_TRUE(render_args.damage_rects.empty());
        EXPECT_EQ(render_args.display_frame_number, 1u);
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        render_args.release_fences[1].signal(0, ZX_EVENT_SIGNALED);
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(2).WillRepeatedly(Return());

  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1),
                                             std::span<const RenderData>(&render_data, 1), {}, {},
                                             {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_gpu_forced"), 1u);
  PumpLoops();

  // Frame 2: identical scene with debug overlay active must still render full-frame (not skip).
  EXPECT_CALL(*renderer_, Render(render_target, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        EXPECT_TRUE(render_args.damage_rects.empty());
        EXPECT_EQ(render_args.display_frame_number, 2u);
      }));
  EXPECT_EQ(display_compositor_->RenderFrame(2, zx::time_monotonic(2),
                                             std::span<const RenderData>(&render_data, 1), {}, {},
                                             {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(ReadImageImporterUintProperty("frames_gpu_forced"), 2u);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderFrame_GpuPathReportsConfigStampAndVsyncInterval) {
  RebuildCompositor(ImageImporterImpl::Config{
      .never_shown_imports = NeverShownImports::kWhenFree,
      .worker_pool_size = 0,
  });

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  const ImageMetadata render_target = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kResolution.x,
      .height = kResolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId, render_target);

  auto vsync_timing = std::make_shared<scheduling::VsyncTiming>();
  for (int i = 0; i < 5; ++i) {
    vsync_timing->AddVsyncInterval(zx::sec(10));
  }
  SetDisplayVsyncTiming(kDisplayId, vsync_timing);

  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillOnce(Return(false));
  EXPECT_CALL(*renderer_, Render(render_target, _, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  // Pass `t0 - 1s` as `presentation_time` with a 10s `vsync_interval`, so the undisplayed-frame
  // deferral deadline (`presentation_time + vsync_interval`) stays in the future only when
  // `vsync_interval > 0` and the GPU path reports a valid `config_stamp`.
  RenderData empty_render_data = {.display_id = kDisplayId, .layers = {}};
  const zx::time_monotonic t0 = async::Now(dispatcher());
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, t0 - zx::sec(1), std::span<const RenderData>(&empty_render_data, 1), {}, {}, {},
                [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  image_importer_->OnCpuWorkDone();

  const auto kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/1);
  ImageMetadata metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  EXPECT_CALL(*renderer_, CreateGpuImage(metadata, _, _))
      .WillRepeatedly(
          [](const ImageMetadata&, Renderer::GpuCollection&,
             uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
            return fit::ok(std::make_unique<DummyGpuImage>());
          });
  auto deferred_image = ImportClientImageForTest(metadata);
  PumpLoops();
  EXPECT_EQ(deferred_image->display_state(), ImportState::kQueued);

  // Vsync at the stamp committed on the GPU path (`kConfigStamp1`) ends the deferral and
  // dispatches the display import.
  static constexpr display::WireConfigStamp kConfigStamp1(1);
  ExpectDisplayImportAndRelease(display::ToDisplayFidlBufferCollectionId(kCollectionId),
                                /*buffer_index=*/0, metadata.identifier.ToFidl());
  SendOnVsyncEventAt(kConfigStamp1, t0);
  PumpLoops();
  EXPECT_EQ(deferred_image->display_state(), ImportState::kReady);

  ClearSyntheticRenderTargets(kDisplayId);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderFrame_DirectToDisplayReportsConfigStampAndVsyncInterval) {
  RebuildCompositor(ImageImporterImpl::Config{
      .never_shown_imports = NeverShownImports::kWhenFree,
      .worker_pool_size = 0,
  });

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);
  AddDisplayWithExpectations(&display, kDisplayInfo);

  auto vsync_timing = std::make_shared<scheduling::VsyncTiming>();
  for (int i = 0; i < 5; ++i) {
    vsync_timing->AddVsyncInterval(zx::sec(10));
  }
  SetDisplayVsyncTiming(kDisplayId, vsync_timing);

  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  // Pass `t0 - 1s` as `presentation_time` with a 10s `vsync_interval` so `OnFrameCommitted()`
  // starts undisplayed-frame deferral only when D2D populates `config_stamp`,
  // `target_presentation_time`, and `vsync_interval`.
  RenderData empty_render_data = {.display_id = kDisplayId, .layers = {}};
  const zx::time_monotonic t0 = async::Now(dispatcher());
  EXPECT_EQ(display_compositor_->RenderFrame(1, t0 - zx::sec(1),
                                             std::span<const RenderData>(&empty_render_data, 1), {},
                                             {}, {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  image_importer_->OnCpuWorkDone();

  const auto kCollectionId = allocation::GenerateUniqueBufferCollectionId();
  ImportClientCollectionForTest(kCollectionId, /*display_capable=*/true, /*buffer_count=*/1);
  ImageMetadata metadata = {
      .collection_id = kCollectionId,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 128,
      .height = 256,
  };
  EXPECT_CALL(*renderer_, CreateGpuImage(metadata, _, _))
      .WillRepeatedly(
          [](const ImageMetadata&, Renderer::GpuCollection&,
             uint64_t) -> fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> {
            return fit::ok(std::make_unique<DummyGpuImage>());
          });
  auto deferred_image = ImportClientImageForTest(metadata);
  PumpLoops();
  EXPECT_EQ(deferred_image->display_state(), ImportState::kQueued);

  // Vsync at the stamp committed on the D2D path (`kConfigStamp1`) ends the deferral and
  // dispatches the display import.
  static constexpr display::WireConfigStamp kConfigStamp1(1);
  ExpectDisplayImportAndRelease(display::ToDisplayFidlBufferCollectionId(kCollectionId),
                                /*buffer_index=*/0, metadata.identifier.ToFidl());
  SendOnVsyncEventAt(kConfigStamp1, t0);
  PumpLoops();
  EXPECT_EQ(deferred_image->display_state(), ImportState::kReady);

  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest,
       TryDirectToDisplay_SecondDisplayExceedsLayerLimitSkipsStagingFirstDisplay) {
  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo1 = {kResolution, {kPixelFormat}, /*max_layer_count=*/2};
  const DisplayInfo kDisplayInfo2 = {kResolution, {kPixelFormat}, /*max_layer_count=*/1};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            /*max_layer_count=*/2);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            /*max_layer_count=*/1);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(5)  // (2 + 1) + (1 + 1)
      .WillRepeatedly(testing::Invoke(
          [&next_layer](
              fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView req,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(req->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).Times(2);
  display_compositor_->AddDisplay(&display1, kDisplayInfo1, /*num_vmos=*/0,
                                  /*out_buffer_collection=*/nullptr);
  display_compositor_->AddDisplay(&display2, kDisplayInfo2, /*num_vmos=*/0,
                                  /*out_buffer_collection=*/nullptr);

  auto stub1 = StubClientImage::MakeDisplayReady();
  auto stub2 = StubClientImage::MakeDisplayReady();
  auto stub3 = StubClientImage::MakeDisplayReady();

  std::array display1_layers = {MakeImageLayer(stub1.image.get())};
  std::array display2_layers = {MakeImageLayer(stub2.image.get()),
                                MakeImageLayer(stub3.image.get())};
  std::array<RenderData, 2> render_data_list = {{
      {.display_id = kDisplayId1, .layers = display1_layers},
      {.display_id = kDisplayId2, .layers = display2_layers},
  }};

  // Display 2 exceeds its 1-layer hardware limit, so the capacity pre-pass must reject before
  // staging layers on display 1.
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(0);
  EXPECT_FALSE(TryDirectToDisplay(render_data_list));

  for (uint64_t i = 1; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, RenderScheduledFrameWithVerboseLogging) {
#ifdef NDEBUG
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  GTEST_SKIP() << "Flatland verbose logging is compiled out in release builds.";
#else
  const auto prev_severity = fuchsia_logging::GetMinLogSeverity();
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Trace)
      .DisableInterestListener()
      .BuildAndInitialize();
  struct RestoreSeverity {
    fuchsia_logging::RawLogSeverity severity;
    ~RestoreSeverity() {
      fuchsia_logging::LogSettingsBuilder()
          .WithMinLogSeverity(severity)
          .DisableInterestListener()
          .BuildAndInitialize();
    }
  } restore{prev_severity};

  ASSERT_TRUE(utils::IsFlatlandVerboseLoggingEnabled());

  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());

  flatland::Engine engine(display_compositor_, flatland_presenter, uber_struct_system, link_system,
                          inspect::Node(),
                          /*get_root_transform=*/[] -> std::optional<flatland::TransformHandle> {
                            return std::nullopt;
                          });

  const display::DisplayId kDisplayId(1);
  glm::uvec2 resolution(1024, 768);
  auto display =
      std::make_shared<display::Display>(display::WireDisplayId{.value = kDisplayId.value()},
                                         resolution.x, resolution.y, kMaxDisplayLayersCount);

  next_layer_id_ = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());

  engine.AddDisplay(*display, /*num_vmos=*/0);
  RunLoopUntilIdle();

  const auto session_id = scheduling::GetNextSessionId();
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto uber_struct_queue = uber_struct_system->AllocateQueueForSession(session_id);
  auto flatland_display = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(server_end),
      session_id, display, /*destroy_display_function=*/[] {}, flatland_presenter, link_system,
      uber_struct_queue);

  const flatland::TransformHandle root = flatland_display->root_transform();
  const flatland::TransformHandle child(root.GetInstanceId(), root.GetTransformId() + 1);
  auto uber_struct = std::make_unique<flatland::UberStruct>();
  uber_struct->local_topology = {
      {.handle = root, .child_count = 1},
      {.handle = child, .child_count = 0},
  };
  uber_struct_queue->Push(/*present_id=*/1, std::move(uber_struct),
                          /*recompute_view_tree=*/false, /*recompute_scene_state=*/true);
  uber_struct_system->ForceUpdateAllSessions();

  bool callback_called = false;
  engine.RenderScheduledFrame(
      /*frame_number=*/1, /*presentation_time=*/zx::time(1000), flatland_display.get(),
      [&callback_called](const scheduling::Timestamps&) { callback_called = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(callback_called);

  ExpectDisplayCleanup();
#endif
}

TEST_F(DisplayCompositorTest, MultiDisplayOnVsyncDirectToDisplayAndHeadOfLineOrdering) {
  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).Times(2);
  display_compositor_->AddDisplay(&display1, kDisplayInfo, /*num_vmos=*/0, nullptr);
  display_compositor_->AddDisplay(&display2, kDisplayInfo, /*num_vmos=*/0, nullptr);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(3).WillRepeatedly(Return());

  auto stub1 = StubClientImage::MakeDisplayReady();
  auto stub2 = StubClientImage::MakeDisplayReady();
  std::array d1_layers = {MakeImageLayer(stub1.image.get())};
  std::array d2_layers = {MakeImageLayer(stub2.image.get())};
  std::array<RenderData, 2> two_display_data = {{
      {.display_id = kDisplayId1, .layers = d1_layers},
      {.display_id = kDisplayId2, .layers = d2_layers},
  }};

  // Frame 1's release fences signal immediately (no previous frame is on screen); frame 2's
  // release fences retire frame 1's buffers once frame 2 is presented on both displays.
  zx::event frame2_release_fence = utils::CreateEvent();
  zx::event frame2_release_fence_copy;
  ASSERT_EQ(frame2_release_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &frame2_release_fence_copy),
            ZX_OK);
  std::vector<zx::event> frame2_fences;
  frame2_fences.push_back(std::move(frame2_release_fence));

  bool frame1_presented = false;
  bool frame2_presented = false;
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), two_display_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { frame1_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), two_display_data, std::move(frame2_fences), {}, {},
                [&](const scheduling::Timestamps&) { frame2_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 2u);

  // Unknown display VSync is ignored without altering pending configs.
  SendOnVsyncEvent(display::DisplayId(99), display::WireConfigStamp(2));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 2u);

  // Uncommitted future stamp is rejected.
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(99));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 2u);

  // Head-of-line ordering: display 2 acknowledging stamp 2 before display 1 acknowledges stamp 1
  // leaves both frames pending with callbacks and release fences unsignaled.
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(2));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 2u);
  EXPECT_FALSE(frame1_presented);
  EXPECT_FALSE(frame2_presented);
  EXPECT_FALSE(utils::IsEventSignalled(frame2_release_fence_copy, ZX_EVENT_SIGNALED));

  // Repeated and older stamps on display 2 early-exit monotonically.
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(2));
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(1));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 2u);

  // Display 1 acknowledging stamp 1 retires frame 1 only.
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(1));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 1u);
  EXPECT_TRUE(frame1_presented);
  EXPECT_FALSE(frame2_presented);
  EXPECT_FALSE(utils::IsEventSignalled(frame2_release_fence_copy, ZX_EVENT_SIGNALED));

  // Display 1 acknowledging stamp 2 is not dropped by display 2's `last_presented_config_stamp`
  // and retires frame 2, signaling frame 2's release fence.
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(2));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);
  EXPECT_TRUE(frame2_presented);
  EXPECT_TRUE(utils::IsEventSignalled(frame2_release_fence_copy, ZX_EVENT_SIGNALED));

  // Subset-display frame 3 (stamp 3) rendered for display 1 only.
  bool frame3_presented = false;
  std::array<RenderData, 1> d1_only_data = {{
      {.display_id = kDisplayId1, .layers = d1_layers},
  }};
  EXPECT_EQ(display_compositor_->RenderFrame(
                3, zx::time_monotonic(3), d1_only_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { frame3_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);

  // Display 1 retires and erases stamp 3; display 2 subsequently reporting stamp 3 is accepted
  // cleanly without error.
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(3));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);
  EXPECT_TRUE(frame3_presented);
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(3));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  for (uint64_t i = 1; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, MultiDisplayOnVsyncGpuComposition) {
  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).Times(2);
  display_compositor_->AddDisplay(&display1, kDisplayInfo, /*num_vmos=*/0, nullptr);
  display_compositor_->AddDisplay(&display2, kDisplayInfo, /*num_vmos=*/0, nullptr);

  AddSyntheticRenderTarget(kDisplayId1,
                           {.collection_id = allocation::GenerateUniqueBufferCollectionId(),
                            .identifier = allocation::GenerateUniqueImageId(),
                            .vmo_index = 0,
                            .width = kResolution.x,
                            .height = kResolution.y});
  AddSyntheticRenderTarget(kDisplayId2,
                           {.collection_id = allocation::GenerateUniqueBufferCollectionId(),
                            .identifier = allocation::GenerateUniqueImageId(),
                            .vmo_index = 0,
                            .width = kResolution.x,
                            .height = kResolution.y});

  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillRepeatedly(Return(false));
  EXPECT_CALL(*renderer_, Render(_, _, _))
      .Times(2)
      .WillRepeatedly(
          testing::Invoke([](const allocation::ImageMetadata&, std::span<const ResolvedLayer>,
                             const Renderer::RenderArgs& render_args) {
            for (const auto& fence : render_args.release_fences) {
              fence.signal(0, ZX_EVENT_SIGNALED);
            }
          }));
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  std::array<RenderData, 2> two_display_data = {{
      {.display_id = kDisplayId1, .layers = {}},
      {.display_id = kDisplayId2, .layers = {}},
  }};
  bool presented = false;
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), two_display_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { presented = true; },
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);

  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(1));
  RunLoopUntilIdle();
  EXPECT_EQ(GetPendingApplyConfigs().size(), 1u);
  EXPECT_FALSE(presented);

  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(1));
  RunLoopUntilIdle();
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);
  EXPECT_TRUE(presented);

  ClearSyntheticRenderTargets(kDisplayId1);
  ClearSyntheticRenderTargets(kDisplayId2);
  for (uint64_t i = 1; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, MultiDisplaySetDisplayPowerModePartialAndWakeWhileOtherDark) {
  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).Times(2);
  display_compositor_->AddDisplay(&display1, kDisplayInfo, /*num_vmos=*/0, nullptr);
  display_compositor_->AddDisplay(&display2, kDisplayInfo, /*num_vmos=*/0, nullptr);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).WillRepeatedly(Return());

  auto stub1 = StubClientImage::MakeDisplayReady();
  auto stub2 = StubClientImage::MakeDisplayReady();
  std::array d1_layers = {MakeImageLayer(stub1.image.get())};
  std::array d2_layers = {MakeImageLayer(stub2.image.get())};
  std::array<RenderData, 2> two_display_data = {{
      {.display_id = kDisplayId1, .layers = d1_layers},
      {.display_id = kDisplayId2, .layers = d2_layers},
  }};

  // Frame 1 (stamp 1) on both displays.
  bool frame1_presented = false;
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), two_display_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { frame1_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);

  // Power off display 1 (commits unqueued black config stamp 2). Frame 1 stays pending for display
  // 2 with callback unsignaled.
  FlushCoordinatorLoop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId1, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId1));
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId2));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 1u);
  EXPECT_FALSE(frame1_presented);

  // Display 2 reporting the newer black-config stamp 2 retires frame 1 cleanly.
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(2));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);
  EXPECT_TRUE(frame1_presented);

  // Frame 2 (stamp 3) renders on display 2 while display 1 is dark.
  bool frame2_presented = false;
  std::array<RenderData, 1> d2_only_data = {{
      {.display_id = kDisplayId2, .layers = d2_layers},
  }};
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), d2_only_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { frame2_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);

  // Power off display 2 (all displays dark, commits black config stamp 4 directly). Pending
  // configs are flushed and empty.
  FlushCoordinatorLoop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId2, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId2));
  EXPECT_TRUE(frame2_presented);
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);

  // Wake display 1 while display 2 stays dark; display 1 must render and retire frame 3 (stamp 5)
  // without being blocked behind display 2.
  FlushCoordinatorLoop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOn, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId1, fuchsia_hardware_display_types::PowerMode::kOn),
            ZX_OK);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId1));
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId2));

  bool frame3_presented = false;
  std::array<RenderData, 1> d1_only_data = {{
      {.display_id = kDisplayId1, .layers = d1_layers},
  }};
  EXPECT_EQ(display_compositor_->RenderFrame(
                3, zx::time_monotonic(3), d1_only_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { frame3_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);
  EXPECT_FALSE(frame3_presented);

  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(5));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);
  EXPECT_TRUE(frame3_presented);

  for (uint64_t i = 1; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, SetDisplayPowerModeBlackConfigFailurePreservesUpdatedDisplayMode) {
  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);

  AddDisplayWithExpectations(&display, kDisplayInfo);

  // Reject `CheckConfig()` during power-off so committing the black config fails.
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kUnsupportedConfig);
      }))
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  EXPECT_TRUE(display_compositor_->IsDisplayDark(kDisplayId));

  // Waking and rendering the next frame must still send `SetDisplayMode()` because
  // `updated_display_mode` was preserved when the black config failed.
  FlushCoordinatorLoop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOn, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId, fuchsia_hardware_display_types::PowerMode::kOn),
            ZX_OK);

  auto stub = StubClientImage::MakeDisplayReady();
  std::array layers = {MakeImageLayer(stub.image.get())};
  std::array<RenderData, 1> data = {{
      {.display_id = kDisplayId, .layers = layers},
  }};
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());

  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1), data, {}, {}, {},
                                             [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);

  for (uint64_t i = 1; i <= kMaxDisplayLayersCount + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
}

TEST_F(DisplayCompositorTest,
       MultiDisplayPowerOffDirectScanoutBesideUnrenderedDisplaySignalsSkipFrameImmediately) {
  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).Times(2);
  display_compositor_->AddDisplay(&display1, kDisplayInfo, /*num_vmos=*/0, nullptr);
  display_compositor_->AddDisplay(&display2, kDisplayInfo, /*num_vmos=*/0, nullptr);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).WillRepeatedly(Return());

  auto stub1 = StubClientImage::MakeDisplayReady();
  std::array d1_layers = {MakeImageLayer(stub1.image.get())};
  std::array<RenderData, 1> d1_only_data = {{
      {.display_id = kDisplayId1, .layers = d1_layers},
  }};
  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1), d1_only_data, {}, {}, {},
                                             [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(1));

  // Power off display 1 while display 2 remains active and unrendered. No active display holds
  // direct-scanout content, so `SkipFrame()` must signal release fences immediately.
  FlushCoordinatorLoop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId1, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);

  zx::event skip_fence = utils::CreateEvent();
  zx::event skip_fence_copy;
  ASSERT_EQ(skip_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &skip_fence_copy), ZX_OK);
  std::vector<zx::event> skip_fences;
  skip_fences.push_back(std::move(skip_fence));
  bool skip_callback = false;
  display_compositor_->SkipFrame(2, std::move(skip_fences), {}, {},
                                 [&](const scheduling::Timestamps&) { skip_callback = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(skip_callback);
  EXPECT_TRUE(utils::IsEventSignalled(skip_fence_copy, ZX_EVENT_SIGNALED));

  for (uint64_t i = 1; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, RemoveDisplayCleanupAndPendingRetirement) {
  std::unique_ptr<FakeRenderTargetSysmem> fake_rt_sysmem;
  auto [sysmem_client_end, sysmem_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
  {
    libsync::Completion bound;
    async::PostTask(display_coordinator_loop_.dispatcher(),
                    [&, server_end = std::move(sysmem_server_end)]() mutable {
                      fake_rt_sysmem = std::make_unique<FakeRenderTargetSysmem>(
                          display_coordinator_loop_.dispatcher());
                      fake_rt_sysmem->Bind(std::move(server_end));
                      bound.Signal();
                    });
    bound.Wait();
  }
  fidl::WireClient<fuchsia_sysmem2::Allocator> fake_sysmem_client(std::move(sysmem_client_end),
                                                                  dispatcher());

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_ = std::make_shared<flatland::DisplayCompositor>(
      dispatcher(), coordinator_proxy_, renderer_, std::move(fake_sysmem_client), image_importer_,
      DisplayCompositorConfig{});

  // Removing an unknown display is a no-op.
  display_compositor_->RemoveDisplay(display::DisplayId(999));

  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .Times(2)
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*renderer_, SupportsRenderInProtected()).WillOnce(Return(true));
  EXPECT_CALL(*renderer_, ImportBufferCollection(_, _, _, BufferCollectionUsage::kRenderTarget, _))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_display_coordinator_, ImportBufferCollection(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorImportBufferCollectionRequest*,
             MockDisplayCoordinator::ImportBufferCollectionCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, SetBufferCollectionConstraints(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorSetBufferCollectionConstraintsRequest*,
             MockDisplayCoordinator::SetBufferCollectionConstraintsCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ImportBufferImage(_, BufferCollectionUsage::kRenderTarget))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _))
      .Times(2)
      .WillRepeatedly(
          testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                             MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, ImportEvent(_, _)).Times(1).WillOnce(Return());

  EXPECT_TRUE(RunPromise(display_compositor_->AddDisplay(&display1, kDisplayInfo, /*num_vmos=*/1,
                                                         /*out_info=*/nullptr)));
  EXPECT_TRUE(RunPromise(display_compositor_->AddDisplay(&display2, kDisplayInfo, /*num_vmos=*/0,
                                                         /*out_info=*/nullptr)));

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).WillRepeatedly(Return());

  // Frame 1: display 1 renders a direct-scanout image, display 2 renders an empty scene.
  auto stub1 = StubClientImage::MakeDisplayReady();
  std::array d1_layers = {MakeImageLayer(stub1.image.get())};
  std::array<RenderData, 2> two_display_data = {{
      {.display_id = kDisplayId1, .layers = d1_layers},
      {.display_id = kDisplayId2, .layers = {}},
  }};
  bool frame1_presented = false;
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), two_display_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { frame1_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);

  // Removing display 1 cleans up its layers, wait event, and both normal & protected render
  // targets on coordinator and renderer, while leaving frame 1 pending on display 2.
  FlushCoordinatorLoop();
  for (uint64_t i = 1; i <= kMaxDisplayLayersCount + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, ReleaseEvent(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, ReleaseImage(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferImage(_)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, ReleaseBufferCollection(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferCollection(_, BufferCollectionUsage::kRenderTarget))
      .Times(2)
      .WillRepeatedly(Return());

  display_compositor_->RemoveDisplay(kDisplayId1);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId1, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_ERR_NOT_FOUND);
  EXPECT_FALSE(display_compositor_->IsDisplayDark(kDisplayId1));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 1u);
  EXPECT_FALSE(frame1_presented);

  // Display 2 VSync now retires frame 1.
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(1));
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);
  EXPECT_TRUE(frame1_presented);

  // Frame 2: direct-scanout image on display 2 (the sole remaining display), then remove display 2
  // before VSync. Pending configs and ReleaseFenceManager must flush immediately, and a subsequent
  // `SkipFrame()` must signal release fences immediately.
  auto stub2 = StubClientImage::MakeDisplayReady();
  std::array d2_layers = {MakeImageLayer(stub2.image.get())};
  std::array<RenderData, 1> d2_only_data = {{
      {.display_id = kDisplayId2, .layers = d2_layers},
  }};
  bool frame2_presented = false;
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), d2_only_data, {}, {}, {},
                [&](const scheduling::Timestamps&) { frame2_presented = true; }),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);

  FlushCoordinatorLoop();
  for (uint64_t i = kMaxDisplayLayersCount + 2; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  display_compositor_->RemoveDisplay(kDisplayId2);
  EXPECT_EQ(GetPendingApplyConfigs().size(), 0u);
  EXPECT_TRUE(frame2_presented);

  zx::event skip_fence = utils::CreateEvent();
  zx::event skip_fence_copy;
  ASSERT_EQ(skip_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &skip_fence_copy), ZX_OK);
  std::vector<zx::event> skip_fences;
  skip_fences.push_back(std::move(skip_fence));
  bool skip_callback = false;
  display_compositor_->SkipFrame(3, std::move(skip_fences), {}, {},
                                 [&](const scheduling::Timestamps&) { skip_callback = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(skip_callback);
  EXPECT_TRUE(utils::IsEventSignalled(skip_fence_copy, ZX_EVENT_SIGNALED));

  // `~DisplayCompositor()` must not double-destroy already removed displays.
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_.reset();
  FlushCoordinatorLoop();

  libsync::Completion destroyed;
  async::PostTask(display_coordinator_loop_.dispatcher(), [&]() {
    fake_rt_sysmem.reset();
    destroyed.Signal();
  });
  destroyed.Wait();
}

TEST_F(DisplayCompositorTest,
       RemoveDisplayDuringInFlightAddDisplayReleasesLateTargetsWithoutWaitEvents) {
  std::unique_ptr<FakeRenderTargetSysmem> fake_rt_sysmem;
  auto [sysmem_client_end, sysmem_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
  {
    libsync::Completion bound;
    async::PostTask(display_coordinator_loop_.dispatcher(),
                    [&, server_end = std::move(sysmem_server_end)]() mutable {
                      fake_rt_sysmem = std::make_unique<FakeRenderTargetSysmem>(
                          display_coordinator_loop_.dispatcher());
                      fake_rt_sysmem->Bind(std::move(server_end));
                      bound.Signal();
                    });
    bound.Wait();
  }
  fidl::WireClient<fuchsia_sysmem2::Allocator> fake_sysmem_client(std::move(sysmem_client_end),
                                                                  dispatcher());

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_ = std::make_shared<flatland::DisplayCompositor>(
      dispatcher(), coordinator_proxy_, renderer_, std::move(fake_sysmem_client), image_importer_,
      DisplayCompositorConfig{});

  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display({kDisplayId.ToFidl()}, kResolution.x, kResolution.y,
                           kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).WillOnce(Return(kPixelFormat));
  EXPECT_CALL(*renderer_, SupportsRenderInProtected()).WillOnce(Return(true));

  fpromise::bridge<> normal_bridge;
  fpromise::bridge<> protected_bridge;
  EXPECT_CALL(*renderer_, ImportBufferCollection(_, _, _, BufferCollectionUsage::kRenderTarget, _))
      .WillOnce(testing::Invoke(
          [&](allocation::GlobalBufferCollectionId, fidl::WireClient<fuchsia_sysmem2::Allocator>&,
              fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>, BufferCollectionUsage,
              std::optional<fuchsia_math::SizeU>) { return normal_bridge.consumer.promise(); }))
      .WillOnce(testing::Invoke(
          [&](allocation::GlobalBufferCollectionId, fidl::WireClient<fuchsia_sysmem2::Allocator>&,
              fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>, BufferCollectionUsage,
              std::optional<fuchsia_math::SizeU>) { return protected_bridge.consumer.promise(); }));

  auto add_promise =
      display_compositor_->AddDisplay(&display, kDisplayInfo, /*num_vmos=*/1, nullptr);

  // Remove the display before the sysmem / renderer import promises resolve.
  FlushCoordinatorLoop();
  for (uint64_t i = 1; i <= kMaxDisplayLayersCount + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  display_compositor_->RemoveDisplay(kDisplayId);

  // When the in-flight promises complete, the late-allocated images and collections must be
  // released immediately on both coordinator and renderer without importing wait events.
  EXPECT_CALL(*mock_display_coordinator_, ImportBufferCollection(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorImportBufferCollectionRequest*,
             MockDisplayCoordinator::ImportBufferCollectionCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, SetBufferCollectionConstraints(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorSetBufferCollectionConstraintsRequest*,
             MockDisplayCoordinator::SetBufferCollectionConstraintsCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ImportBufferImage(_, BufferCollectionUsage::kRenderTarget))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _))
      .Times(2)
      .WillRepeatedly(
          testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                             MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, ImportEvent(_, _)).Times(0);
  EXPECT_CALL(*mock_display_coordinator_, ReleaseImage(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferImage(_)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, ReleaseBufferCollection(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferCollection(_, BufferCollectionUsage::kRenderTarget))
      .Times(2)
      .WillRepeatedly(Return());

  normal_bridge.completer.complete_ok();
  protected_bridge.completer.complete_ok();
  EXPECT_TRUE(RunPromise(std::move(add_promise)));

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_.reset();
  FlushCoordinatorLoop();

  libsync::Completion destroyed;
  async::PostTask(display_coordinator_loop_.dispatcher(), [&]() {
    fake_rt_sysmem.reset();
    destroyed.Signal();
  });
  destroyed.Wait();
}

TEST_F(DisplayCompositorTest, PerDisplayColorConversionStateMachine) {
  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display1({kDisplayId1.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);
  display::Display display2({kDisplayId2.ToFidl()}, kResolution.x, kResolution.y,
                            kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_)).Times(2);
  display_compositor_->AddDisplay(&display1, kDisplayInfo, /*num_vmos=*/0, nullptr);
  display_compositor_->AddDisplay(&display2, kDisplayInfo, /*num_vmos=*/0, nullptr);

  AddSyntheticRenderTarget(kDisplayId1,
                           {.collection_id = allocation::GenerateUniqueBufferCollectionId(),
                            .identifier = allocation::GenerateUniqueImageId(),
                            .vmo_index = 0,
                            .width = kResolution.x,
                            .height = kResolution.y});
  AddSyntheticRenderTarget(kDisplayId2,
                           {.collection_id = allocation::GenerateUniqueBufferCollectionId(),
                            .identifier = allocation::GenerateUniqueImageId(),
                            .vmo_index = 0,
                            .width = kResolution.x,
                            .height = kResolution.y});

  const fidl::Array<float, 9> kCoeffs = {0.5f, 0.f, 0.f, 0.f, 1.f, 0.f, 0.f, 0.f, 1.f};
  const fidl::Array<float, 3> kPreoffsets = {0.1f, 0.f, 0.f};
  const fidl::Array<float, 3> kPostoffsets = {0.f, 0.f, 0.f};
  EXPECT_CALL(*renderer_, SetColorConversionValues(_, _, _)).Times(1).WillOnce(Return());
  display_compositor_->SetColorConversionValues(kCoeffs, kPreoffsets, kPostoffsets);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).WillRepeatedly(Return());

  auto stub1 = StubClientImage::MakeDisplayReady();
  auto stub2 = StubClientImage::MakeDisplayReady();
  std::array d1_layers = {MakeImageLayer(stub1.image.get())};
  std::array d2_layers = {MakeImageLayer(stub2.image.get())};

  // Frame 1: direct-to-display on display 1 applies hardware CC on display 1 only.
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayColorConversion(
          MatchRequestField(SetDisplayColorConversion, display_id, Eq(kDisplayId1.ToFidl())), _))
      .Times(1)
      .WillOnce(Return());
  std::array<RenderData, 1> d1_only = {{{.display_id = kDisplayId1, .layers = d1_layers}}};
  EXPECT_EQ(display_compositor_->RenderFrame(1, zx::time_monotonic(1), d1_only, {}, {}, {},
                                             [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);

  // Frame 2: direct-to-display on display 2 must still apply hardware CC on display 2.
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayColorConversion(
          MatchRequestField(SetDisplayColorConversion, display_id, Eq(kDisplayId2.ToFidl())), _))
      .Times(1)
      .WillOnce(Return());
  std::array<RenderData, 1> d2_only = {{{.display_id = kDisplayId2, .layers = d2_layers}}};
  EXPECT_EQ(display_compositor_->RenderFrame(2, zx::time_monotonic(2), d2_only, {}, {}, {},
                                             [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);

  // Frame 3: updating CC values and falling back to GPU composition on both displays must clear
  // the previously applied hardware CC on BOTH displays.
  const fidl::Array<float, 9> kUpdatedCoeffs = {0.25f, 0.f, 0.f, 0.f, 1.f, 0.f, 0.f, 0.f, 1.f};
  EXPECT_CALL(*renderer_, SetColorConversionValues(_, _, _)).Times(1).WillOnce(Return());
  display_compositor_->SetColorConversionValues(kUpdatedCoeffs, kPreoffsets, kPostoffsets);
  EXPECT_CALL(*renderer_, RequiresRenderInProtected(_)).WillRepeatedly(Return(false));
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayColorConversion(
          MatchRequestField(SetDisplayColorConversion, display_id, Eq(kDisplayId1.ToFidl())), _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayColorConversion(
          MatchRequestField(SetDisplayColorConversion, display_id, Eq(kDisplayId2.ToFidl())), _))
      .Times(1)
      .WillOnce(Return());
  std::array<RenderData, 2> both_displays = {{
      {.display_id = kDisplayId1, .layers = {}},
      {.display_id = kDisplayId2, .layers = {}},
  }};
  EXPECT_EQ(
      display_compositor_->RenderFrame(
          3, zx::time_monotonic(3), both_displays, {}, {}, {}, [](const scheduling::Timestamps&) {},
          DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
      DisplayCompositor::RenderFrameResult::kGpuComposition);

  ClearSyntheticRenderTargets(kDisplayId1);
  ClearSyntheticRenderTargets(kDisplayId2);
  for (uint64_t i = 1; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, EngineMultiDisplayRenderTransitionsAndOrphanClear) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());
  flatland::Engine engine(
      display_compositor_, flatland_presenter, uber_struct_system, link_system, inspect::Node(),
      []() -> std::optional<flatland::TransformHandle> { return std::nullopt; });

  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  const glm::uvec2 kResolution(1024, 768);
  auto display1 = std::make_shared<display::Display>(kDisplayId1.ToFidl(), kResolution.x,
                                                     kResolution.y, kMaxDisplayLayersCount);
  auto display2 = std::make_shared<display::Display>(kDisplayId2.ToFidl(), kResolution.x,
                                                     kResolution.y, kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .Times(2)
      .WillRepeatedly(Return(kPixelFormat));

  engine.AddDisplay(*display1, /*num_vmos=*/0);
  RunLoopUntilIdle();

  auto make_display_session = [&](std::shared_ptr<display::Display> hw_disp) {
    const auto sid = uber_struct_system->GetNextInstanceId();
    auto [c, s] = fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
    auto queue = uber_struct_system->AllocateQueueForSession(sid);
    auto fd = FlatlandDisplay::New(
        std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(s), sid,
        std::move(hw_disp), [] {}, flatland_presenter, link_system, queue);
    return std::make_tuple(sid, std::move(c), std::move(queue), std::move(fd));
  };

  auto push_image_layer = [&](scheduling::SessionId sid,
                              const std::shared_ptr<UberStructSystem::UberStructQueue>& queue,
                              TransformHandle root, uint64_t present_id,
                              const std::shared_ptr<ImportedImage>& image, bool recompute_scene) {
    auto us = std::make_unique<flatland::UberStruct>();
    us->local_topology = {{root, 0}};
    if (image) {
      flatland::LayerHandle lh(sid, 1);
      us->layer_stacks[root] = std::pmr::vector<flatland::LayerHandle>({lh}, us->resource());
      flatland::UberStructLayer layer;
      layer.common.display_rect = types::Rectangle::From(
          types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
      layer.content = flatland::UberStructLayer::ImageModeProperties{
          .sample_rect =
              types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                      types::Extent2F({.width = 100.f, .height = 100.f})),
          .image_id = image->metadata().identifier,
          .image_width = 100,
          .image_height = 100,
          .image = image,
      };
      us->layers[lh] = layer;
    }
    queue->Push(present_id, std::move(us), /*recompute_view_tree=*/true,
                /*recompute_scene_state=*/recompute_scene);
    uber_struct_system->ForceUpdateAllSessions();
  };

  auto [sid1, c1, queue1, fd1] = make_display_session(display1);
  auto [sid2, c2, queue2, fd2] = make_display_session(display2);
  auto stub1 = StubClientImage::MakeDisplayReady();
  auto stub1b = StubClientImage::MakeDisplayReady();
  auto stub2 = StubClientImage::MakeDisplayReady();

  // Import stub2's image into CoordinatorProxy so releasing it after Frame 7 exercises
  // CoordinatorProxy::ReleaseImage() cleanly.
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _))
      .Times(1)
      .WillOnce(testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                                   MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
        completer.Reply(fit::ok());
      }));
  ASSERT_EQ(
      coordinator_proxy_
          ->ImportImage(
              types::Extent2({.width = static_cast<int32_t>(stub2.image->metadata().width),
                              .height = static_cast<int32_t>(stub2.image->metadata().height)}),
              /*image_tiling_type=*/0,
              display::WireBufferCollectionId{.value = stub2.image->metadata().collection_id},
              stub2.image->metadata().vmo_index,
              display::ImageId(stub2.image->metadata().identifier))
          .status_value(),
      ZX_OK);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  // Total expected CommitConfig calls: 9 rendered frames (2, 3, 4, 5, 6, 7, 8, 10, 11) +
  // 2 black-config commits on SetDisplayPowerMode(kOff) = 11. Frames 1, 9, and 12 skip rendering.
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(11).WillRepeatedly(Return());

  // Frame 1 (1 display, empty): first-frame gating skips render.
  push_image_layer(sid1, queue1, fd1->root_transform(), 1, nullptr, true);
  bool cb = false;
  engine.RenderScheduledFrame(1, zx::time(1000), fd1.get(),
                              [&](const scheduling::Timestamps&) { cb = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(cb);

  // Frame 2 (1 display with image): renders on display 1 (stamp 1).
  push_image_layer(sid1, queue1, fd1->root_transform(), 2, stub1.image, true);
  cb = false;
  engine.RenderScheduledFrame(2, zx::time(2000), fd1.get(),
                              [&](const scheduling::Timestamps&) { cb = true; });
  EXPECT_FALSE(cb);
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(1));
  EXPECT_TRUE(cb);

  // Frame 3 (1 -> 2 transition, display 2 unseen): only display 1 renders (stamp 2).
  push_image_layer(sid2, queue2, fd2->root_transform(), 1, nullptr, true);
  const FlatlandDisplay* both_ptrs[2] = {fd1.get(), fd2.get()};
  cb = false;
  engine.RenderScheduledFrame(3, zx::time(3000), both_ptrs,
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(2));
  EXPECT_TRUE(cb);

  // Add display 2, still empty: display 2's independent first-frame gate skips display 2 while
  // display 1 renders (stamp 3).
  engine.AddDisplay(*display2, /*num_vmos=*/0);
  RunLoopUntilIdle();
  cb = false;
  engine.RenderScheduledFrame(4, zx::time(4000), both_ptrs,
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(3));
  EXPECT_TRUE(cb);

  // Frame 5: give display 2 an image -> BOTH displays render in one CommitConfig (stamp 4).
  push_image_layer(sid2, queue2, fd2->root_transform(), 2, stub2.image, true);
  cb = false;
  engine.RenderScheduledFrame(5, zx::time(5000), both_ptrs,
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(4));
  EXPECT_FALSE(cb);
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(4));
  EXPECT_TRUE(cb);

  // Frame 6: image-only update on display 1 (recompute_scene_state = false) reuses per-display
  // SceneState without hitting memoization DCHECK (stamp 5).
  push_image_layer(sid1, queue1, fd1->root_transform(), 3, stub1b.image, false);
  cb = false;
  engine.RenderScheduledFrame(6, zx::time(6000), both_ptrs,
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(5));
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(5));
  EXPECT_TRUE(cb);

  // Frame 7 (2 -> 1 transition with orphaned display 2): close fd2 while display 2 stays
  // connected, then render on surviving fd1 (stamp 6). Engine must include an empty RenderData for
  // display 2 switching it to its empty_scene_layer so releasing stub2's image never aborts!
  FlushCoordinatorLoop();
  fd2.reset();
  const display::WireLayerId kDisplay2EmptyLayer{.value = kMaxDisplayLayersCount + 2};
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetDisplayLayers(
          testing::AllOf(MatchRequestField(SetDisplayLayers, display_id, Eq(kDisplayId2.ToFidl())),
                         MatchRequestField(SetDisplayLayers, layer_ids,
                                           testing::ElementsAre(kDisplay2EmptyLayer))),
          _))
      .Times(1)
      .WillOnce(Return())
      .RetiresOnSaturation();
  cb = false;
  engine.RenderScheduledFrame(7, zx::time(7000), fd1.get(),
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(6));
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(6));
  EXPECT_TRUE(cb);

  // Release display 2's image on CoordinatorProxy and render frame 8 on surviving display 1:
  // must NOT abort on `FX_CHECK(draft_image_ != kInvalidImageId)`.
  FlushCoordinatorLoop();
  EXPECT_CALL(*mock_display_coordinator_, ReleaseImage(_, _)).Times(1).WillOnce(Return());
  coordinator_proxy_->ReleaseImage(display::ImageId(stub2.image->metadata().identifier));
  cb = false;
  engine.RenderScheduledFrame(8, zx::time(8000), fd1.get(),
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(7));
  EXPECT_TRUE(cb);

  // Frame 9 (1 -> 0 transition with empty span) clears state and skips render.
  cb = false;
  engine.RenderScheduledFrame(9, zx::time(9000), std::span<const FlatlandDisplay* const>{},
                              [&](const scheduling::Timestamps&) { cb = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(cb);

  // Reopen fd1 (new root_transform) and fd2 (0 -> 1 -> 2 transition), verifying clean rebuilds.
  fd1.reset();
  auto [sid1_new, c1_new, queue1_new, fd1_new] = make_display_session(display1);
  auto [sid2_new, c2_new, queue2_new, fd2_new] = make_display_session(display2);
  push_image_layer(sid1_new, queue1_new, fd1_new->root_transform(), 1, stub1.image, true);
  push_image_layer(sid2_new, queue2_new, fd2_new->root_transform(), 1, stub1b.image, true);

  cb = false;
  engine.RenderScheduledFrame(10, zx::time(10000), fd1_new.get(),
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(8));
  EXPECT_TRUE(cb);

  const FlatlandDisplay* both_new[2] = {fd1_new.get(), fd2_new.get()};
  cb = false;
  engine.RenderScheduledFrame(11, zx::time(11000), both_new,
                              [&](const scheduling::Timestamps&) { cb = true; });
  SendOnVsyncEvent(kDisplayId1, display::WireConfigStamp(9));
  SendOnVsyncEvent(kDisplayId2, display::WireConfigStamp(9));
  EXPECT_TRUE(cb);

  // Power off both displays: multi-display RenderScheduledFrame skips when all displays are dark.
  FlushCoordinatorLoop();
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  ASSERT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId1, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  ASSERT_EQ(display_compositor_->SetDisplayPowerMode(
                kDisplayId2, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  cb = false;
  engine.RenderScheduledFrame(12, zx::time(12000), both_new,
                              [&](const scheduling::Timestamps&) { cb = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(cb);

  fd1_new.reset();
  fd2_new.reset();
  RunLoopUntilIdle();
  for (uint64_t i = 1; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, EngineMultiDisplayViewTreeForestHitTestingAndLinkWatchers) {
  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());
  flatland::Engine engine(
      display_compositor_, flatland_presenter, uber_struct_system, link_system, inspect::Node(),
      []() -> std::optional<flatland::TransformHandle> { return std::nullopt; });

  const display::DisplayId kDisplayId1(1);
  const display::DisplayId kDisplayId2(2);
  auto display1 =
      std::make_shared<display::Display>(kDisplayId1.ToFidl(), 1080, 2342, kMaxDisplayLayersCount);
  auto display2 =
      std::make_shared<display::Display>(kDisplayId2.ToFidl(), 2152, 2076, kMaxDisplayLayersCount);

  auto dispatcher_holder = std::make_shared<utils::UnownedDispatcherHolder>(dispatcher());
  auto make_display_and_linked_child = [&](std::shared_ptr<display::Display> hw_disp) {
    const auto disp_sid = uber_struct_system->GetNextInstanceId();
    auto [dc, ds] = fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
    auto disp_queue = uber_struct_system->AllocateQueueForSession(disp_sid);
    auto fd = FlatlandDisplay::New(
        dispatcher_holder, std::move(ds), disp_sid, std::move(hw_disp), [] {}, flatland_presenter,
        link_system, disp_queue);

    const auto child_sid = uber_struct_system->GetNextInstanceId();
    auto child_queue = uber_struct_system->AllocateQueueForSession(child_sid);
    const TransformHandle child_root(child_sid, 1);

    zx::channel ep1, ep2;
    FX_CHECK(zx::channel::create(0, &ep1, &ep2) == ZX_OK);
    auto [pvw_c, pvw_s] = fidl::Endpoints<fuchsia_ui_composition::ParentViewportWatcher>::Create();
    fidl::Client<fuchsia_ui_composition::ParentViewportWatcher> pvw(std::move(pvw_c), dispatcher());
    auto [cvw_c, cvw_s] = fidl::Endpoints<fuchsia_ui_composition::ChildViewWatcher>::Create();
    fidl::Client<fuchsia_ui_composition::ChildViewWatcher> cvw(std::move(cvw_c), dispatcher());

    zx::eventpair vr_ctrl, vr_ref;
    FX_CHECK(zx::eventpair::create(0, &vr_ctrl, &vr_ref) == ZX_OK);
    zx::eventpair vr_ref_restricted;
    FX_CHECK(vr_ref.replace(ZX_RIGHTS_BASIC, &vr_ref_restricted) == ZX_OK);
    auto child_view_ref = std::make_shared<const types::ViewRef>(
        fuchsia_ui_views::ViewRef(std::move(vr_ref_restricted)));

    auto ltp = link_system->CreateLinkToParent(
        dispatcher_holder, fuchsia_ui_views::ViewCreationToken({.value = std::move(ep1)}),
        /*view_identity=*/std::nullopt, std::move(pvw_s), child_root,
        [](const std::string& err) { GTEST_FAIL() << err; });
    fuchsia_ui_composition::ViewportProperties props;
    props.logical_size(fuchsia_math::SizeU{{.width = 500, .height = 500}});
    props.inset(fuchsia_math::Inset{{.top = 0, .right = 0, .bottom = 0, .left = 0}});
    auto ltc = link_system->CreateLinkToChild(
        dispatcher_holder, fuchsia_ui_views::ViewportCreationToken({.value = std::move(ep2)}),
        std::move(props), std::move(cvw_s), fd->root_transform(),
        [](const std::string& err) { GTEST_FAIL() << err; });

    auto disp_us = std::make_unique<flatland::UberStruct>();
    disp_us->local_topology = {{fd->root_transform(), 1}, {ltc.internal_link_handle, 0}};
    disp_queue->Push(1, std::move(disp_us), /*recompute_view_tree=*/true);

    auto child_us = std::make_unique<flatland::UberStruct>();
    child_us->view_ref = child_view_ref;
    child_us->local_topology = {{child_root, 0}};
    child_us->local_hit_regions_map[child_root] = {flatland::HitRegion(
        types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                types::Extent2F({.width = 500.f, .height = 500.f})),
        fuchsia_ui_composition::HitTestInteraction::kDefault)};
    child_queue->Push(1, std::move(child_us), /*recompute_view_tree=*/true);

    return std::make_tuple(std::move(dc), std::move(fd), std::move(pvw), std::move(cvw),
                           std::move(ltp), std::move(ltc), std::move(vr_ctrl), child_view_ref,
                           std::move(child_queue), child_root);
  };

  auto [dc1, fd1, pvw1, cvw1, ltp1, ltc1, ctrl1, vr1, child_q1, child_root1] =
      make_display_and_linked_child(display1);
  auto [dc2, fd2, pvw2, cvw2, ltp2, ltc2, ctrl2, vr2, child_q2, child_root2] =
      make_display_and_linked_child(display2);

  // Add a genuinely unconnected view so we verify connected views on the other display are pruned
  // from `unconnected_views` while truly unconnected views remain.
  const auto orphan_sid = uber_struct_system->GetNextInstanceId();
  auto orphan_queue = uber_struct_system->AllocateQueueForSession(orphan_sid);
  zx::eventpair orphan_ctrl, orphan_ref;
  ASSERT_EQ(zx::eventpair::create(0, &orphan_ctrl, &orphan_ref), ZX_OK);
  zx::eventpair orphan_ref_restricted;
  ASSERT_EQ(orphan_ref.replace(ZX_RIGHTS_BASIC, &orphan_ref_restricted), ZX_OK);
  auto orphan_vr = std::make_shared<const types::ViewRef>(
      fuchsia_ui_views::ViewRef(std::move(orphan_ref_restricted)));
  {
    auto us = std::make_unique<flatland::UberStruct>();
    us->view_ref = orphan_vr;
    us->local_topology = {{TransformHandle(orphan_sid, 1), 0}};
    orphan_queue->Push(1, std::move(us), /*recompute_view_tree=*/true);
  }
  uber_struct_system->ForceUpdateAllSessions();

  // 1. Empty span -> empty snapshot.
  {
    auto snap =
        engine.GenerateViewTreeSnapshot(std::span<const std::shared_ptr<FlatlandDisplay>>{});
    ASSERT_TRUE(std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snap));
    EXPECT_TRUE(std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snap)->view_tree.empty());
  }

  // 2. Single-display span -> single display root (no synthetic forest root).
  engine.RenderScheduledFrame(1, zx::time(1000), fd1.get(), [](const scheduling::Timestamps&) {});
  {
    std::array<std::shared_ptr<FlatlandDisplay>, 1> one = {fd1};
    auto snap = engine.GenerateViewTreeSnapshot(one);
    ASSERT_TRUE(std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(snap));
    auto& tree = std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(snap);
    EXPECT_EQ(tree->root, vr1->koid());
    EXPECT_FALSE(tree->view_tree.at(tree->root).is_multi_display_forest_root);
  }

  // 3. Two populated displays -> synthetic forest root with exact ZX_RIGHTS_BASIC rights,
  // stable KOID across calls, reparented display roots, pruned unconnected_views, working
  // hit_tester, and passing ViewTreeSnapshotter::UpdateSnapshot().
  const FlatlandDisplay* both_raw[2] = {fd1.get(), fd2.get()};
  std::array<std::shared_ptr<FlatlandDisplay>, 2> both_shared = {fd1, fd2};
  engine.RenderScheduledFrame(2, zx::time(2000), both_raw, [](const scheduling::Timestamps&) {});

  zx_koid_t forest_koid = ZX_KOID_INVALID;
  {
    std::shared_ptr<const view_tree::Snapshot> published_snapshot;
    std::vector<view_tree::SubtreeSnapshotGenerator> generators;
    generators.push_back([&]() { return engine.GenerateViewTreeSnapshot(both_shared); });
    std::vector<view_tree::ViewTreeSnapshotter::Subscriber> subscribers;
    subscribers.push_back(view_tree::ViewTreeSnapshotter::Subscriber{
        .on_new_view_tree = [&](std::shared_ptr<const view_tree::Snapshot> s) {
          published_snapshot = std::move(s);
        },
    });
    view_tree::ViewTreeSnapshotter snapshotter(std::move(generators), std::move(subscribers));
    EXPECT_TRUE(snapshotter.UpdateSnapshot());
    ASSERT_NE(published_snapshot, nullptr);

    forest_koid = published_snapshot->root;
    ASSERT_NE(forest_koid, ZX_KOID_INVALID);
    const auto& forest_node = published_snapshot->view_tree.at(forest_koid);
    EXPECT_TRUE(forest_node.is_multi_display_forest_root);
    EXPECT_TRUE(forest_node.is_focusable);
    EXPECT_THAT(forest_node.children, testing::UnorderedElementsAre(vr1->koid(), vr2->koid()));
    EXPECT_EQ(published_snapshot->view_tree.at(vr1->koid()).parent, forest_koid);
    EXPECT_EQ(published_snapshot->view_tree.at(vr2->koid()).parent, forest_koid);

    // Verify exact ZX_RIGHTS_BASIC rights on forest root ViewRef handle (no ZX_RIGHT_SIGNAL or
    // ZX_RIGHT_SIGNAL_PEER).
    ASSERT_NE(forest_node.view_ref, nullptr);
    zx_info_handle_basic_t handle_info{};
    ASSERT_EQ(forest_node.view_ref->eventpair().get_info(ZX_INFO_HANDLE_BASIC, &handle_info,
                                                         sizeof(handle_info), nullptr, nullptr),
              ZX_OK);
    EXPECT_EQ(handle_info.rights, ZX_RIGHTS_BASIC);

    // Connected views on each display are NOT in unconnected_views; orphan view IS.
    EXPECT_FALSE(published_snapshot->unconnected_views.contains(vr1->koid()));
    EXPECT_FALSE(published_snapshot->unconnected_views.contains(vr2->koid()));
    EXPECT_TRUE(published_snapshot->unconnected_views.contains(orphan_vr->koid()));

    // Hit tester routes to each display's subtree and returns empty for unknown nodes.
    EXPECT_THAT(published_snapshot->HitTest(vr1->koid(), glm::vec2(10.f, 10.f), false),
                testing::ElementsAre(vr1->koid()));
    EXPECT_THAT(published_snapshot->HitTest(vr2->koid(), glm::vec2(10.f, 10.f), false),
                testing::ElementsAre(vr2->koid()));
    EXPECT_TRUE(published_snapshot->HitTest(999999, glm::vec2(10.f, 10.f), false).empty());
  }

  // Unchanged multi-display state returns SubtreeSnapshotNoDiff.
  {
    auto no_diff = engine.GenerateViewTreeSnapshot(both_shared);
    EXPECT_TRUE(std::holds_alternative<view_tree::SubtreeSnapshotNoDiff>(no_diff));
  }

  // After an UberStruct change, GenerateViewTreeSnapshot regenerates with the SAME stable forest
  // root KOID.
  {
    auto us = std::make_unique<flatland::UberStruct>();
    us->view_ref = vr1;
    us->local_topology = {{child_root1, 0}};
    child_q1->Push(2, std::move(us), /*recompute_view_tree=*/true);
    uber_struct_system->ForceUpdateAllSessions();
    engine.RenderScheduledFrame(3, zx::time(3000), both_raw, [](const scheduling::Timestamps&) {});
    auto regenerated = engine.GenerateViewTreeSnapshot(both_shared);
    ASSERT_TRUE(std::holds_alternative<std::unique_ptr<view_tree::SubtreeSnapshot>>(regenerated));
    EXPECT_EQ(std::get<std::unique_ptr<view_tree::SubtreeSnapshot>>(regenerated)->root,
              forest_koid);
  }

  // UpdateLinkWatchersAfterViewTreePublished() reports kConnectedToDisplay on BOTH displays
  // simultaneously across updates, and transitions both to kDisconnectedFromDisplay when cleared.
  std::optional<fuchsia_ui_composition::ParentViewportStatus> status1;
  std::optional<fuchsia_ui_composition::ParentViewportStatus> status2;
  pvw1->GetStatus().Then([&](auto& res) {
    ASSERT_TRUE(res.is_ok());
    status1 = res->status();
  });
  pvw2->GetStatus().Then([&](auto& res) {
    ASSERT_TRUE(res.is_ok());
    status2 = res->status();
  });
  engine.UpdateLinkWatchersAfterViewTreePublished();
  RunLoopUntilIdle();
  EXPECT_EQ(status1, fuchsia_ui_composition::ParentViewportStatus::kConnectedToDisplay);
  EXPECT_EQ(status2, fuchsia_ui_composition::ParentViewportStatus::kConnectedToDisplay);

  // Clear all displays -> both watchers transition to kDisconnectedFromDisplay.
  status1.reset();
  status2.reset();
  pvw1->GetStatus().Then([&](auto& res) {
    ASSERT_TRUE(res.is_ok());
    status1 = res->status();
  });
  pvw2->GetStatus().Then([&](auto& res) {
    ASSERT_TRUE(res.is_ok());
    status2 = res->status();
  });
  engine.RenderScheduledFrame(4, zx::time(4000), std::span<const FlatlandDisplay* const>{},
                              [](const scheduling::Timestamps&) {});
  engine.UpdateLinkWatchersAfterViewTreePublished();
  RunLoopUntilIdle();
  EXPECT_EQ(status1, fuchsia_ui_composition::ParentViewportStatus::kDisconnectedFromDisplay);
  EXPECT_EQ(status2, fuchsia_ui_composition::ParentViewportStatus::kDisconnectedFromDisplay);

  fd1.reset();
  fd2.reset();
  RunLoopUntilIdle();
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
}

TEST_F(DisplayCompositorTest, EngineRemoveDisplayMidFlightAndReAddGenerationGuard) {
  std::unique_ptr<FakeRenderTargetSysmem> fake_rt_sysmem;
  auto [sysmem_client_end, sysmem_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
  {
    libsync::Completion bound;
    async::PostTask(display_coordinator_loop_.dispatcher(),
                    [&, server_end = std::move(sysmem_server_end)]() mutable {
                      fake_rt_sysmem = std::make_unique<FakeRenderTargetSysmem>(
                          display_coordinator_loop_.dispatcher());
                      fake_rt_sysmem->Bind(std::move(server_end));
                      bound.Signal();
                    });
    bound.Wait();
  }
  fidl::WireClient<fuchsia_sysmem2::Allocator> fake_sysmem_client(std::move(sysmem_client_end),
                                                                  dispatcher());

  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_ = std::make_shared<flatland::DisplayCompositor>(
      dispatcher(), coordinator_proxy_, renderer_, std::move(fake_sysmem_client), image_importer_,
      DisplayCompositorConfig{});

  auto flatland_presenter =
      std::make_shared<flatland::FlatlandPresenterImpl>(dispatcher(), fake_frame_scheduler_);
  auto uber_struct_system = std::make_shared<flatland::UberStructSystem>();
  auto link_system =
      std::make_shared<flatland::LinkSystem>(uber_struct_system->GetNextInstanceId());
  flatland::Engine engine(
      display_compositor_, flatland_presenter, uber_struct_system, link_system, inspect::Node(),
      []() -> std::optional<flatland::TransformHandle> { return std::nullopt; });

  const display::DisplayId kDisplayId(1);
  auto display =
      std::make_shared<display::Display>(kDisplayId.ToFidl(), 1024, 768, kMaxDisplayLayersCount);

  uint64_t next_layer = 1;
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(2 * (kMaxDisplayLayersCount + 1))
      .WillRepeatedly(testing::Invoke(
          [&](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                  request,
              MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_))
      .Times(2)
      .WillRepeatedly(Return(kPixelFormat));
  EXPECT_CALL(*renderer_, SupportsRenderInProtected()).Times(2).WillRepeatedly(Return(false));

  fpromise::bridge<> add1_bridge;
  fpromise::bridge<> add2_bridge;
  EXPECT_CALL(*renderer_, ImportBufferCollection(_, _, _, BufferCollectionUsage::kRenderTarget, _))
      .WillOnce(testing::Invoke(
          [&](allocation::GlobalBufferCollectionId, fidl::WireClient<fuchsia_sysmem2::Allocator>&,
              fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>, BufferCollectionUsage,
              std::optional<fuchsia_math::SizeU>) { return add1_bridge.consumer.promise(); }))
      .WillOnce(testing::Invoke(
          [&](allocation::GlobalBufferCollectionId, fidl::WireClient<fuchsia_sysmem2::Allocator>&,
              fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>, BufferCollectionUsage,
              std::optional<fuchsia_math::SizeU>) { return add2_bridge.consumer.promise(); }));

  // Start AddDisplay #1, then RemoveDisplay and immediately re-AddDisplay #2 with the same
  // DisplayId while #1 is still in flight.
  engine.AddDisplay(*display, /*num_vmos=*/1);
  FlushCoordinatorLoop();
  for (uint64_t i = 1; i <= kMaxDisplayLayersCount + 1; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  engine.RemoveDisplay(kDisplayId);
  engine.AddDisplay(*display, /*num_vmos=*/1);

  // Set up coordinator/renderer expectations for both completions: add1's late target must be
  // immediately released (no ImportEvent), while add2 populates render targets and imports 1 event.
  EXPECT_CALL(*mock_display_coordinator_, ImportBufferCollection(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorImportBufferCollectionRequest*,
             MockDisplayCoordinator::ImportBufferCollectionCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, SetBufferCollectionConstraints(_, _))
      .Times(2)
      .WillRepeatedly(testing::Invoke(
          [](fuchsia_hardware_display::wire::CoordinatorSetBufferCollectionConstraintsRequest*,
             MockDisplayCoordinator::SetBufferCollectionConstraintsCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ImportBufferImage(_, BufferCollectionUsage::kRenderTarget))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_display_coordinator_, ImportImage(_, _))
      .Times(2)
      .WillRepeatedly(
          testing::Invoke([](fuchsia_hardware_display::wire::CoordinatorImportImageRequest*,
                             MockDisplayCoordinator::ImportImageCompleter::Sync& completer) {
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*mock_display_coordinator_, ReleaseImage(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferImage(_)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, ReleaseBufferCollection(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferCollection(_, BufferCollectionUsage::kRenderTarget))
      .Times(1)
      .WillOnce(Return());

  // Complete stale AddDisplay #1 first: must NOT mark `seen_display_ids_[kDisplayId]` ready.
  add1_bridge.completer.complete_ok();
  PumpLoops();

  const auto sid = uber_struct_system->GetNextInstanceId();
  auto [dc, ds] = fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
  auto queue = uber_struct_system->AllocateQueueForSession(sid);
  auto fd = FlatlandDisplay::New(
      std::make_shared<utils::UnownedDispatcherHolder>(dispatcher()), std::move(ds), sid, display,
      [] {}, flatland_presenter, link_system, queue);
  auto stub = StubClientImage::MakeDisplayReady();
  {
    auto us = std::make_unique<flatland::UberStruct>();
    us->local_topology = {{fd->root_transform(), 0}};
    flatland::LayerHandle lh(sid, 1);
    us->layer_stacks[fd->root_transform()] =
        std::pmr::vector<flatland::LayerHandle>({lh}, us->resource());
    flatland::UberStructLayer layer;
    layer.common.display_rect = types::Rectangle::From(
        types::Point2({.x = 0, .y = 0}), types::Extent2({.width = 100, .height = 100}));
    layer.content = flatland::UberStructLayer::ImageModeProperties{
        .sample_rect = types::RectangleF::From(types::Point2F({.x = 0.f, .y = 0.f}),
                                               types::Extent2F({.width = 100.f, .height = 100.f})),
        .image_id = stub.image->metadata().identifier,
        .image_width = 100,
        .image_height = 100,
        .image = stub.image,
    };
    us->layers[lh] = layer;
    queue->Push(1, std::move(us), /*recompute_view_tree=*/true);
    uber_struct_system->ForceUpdateAllSessions();
  }

  // Rendering while AddDisplay #2 is still pending must skip (CommitConfig not called).
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(0);
  bool cb = false;
  engine.RenderScheduledFrame(1, zx::time(1000), fd.get(),
                              [&](const scheduling::Timestamps&) { cb = true; });
  RunLoopUntilIdle();
  EXPECT_TRUE(cb);

  // Now complete AddDisplay #2: imports 1 wait event and marks display ready!
  EXPECT_CALL(*mock_display_coordinator_, ImportEvent(_, _)).Times(1).WillOnce(Return());
  add2_bridge.completer.complete_ok();
  PumpLoops();

  // RemoveDisplay cleans up AddDisplay #2's resources cleanly.
  FlushCoordinatorLoop();
  for (uint64_t i = kMaxDisplayLayersCount + 2; i < next_layer; ++i) {
    EXPECT_CALL(
        *mock_display_coordinator_,
        DestroyLayer(
            MatchRequestField(DestroyLayer, layer_id, Eq(display::WireLayerId{.value = i})), _))
        .Times(1)
        .WillOnce(Return());
  }
  EXPECT_CALL(*mock_display_coordinator_, ReleaseEvent(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, ReleaseImage(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferImage(_)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, ReleaseBufferCollection(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*renderer_, ReleaseBufferCollection(_, BufferCollectionUsage::kRenderTarget))
      .Times(1)
      .WillOnce(Return());
  engine.RemoveDisplay(kDisplayId);

  fd.reset();
  RunLoopUntilIdle();
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  display_compositor_.reset();
  FlushCoordinatorLoop();

  libsync::Completion destroyed;
  async::PostTask(display_coordinator_loop_.dispatcher(), [&]() {
    fake_rt_sysmem.reset();
    destroyed.Signal();
  });
  destroyed.Wait();
}

TEST_F(DisplayCompositorTest, GpuCompositionForwardsPartialDamageRects) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/1);
  auto& img = std::get<ResolvedLayer::ImageContent>(setup->layer.content);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(2).WillRepeatedly(Return());

  // Frame 1: uninitialized render target receives full damage (empty `damage_rects`).
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        EXPECT_TRUE(render_args.damage_rects.empty());
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        render_args.release_fences[1].signal(0, ZX_EVENT_SIGNALED);
      }));
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  RunLoopUntilIdle();

  // Frame 2: increment `content_serial` by 1 with a partial sub-rect hint; `Render()` must
  // receive the mapped display-space damage rect.
  const std::array<types::Rectangle, 1> kHintDamage = {
      types::Rectangle({.x = 10, .y = 20, .width = 30, .height = 40})};
  img.content_serial = 2;
  img.hint_damage_rects = kHintDamage;

  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&kHintDamage](const ImageMetadata&, std::span<const ResolvedLayer>,
                                               const Renderer::RenderArgs& render_args) {
        EXPECT_THAT(render_args.damage_rects, testing::ElementsAre(kHintDamage[0]));
      }));
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  SyncCoordinatorChannel();

  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, GpuCompositionSkipsZeroDamageFrameSafely) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/2);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(2).WillRepeatedly(Return());

  // Frame 1: renders into `render_targets[0]` with non-invalid wait event ID `1`, then signals its
  // render-finished fence so no GPU render remains in flight.
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        render_args.release_fences[1].signal(0, ZX_EVENT_SIGNALED);
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&rt0 = setup->render_targets[0]](
              fuchsia_hardware_display::wire::CoordinatorSetLayerImage2Request* request,
              MockDisplayCoordinator::SetLayerImage2Completer::Sync&) {
            EXPECT_EQ(request->image_id.value, rt0.identifier.value());
            EXPECT_EQ(request->wait_event_id.value, display::EventId(1).value());
          }));
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  // Drain `ReleaseFenceManager::OnRenderFinished()` and flush Frame 1's `SetLayerImage2()`.
  RunLoopUntilIdle();
  SyncCoordinatorChannel();
  EXPECT_EQ(GetCurrVmo(setup->display_id), 1u);

  // Frame 2: identical zero-damage scene skips `Render()`, reuses `render_targets[0]` with
  // `kInvalidEventId`, keeps `curr_vmo == 1`, signals incoming release fences and release counters
  // immediately via `OnReusedGpuFrame()`, and defers `present_fences` and the
  // `FramePresentedCallback` until `SendOnVsyncEvent()`.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&rt0 = setup->render_targets[0]](
              fuchsia_hardware_display::wire::CoordinatorSetLayerImage2Request* request,
              MockDisplayCoordinator::SetLayerImage2Completer::Sync&) {
            EXPECT_EQ(request->image_id.value, rt0.identifier.value());
            EXPECT_EQ(request->wait_event_id.value, display::kInvalidEventId.value());
          }));
  std::vector<zx::event> frame2_release_fences = utils::CreateEventArray(1);
  std::vector<zx::counter> frame2_release_counters = utils::CreateCounterArray(1);
  std::vector<zx::counter> frame2_present_fences = utils::CreateCounterArray(1);
  bool frame2_presented = false;
  scheduling::Timestamps frame2_timestamps;
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), std::span<const RenderData>(&setup->render_data, 1),
                utils::CopyZxHandleVector(frame2_release_fences),
                utils::CopyZxHandleVector(frame2_release_counters),
                utils::CopyZxHandleVector(frame2_present_fences),
                [&frame2_presented, &frame2_timestamps](const scheduling::Timestamps& timestamps) {
                  frame2_presented = true;
                  frame2_timestamps = timestamps;
                },
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_EQ(GetCurrVmo(setup->display_id), 1u);
  EXPECT_TRUE(utils::IsEventSignalled(frame2_release_fences[0], ZX_EVENT_SIGNALED));
  EXPECT_TRUE(utils::IsCounterSignalled(frame2_release_counters[0], ZX_COUNTER_SIGNALED));
  EXPECT_FALSE(utils::IsCounterSignalled(frame2_present_fences[0], ZX_COUNTER_SIGNALED));
  EXPECT_FALSE(frame2_presented);
  SyncCoordinatorChannel();

  // Frame 1's vsync must not signal Frame 2's present fence or callback yet.
  SendOnVsyncEvent(display::WireConfigStamp(1));
  EXPECT_FALSE(utils::IsCounterSignalled(frame2_present_fences[0], ZX_COUNTER_SIGNALED));
  EXPECT_FALSE(frame2_presented);

  // Frame 2's vsync signals `present_fences` and invokes `FramePresentedCallback`.
  constexpr zx::time_monotonic kFrame2VsyncTime(200);
  SendOnVsyncEventAt(setup->display_id, display::WireConfigStamp(2), kFrame2VsyncTime);
  EXPECT_TRUE(utils::IsCounterSignalled(frame2_present_fences[0], ZX_COUNTER_SIGNALED));
  EXPECT_EQ(utils::ReadCounter(frame2_present_fences[0]), kFrame2VsyncTime.get());
  EXPECT_TRUE(frame2_presented);
  EXPECT_EQ(frame2_timestamps.actual_presentation_time, kFrame2VsyncTime);

  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, GpuCompositionDoesNotSkipWhilePriorGpuRenderInFlight) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/2);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(2).WillRepeatedly(Return());

  // Frame 1: renders into `render_targets[0]` without signaling its render-finished fence.
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&rt0 = setup->render_targets[0]](
              fuchsia_hardware_display::wire::CoordinatorSetLayerImage2Request* request,
              MockDisplayCoordinator::SetLayerImage2Completer::Sync&) {
            EXPECT_EQ(request->image_id.value, rt0.identifier.value());
            EXPECT_EQ(request->wait_event_id.value, display::EventId(1).value());
          }));
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  SyncCoordinatorChannel();

  // Frame 2: identical zero-damage scene must NOT skip while Frame 1's GPU render is still in
  // flight; it renders into `render_targets[1]` with non-invalid wait event ID `2`.
  EXPECT_CALL(*renderer_, Render(setup->render_targets[1], _, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&rt1 = setup->render_targets[1]](
              fuchsia_hardware_display::wire::CoordinatorSetLayerImage2Request* request,
              MockDisplayCoordinator::SetLayerImage2Completer::Sync&) {
            EXPECT_EQ(request->image_id.value, rt1.identifier.value());
            EXPECT_EQ(request->wait_event_id.value, display::EventId(2).value());
          }));
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  SyncCoordinatorChannel();

  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, GpuCompositionZeroDamageWhileInFlightPreservesReleaseFences) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/2);
  auto& img = std::get<ResolvedLayer::ImageContent>(setup->layer.content);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(3).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(3).WillRepeatedly(Return());

  // 1. Frame 1 renders on GPU; capture its render-finished fence and leave it unsignaled.
  zx::event frame1_render_finished;
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&frame1_render_finished](const ImageMetadata&,
                                                          std::span<const ResolvedLayer>,
                                                          const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        frame1_render_finished = utils::CopyZxHandle(render_args.release_fences[1]);
      }));
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);

  // 2. Frame 2 has identical zero-damage scene; must render rather than skipping.
  zx::event frame2_render_finished;
  EXPECT_CALL(*renderer_, Render(setup->render_targets[1], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&frame2_render_finished](const ImageMetadata&,
                                                          std::span<const ResolvedLayer>,
                                                          const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        frame2_render_finished = utils::CopyZxHandle(render_args.release_fences[1]);
      }));
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);

  // 3. Frame 3 updates content with client release fences; they must remain unsignaled while
  //    earlier GPU renders are still in flight.
  img.content_serial = 2;
  std::vector<zx::event> frame3_release_fences = utils::CreateEventArray(1);
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(display_compositor_->RenderFrame(
                3, zx::time_monotonic(3), std::span<const RenderData>(&setup->render_data, 1),
                utils::CopyZxHandleVector(frame3_release_fences), {}, {},
                [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  RunLoopUntilIdle();

  EXPECT_FALSE(utils::IsEventSignalled(frame3_release_fences[0], ZX_EVENT_SIGNALED));

  // 4. Signal Frame 1 and Frame 2 render-finished fences; Frame 3's release fences now fire.
  ASSERT_EQ(frame1_render_finished.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  ASSERT_EQ(frame2_render_finished.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  EXPECT_TRUE(utils::IsEventSignalled(frame3_release_fences[0], ZX_EVENT_SIGNALED));
  SyncCoordinatorChannel();

  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest,
       GpuCompositionResetsDamageAfterOmittedLayersD2DColorConversionAndPowerOff) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/1);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerColorConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayColorConversion(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .WillRepeatedly(
          testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
            completer.Reply(display::WireConfigResult::kOk);
          }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).WillRepeatedly(Return());

  uint64_t frame_num = 1;
  auto expect_full_damage_gpu_frame = [&](const char* label, bool omit_layer = false) {
    SCOPED_TRACE(label);
    EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _))
        .Times(1)
        .WillOnce(testing::Invoke([omit_layer](const ImageMetadata&, std::span<const ResolvedLayer>,
                                               const Renderer::RenderArgs& render_args) {
          EXPECT_TRUE(render_args.damage_rects.empty());
          if (omit_layer) {
            ASSERT_NE(render_args.omitted_layer_counts, nullptr);
            (*render_args.omitted_layer_counts)[OmittedLayerTracker::ReasonIndex(
                OmittedLayerReason::kGpuImportFailed)] += 1;
          }
          ASSERT_EQ(render_args.release_fences.size(), 2u);
          render_args.release_fences[1].signal(0, ZX_EVENT_SIGNALED);
        }));
    const uint64_t next_frame = frame_num++;
    EXPECT_EQ(display_compositor_->RenderFrame(
                  next_frame, zx::time_monotonic(static_cast<zx_time_t>(next_frame)),
                  std::span<const RenderData>(&setup->render_data, 1), {}, {}, {},
                  [](const scheduling::Timestamps&) {},
                  DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
              DisplayCompositor::RenderFrameResult::kGpuComposition);
    RunLoopUntilIdle();
  };

  // (a) Omitted layers in Frame 1 invalidate damage state so identical Frame 2 renders full damage
  //     instead of skipping.
  expect_full_damage_gpu_frame("omitted_layer_frame1", /*omit_layer=*/true);
  expect_full_damage_gpu_frame("post_omitted_layer_frame2", /*omit_layer=*/false);

  // (b) Intervening direct-to-display frame resets damage state so identical GPU Frame 4 renders
  //     full damage instead of skipping.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  const uint64_t d2d_frame = frame_num++;
  EXPECT_EQ(display_compositor_->RenderFrame(d2d_frame,
                                             zx::time_monotonic(static_cast<zx_time_t>(d2d_frame)),
                                             std::span<const RenderData>(&setup->render_data, 1),
                                             {}, {}, {}, [](const scheduling::Timestamps&) {}),
            DisplayCompositor::RenderFrameResult::kDirectToDisplay);
  expect_full_damage_gpu_frame("post_d2d", /*omit_layer=*/false);

  // (c) `SetColorConversionValues()` while color conversion is active bumps
  //     `color_conversion_version_` so the next identical GPU frame renders full damage.
  EXPECT_CALL(*renderer_, SetColorConversionValues(_, _, _)).Times(2).WillRepeatedly(Return());
  display_compositor_->SetColorConversionValues({1, 0, 0, 0, 1, 0, 0, 0, 1}, {0.1f, 0.f, 0.f},
                                                {0.f, 0.f, 0.f});
  expect_full_damage_gpu_frame("color_conversion_enable", /*omit_layer=*/false);
  display_compositor_->SetColorConversionValues({1, 0, 0, 0, 1, 0, 0, 0, 1}, {0.2f, 0.f, 0.f},
                                                {0.f, 0.f, 0.f});
  expect_full_damage_gpu_frame("color_conversion_update", /*omit_layer=*/false);

  // (d) `SetDisplayPowerMode(kOff)` resets damage state so after `kOn`, an identical GPU frame
  //     renders full damage instead of skipping.
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOff, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                setup->display_id, fuchsia_hardware_display_types::PowerMode::kOff),
            ZX_OK);
  ExpectSetDisplayPowerMode(fuchsia_hardware_display_types::PowerMode::kOn, ZX_OK);
  EXPECT_EQ(display_compositor_->SetDisplayPowerMode(
                setup->display_id, fuchsia_hardware_display_types::PowerMode::kOn),
            ZX_OK);
  expect_full_damage_gpu_frame("post_power_off", /*omit_layer=*/false);

  SyncCoordinatorChannel();
  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, GpuCompositionResetsDamageTrackerOnApplyConfigFailure) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/1);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).WillRepeatedly(Return());

  // Frame 1: GPU `Render()` runs, then `CheckConfig()` fails inside `ValidateDraftLayout()`
  // (which calls `DiscardConfig()` and caches `false` without committing `SetLayerImage2()`).
  // `PerformGpuComposition()` must reset `damage_tracker` so Frame 2 cannot skip rendering and
  // reuse the target with `kInvalidEventId`.
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kInvalidConfig);
      }));
  EXPECT_CALL(*mock_display_coordinator_, DiscardConfig(_)).Times(1).WillOnce(Return());
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kFailure);
  SyncCoordinatorChannel();

  // Clear the cached `kInvalidConfig` result so Frame 2 re-validates the identical layout.
  coordinator_proxy_->ClearCheckConfigCacheForTesting();

  // Frame 2: identical scene must re-render full damage with a valid wait event ID.
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        EXPECT_TRUE(render_args.damage_rects.empty());
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&rt0 = setup->render_targets[0]](
              fuchsia_hardware_display::wire::CoordinatorSetLayerImage2Request* request,
              MockDisplayCoordinator::SetLayerImage2Completer::Sync&) {
            EXPECT_EQ(request->image_id.value, rt0.identifier.value());
            EXPECT_NE(request->wait_event_id.value, display::kInvalidEventId.value());
          }));
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  SyncCoordinatorChannel();

  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, RenderFrame_ForcedGpuWithEmptyRenderDataListFails) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/1);

  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());

  // Frame 1 leaves its render-finished fence unsignaled so `HasInFlightGpuRender()` is true.
  EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(display_compositor_->RenderFrame(
                1, zx::time_monotonic(1), std::span<const RenderData>(&setup->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);

  // Frame 2 with empty `render_data_list` must fail cleanly without tripping `FX_DCHECK`.
  EXPECT_EQ(display_compositor_->RenderFrame(
                2, zx::time_monotonic(2), std::span<const RenderData>(), {}, {}, {},
                [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kFailure);
  SyncCoordinatorChannel();

  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, GpuCompositionResetsPreparedTrackersOnSecondDisplayFailure) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup1 = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/1);

  // Add Display 2 with zero VMOs (`vmo_count == 0`).
  const display::DisplayId kDisplayId2(2);
  const DisplayInfo kDisplayInfo2 = {setup1->resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display2({kDisplayId2.ToFidl()}, setup1->resolution.x, setup1->resolution.y,
                            kMaxDisplayLayersCount);
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));
  display_compositor_->AddDisplay(&display2, kDisplayInfo2, /*num_vmos=*/0,
                                  /*out_buffer_collection=*/nullptr);

  const RenderData render_data2 = {
      .display_id = kDisplayId2,
      .layers = std::span<const ResolvedLayer>(&setup1->layer, 1),
  };
  const std::array<RenderData, 2> both_displays = {setup1->render_data, render_data2};

  auto render_display1_expecting_full_damage = [&](uint64_t frame_num, bool first_commit) {
    zx::event render_finished;
    EXPECT_CALL(*renderer_, Render(setup1->render_targets[0], _, _))
        .Times(1)
        .WillOnce(testing::Invoke([&render_finished](const ImageMetadata&,
                                                     std::span<const ResolvedLayer>,
                                                     const Renderer::RenderArgs& render_args) {
          EXPECT_TRUE(render_args.damage_rects.empty());
          ASSERT_EQ(render_args.release_fences.size(), 2u);
          ASSERT_EQ(render_args.release_fences[1].duplicate(ZX_RIGHT_SAME_RIGHTS, &render_finished),
                    ZX_OK);
        }));
    if (first_commit) {
      EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
          .Times(1)
          .WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
          .Times(1)
          .WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
          .Times(1)
          .WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
          .Times(1)
          .WillOnce(
              testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
                completer.Reply(display::WireConfigResult::kOk);
              }));
    }
    EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(1).WillOnce(Return());
    EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
    EXPECT_EQ(display_compositor_->RenderFrame(
                  frame_num, zx::time_monotonic(frame_num),
                  std::span<const RenderData>(&setup1->render_data, 1), {}, {}, {},
                  [](const scheduling::Timestamps&) {},
                  DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
              DisplayCompositor::RenderFrameResult::kGpuComposition);
    ASSERT_TRUE(render_finished.is_valid());
    EXPECT_EQ(render_finished.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
    RunLoopUntilIdle();
    SyncCoordinatorChannel();
  };

  // Frame 1: Complete a baseline GPU frame on Display 1 so its damage tracker is initialized.
  ASSERT_NO_FATAL_FAILURE(render_display1_expecting_full_damage(1, /*first_commit=*/true));

  // Case 1 (`vmo_count == 0` abort): Apply a partial-damage update on Display 1 while Display 2
  // aborts in Pass 1. Repeating the same update on Frame 2 must emit full damage (empty
  // `damage_rects`), proving `reset_prepared_trackers()` reset Display 1's tracker even in NDEBUG.
  const std::array<types::Rectangle, 1> kSubHint = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
  };
  auto& img = std::get<ResolvedLayer::ImageContent>(setup1->layer.content);
  img.content_serial = 2;
  img.hint_damage_rects = kSubHint;

  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  EXPECT_EQ(CallPerformGpuCompositionForTest(2, zx::time_monotonic(2), both_displays),
            std::nullopt);

  ASSERT_NO_FATAL_FAILURE(render_display1_expecting_full_damage(2, /*first_commit=*/false));

  // Case 2 (`vmo_count > 0` and `layers.empty()` abort): Give Display 2 a render target and empty
  // its hardware layers. Display 1 prepares a partial-damage update, Display 2 aborts on
  // `layers.empty()`, and Frame 3 repeating that update on Display 1 must again render full damage.
  const ImageMetadata display2_rt = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = setup1->resolution.x,
      .height = setup1->resolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId2, display2_rt);
  auto saved_display2_layers = std::move(GetDisplayLayersForTest(kDisplayId2));
  GetDisplayLayersForTest(kDisplayId2).clear();

  img.content_serial = 3;
  img.hint_damage_rects = kSubHint;
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  EXPECT_EQ(CallPerformGpuCompositionForTest(3, zx::time_monotonic(3), both_displays),
            std::nullopt);

  GetDisplayLayersForTest(kDisplayId2) = std::move(saved_display2_layers);
  ClearSyntheticRenderTargets(kDisplayId2);

  ASSERT_NO_FATAL_FAILURE(render_display1_expecting_full_damage(3, /*first_commit=*/false));

  // Case 3 (`SkipRender` preservation across abort): Display 1 has zero damage (prepares
  // `SkipRender` in Pass 1) while Display 2 aborts on `vmo_count == 0`. `reset_prepared_trackers()`
  // must leave Display 1's tracker intact so Frame 4 still returns `SkipRender`.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  EXPECT_EQ(CallPerformGpuCompositionForTest(4, zx::time_monotonic(4), both_displays),
            std::nullopt);

  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  EXPECT_CALL(*mock_display_coordinator_,
              SetLayerImage2(
                  MatchRequestField(SetLayerImage2, wait_event_id,
                                    testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                                   Eq(display::kInvalidEventId.value()))),
                  _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(display_compositor_->RenderFrame(
                4, zx::time_monotonic(4), std::span<const RenderData>(&setup1->render_data, 1), {},
                {}, {}, [](const scheduling::Timestamps&) {},
                DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
            DisplayCompositor::RenderFrameResult::kGpuComposition);
  SyncCoordinatorChannel();

  ClearSyntheticRenderTargets(setup1->display_id);
  ExpectDisplayCleanup(/*num_displays=*/2);
}

TEST_F(DisplayCompositorTest, TwoDisplaysMixedRenderAndSkipAttachRenderFinishedFence) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup1 = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/1);

  const display::DisplayId kDisplayId2(2);
  const DisplayInfo kDisplayInfo2 = {setup1->resolution, {kPixelFormat}, kMaxDisplayLayersCount};
  display::Display display2({kDisplayId2.ToFidl()}, setup1->resolution.x, setup1->resolution.y,
                            kMaxDisplayLayersCount);
  EXPECT_CALL(*mock_display_coordinator_, CreateLayer(_, _))
      .Times(kMaxDisplayLayersCount + 1)
      .WillRepeatedly(testing::Invoke(
          [this](fidl::WireServer<fuchsia_hardware_display::Coordinator>::CreateLayerRequestView
                     request,
                 MockDisplayCoordinator::CreateLayerCompleter::Sync& completer) {
            EXPECT_EQ(request->layer_id.value, next_layer_id_++);
            completer.Reply(fit::ok());
          }));
  EXPECT_CALL(*renderer_, ChoosePreferredRenderTargetFormat(_));
  display_compositor_->AddDisplay(&display2, kDisplayInfo2, /*num_vmos=*/0,
                                  /*out_buffer_collection=*/nullptr);

  const ImageMetadata render_target2 = {
      .collection_id = allocation::GenerateUniqueBufferCollectionId(),
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = setup1->resolution.x,
      .height = setup1->resolution.y,
  };
  AddSyntheticRenderTarget(kDisplayId2, render_target2);

  auto stub2 = StubClientImage::MakeDisplayReady();
  ResolvedLayer layer2 = MakeImageLayer(stub2.image.get());
  layer2.layer_handle = LayerHandle(2, 1);
  std::get<ResolvedLayer::ImageContent>(layer2.content).content_serial = 1;
  const RenderData render_data2 = {
      .display_id = kDisplayId2,
      .layers = std::span<const ResolvedLayer>(&layer2, 1),
  };
  const std::array<RenderData, 2> both_displays = {setup1->render_data, render_data2};

  const display::WireLayerId d0_layer_id = GetDisplayLayersForTest(setup1->display_id)[0].ToFidl();
  const display::WireLayerId d1_layer_id = GetDisplayLayersForTest(kDisplayId2)[0].ToFidl();

  // Frame 1: Both displays render full-frame; `render_finished_fence` attaches to display 1 (the
  // last rendered display).
  zx::event frame1_render_finished;
  EXPECT_CALL(*renderer_, Render(setup1->render_targets[0], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([](const ImageMetadata&, std::span<const ResolvedLayer>,
                                   const Renderer::RenderArgs& render_args) {
        EXPECT_EQ(render_args.release_fences.size(), 1u);
      }));
  EXPECT_CALL(*renderer_, Render(render_target2, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&frame1_render_finished](const ImageMetadata&,
                                                          std::span<const ResolvedLayer>,
                                                          const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        ASSERT_EQ(
            render_args.release_fences[1].duplicate(ZX_RIGHT_SAME_RIGHTS, &frame1_render_finished),
            ZX_OK);
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(
      display_compositor_->RenderFrame(
          1, zx::time_monotonic(1), both_displays, {}, {}, {}, [](const scheduling::Timestamps&) {},
          DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
      DisplayCompositor::RenderFrameResult::kGpuComposition);
  ASSERT_TRUE(frame1_render_finished.is_valid());
  EXPECT_EQ(frame1_render_finished.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  SyncCoordinatorChannel();

  // Frame 2: Display 0 renders (partial damage) while Display 1 skips. `render_finished_fence`
  // must attach to Display 0 (`last_rendered_display_index == 0`), and Display 1 must receive
  // `kInvalidEventId`.
  const std::array<types::Rectangle, 1> kSubHint = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
  };
  auto& img0 = std::get<ResolvedLayer::ImageContent>(setup1->layer.content);
  img0.content_serial = 2;
  img0.hint_damage_rects = kSubHint;

  zx::event frame2_render_finished;
  EXPECT_CALL(*renderer_, Render(setup1->render_targets[0], _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&frame2_render_finished](const ImageMetadata&,
                                                          std::span<const ResolvedLayer>,
                                                          const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        EXPECT_THAT(
            render_args.damage_rects,
            testing::ElementsAre(types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20})));
        ASSERT_EQ(
            render_args.release_fences[1].duplicate(ZX_RIGHT_SAME_RIGHTS, &frame2_render_finished),
            ZX_OK);
      }));
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerImage2(
          testing::AllOf(
              MatchRequestField(SetLayerImage2, layer_id, Eq(d0_layer_id)),
              MatchRequestField(SetLayerImage2, wait_event_id,
                                testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                               testing::Ne(display::kInvalidEventId.value())))),
          _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_,
              SetLayerImage2(
                  testing::AllOf(MatchRequestField(SetLayerImage2, layer_id, Eq(d1_layer_id)),
                                 MatchRequestField(
                                     SetLayerImage2, wait_event_id,
                                     testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                                    Eq(display::kInvalidEventId.value())))),
                  _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(
      display_compositor_->RenderFrame(
          2, zx::time_monotonic(2), both_displays, {}, {}, {}, [](const scheduling::Timestamps&) {},
          DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
      DisplayCompositor::RenderFrameResult::kGpuComposition);
  ASSERT_TRUE(frame2_render_finished.is_valid());
  SyncCoordinatorChannel();

  // Frame 3 arrives while Frame 2's `render_finished_fence` is unsignaled: Frame 3's release
  // fences must remain unsignaled until Frame 2's `render_finished_fence` signals (proving
  // `render_finished_fence` was attached to Display 0 rather than dropped on skipped Display 1).
  std::vector<zx::event> frame3_release_fences = utils::CreateEventArray(1);
  zx::event frame3_render_finished;
  EXPECT_CALL(*renderer_, Render(setup1->render_targets[0], _, _)).Times(1).WillOnce(Return());
  EXPECT_CALL(*renderer_, Render(render_target2, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&frame3_render_finished](const ImageMetadata&,
                                                          std::span<const ResolvedLayer>,
                                                          const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        ASSERT_EQ(
            render_args.release_fences[1].duplicate(ZX_RIGHT_SAME_RIGHTS, &frame3_render_finished),
            ZX_OK);
      }));
  EXPECT_CALL(*mock_display_coordinator_, SetLayerImage2(_, _)).Times(2).WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(
      display_compositor_->RenderFrame(
          3, zx::time_monotonic(3), both_displays, utils::CopyZxHandleVector(frame3_release_fences),
          {}, {}, [](const scheduling::Timestamps&) {},
          DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
      DisplayCompositor::RenderFrameResult::kGpuComposition);
  RunLoopUntilIdle();
  EXPECT_FALSE(utils::IsEventSignalled(frame3_release_fences[0], ZX_EVENT_SIGNALED));

  EXPECT_EQ(frame2_render_finished.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  EXPECT_TRUE(utils::IsEventSignalled(frame3_release_fences[0], ZX_EVENT_SIGNALED));

  ASSERT_TRUE(frame3_render_finished.is_valid());
  EXPECT_EQ(frame3_render_finished.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  SyncCoordinatorChannel();

  // Frame 4: Display 0 skips while Display 1 renders (`render_finished_fence` attaches to Display
  // 1 and Display 0 receives `kInvalidEventId`).
  auto& img1 = std::get<ResolvedLayer::ImageContent>(layer2.content);
  img1.content_serial = 2;
  img1.hint_damage_rects = kSubHint;

  zx::event frame4_render_finished;
  EXPECT_CALL(*renderer_, Render(render_target2, _, _))
      .Times(1)
      .WillOnce(testing::Invoke([&frame4_render_finished](const ImageMetadata&,
                                                          std::span<const ResolvedLayer>,
                                                          const Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 2u);
        EXPECT_THAT(
            render_args.damage_rects,
            testing::ElementsAre(types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20})));
        ASSERT_EQ(
            render_args.release_fences[1].duplicate(ZX_RIGHT_SAME_RIGHTS, &frame4_render_finished),
            ZX_OK);
      }));
  EXPECT_CALL(*mock_display_coordinator_,
              SetLayerImage2(
                  testing::AllOf(MatchRequestField(SetLayerImage2, layer_id, Eq(d0_layer_id)),
                                 MatchRequestField(
                                     SetLayerImage2, wait_event_id,
                                     testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                                    Eq(display::kInvalidEventId.value())))),
                  _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(
      *mock_display_coordinator_,
      SetLayerImage2(
          testing::AllOf(
              MatchRequestField(SetLayerImage2, layer_id, Eq(d1_layer_id)),
              MatchRequestField(SetLayerImage2, wait_event_id,
                                testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                               testing::Ne(display::kInvalidEventId.value())))),
          _))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(
      display_compositor_->RenderFrame(
          4, zx::time_monotonic(4), both_displays, {}, {}, {}, [](const scheduling::Timestamps&) {},
          DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
      DisplayCompositor::RenderFrameResult::kGpuComposition);
  ASSERT_TRUE(frame4_render_finished.is_valid());
  EXPECT_EQ(frame4_render_finished.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  SyncCoordinatorChannel();

  // Frame 5: Both displays skip -> zero `Render()` calls, both receive `kInvalidEventId`, and
  // `OnReusedGpuFrame()` signals Frame 5's release fences immediately.
  std::vector<zx::event> frame5_release_fences = utils::CreateEventArray(1);
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  EXPECT_CALL(*mock_display_coordinator_,
              SetLayerImage2(
                  MatchRequestField(SetLayerImage2, wait_event_id,
                                    testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                                   Eq(display::kInvalidEventId.value()))),
                  _))
      .Times(2)
      .WillRepeatedly(Return());
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
  EXPECT_EQ(
      display_compositor_->RenderFrame(
          5, zx::time_monotonic(5), both_displays, utils::CopyZxHandleVector(frame5_release_fences),
          {}, {}, [](const scheduling::Timestamps&) {},
          DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
      DisplayCompositor::RenderFrameResult::kGpuComposition);
  EXPECT_TRUE(utils::IsEventSignalled(frame5_release_fences[0], ZX_EVENT_SIGNALED));
  SyncCoordinatorChannel();

  ClearSyntheticRenderTargets(setup1->display_id);
  ClearSyntheticRenderTargets(kDisplayId2);
  ExpectDisplayCleanup(/*num_displays=*/2);
}

TEST_F(DisplayCompositorTest, FailedGpuImportRebindForcesFullRenderAndRecordsOmission) {
  RebuildCompositor(ImageImporterImpl::Config{.worker_pool_size = 0});
  auto setup = CreateSingleDisplayGpuDamageSetup(/*vmo_count=*/1);

  // Use a fullscreen layer so full `curr.geometry.dest` damage promotes to `FullDamage` (empty
  // `render_args.damage_rects`).
  setup->layer.geometry =
      SrcToDest(types::RectangleF({.x = 0, .y = 0, .width = 128, .height = 256}),
                types::RectangleF({.x = 0,
                                   .y = 0,
                                   .width = static_cast<float>(setup->resolution.x),
                                   .height = static_cast<float>(setup->resolution.y)}),
                types::RotateFlip::kIdentity());

  auto make_gpu_failed_stub = []() {
    auto stub = StubClientImage::MakeDisplayReady();
    ImageImportTestPeer::SetGpuFailed(*stub.image, ImportImageError::kGpuImportFailed,
                                      ImportState::kReady);
    return stub;
  };
  auto failed_stub1 = make_gpu_failed_stub();
  auto failed_stub2 = make_gpu_failed_stub();

  auto run_gpu_frame = [&](uint64_t frame_num, bool first_commit, bool expect_omitted) {
    zx::event render_finished;
    EXPECT_CALL(*renderer_, Render(setup->render_targets[0], _, _))
        .Times(1)
        .WillOnce(testing::Invoke([&render_finished, expect_omitted](
                                      const ImageMetadata&, std::span<const ResolvedLayer>,
                                      const Renderer::RenderArgs& render_args) {
          EXPECT_TRUE(render_args.damage_rects.empty());
          ASSERT_EQ(render_args.release_fences.size(), 2u);
          ASSERT_EQ(render_args.release_fences[1].duplicate(ZX_RIGHT_SAME_RIGHTS, &render_finished),
                    ZX_OK);
          if (expect_omitted) {
            ASSERT_NE(render_args.omitted_layer_counts, nullptr);
            (*render_args.omitted_layer_counts)[OmittedLayerTracker::ReasonIndex(
                OmittedLayerReason::kGpuImportFailed)] += 1;
          }
        }));
    if (first_commit) {
      EXPECT_CALL(*mock_display_coordinator_, SetDisplayLayers(_, _)).Times(1).WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryConfig(_, _))
          .Times(1)
          .WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryPosition(_, _))
          .Times(1)
          .WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetLayerPrimaryAlpha(_, _))
          .Times(1)
          .WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, SetDisplayMode(_, _)).Times(1).WillOnce(Return());
      EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
          .Times(1)
          .WillOnce(
              testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
                completer.Reply(display::WireConfigResult::kOk);
              }));
    }
    EXPECT_CALL(*mock_display_coordinator_,
                SetLayerImage2(MatchRequestField(
                                   SetLayerImage2, wait_event_id,
                                   testing::Field(&fuchsia_hardware_display::wire::EventId::value,
                                                  testing::Ne(display::kInvalidEventId.value()))),
                               _))
        .Times(1)
        .WillOnce(Return());
    EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _)).Times(1).WillOnce(Return());
    EXPECT_EQ(display_compositor_->RenderFrame(
                  frame_num, zx::time_monotonic(frame_num),
                  std::span<const RenderData>(&setup->render_data, 1), {}, {}, {},
                  [](const scheduling::Timestamps&) {},
                  DisplayCompositor::RenderFrameTestArgs{.force_gpu_composition = true}),
              DisplayCompositor::RenderFrameResult::kGpuComposition);
    ASSERT_TRUE(render_finished.is_valid());
    EXPECT_EQ(render_finished.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
    RunLoopUntilIdle();
    SyncCoordinatorChannel();
  };

  // Frame 1: Healthy `kReady` image establishes initialized render target.
  ASSERT_NO_FATAL_FAILURE(run_gpu_frame(1, /*first_commit=*/true, /*expect_omitted=*/false));

  // Frame 2: Rebind to `kFailed` image with `content_serial + 1` and a small sub-rect hint. Must
  // force a full render (`damage_rects.empty()`) and record `kGpuImportFailed`.
  const std::array<types::Rectangle, 1> kSubHint = {
      types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
  };
  auto& img = std::get<ResolvedLayer::ImageContent>(setup->layer.content);
  img.image_id = failed_stub1.image->id();
  img.image = failed_stub1.image.get();
  img.content_serial = 2;
  img.hint_damage_rects = kSubHint;
  ASSERT_NO_FATAL_FAILURE(run_gpu_frame(2, /*first_commit=*/false, /*expect_omitted=*/true));
  EXPECT_EQ(display_compositor_->omitted_layer_tracker().TotalOmittedLayers(
                OmittedLayerReason::kGpuImportFailed),
            1u);

  // Frame 3: Re-establish a clean initialized render target with the healthy `kReady` image.
  img.image_id = setup->stub.image->id();
  img.image = setup->stub.image.get();
  img.content_serial = 3;
  img.hint_damage_rects = {};
  ASSERT_NO_FATAL_FAILURE(run_gpu_frame(3, /*first_commit=*/false, /*expect_omitted=*/false));

  // Frame 4: Rebind to `kFailed` image with `content_serial + 1` and `[{0, 0, 0, 0}]` no-damage
  // sentinel. Must NOT skip render; must force full render and record `kGpuImportFailed`.
  const std::array<types::Rectangle, 1> kNoDamageSentinel = {types::Rectangle()};
  img.image_id = failed_stub2.image->id();
  img.image = failed_stub2.image.get();
  img.content_serial = 4;
  img.hint_damage_rects = kNoDamageSentinel;
  ASSERT_NO_FATAL_FAILURE(run_gpu_frame(4, /*first_commit=*/false, /*expect_omitted=*/true));
  EXPECT_EQ(display_compositor_->omitted_layer_tracker().TotalOmittedLayers(
                OmittedLayerReason::kGpuImportFailed),
            2u);

  ClearSyntheticRenderTargets(setup->display_id);
  ExpectDisplayCleanup();
}

TEST_F(DisplayCompositorTest, AddDisplayRegistersConfigLatchedWithoutTickDemand) {
  const display::DisplayId kDisplayId(1);
  const glm::uvec2 kResolution(1024, 768);
  const DisplayInfo kDisplayInfo = {kResolution, {kPixelFormat}, kMaxDisplayLayersCount};
  const display::WireDisplayMode kVrrMode{
      .active_area = {.width = kResolution.x, .height = kResolution.y},
      .refresh_rate_millihertz = 120'000,
      .flags = fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate,
  };
  fuchsia_hardware_display_types::VrrConfig vrr_config;
  vrr_config.min_frame_interval(8'333'333);
  vrr_config.vsync_period(8'333'333);
  display::Display display({kDisplayId.ToFidl()}, kVrrMode, /*width_in_mm=*/0, /*height_in_mm=*/0,
                           kMaxDisplayLayersCount, {kPixelFormat}, std::move(vrr_config));

  std::vector<bool> vsync_enabled_requests;
  display.SetVsyncEnabledRequester(
      [&vsync_enabled_requests](bool enabled) { vsync_enabled_requests.push_back(enabled); });
  EXPECT_THAT(vsync_enabled_requests, testing::ElementsAre(false));

  AddDisplayWithExpectations(&display, kDisplayInfo);
  EXPECT_FALSE(display.vsync_ticks_requested());
  EXPECT_THAT(vsync_enabled_requests, testing::ElementsAre(false));

  display::WireConfigStamp committed_stamp = {
      .value = fuchsia_hardware_display::kInvalidConfigStampValue};
  EXPECT_CALL(*mock_display_coordinator_, CheckConfig(_))
      .Times(1)
      .WillOnce(testing::Invoke([](MockDisplayCoordinator::CheckConfigCompleter::Sync& completer) {
        completer.Reply(display::WireConfigResult::kOk);
      }));
  EXPECT_CALL(*mock_display_coordinator_, CommitConfig(_, _))
      .Times(1)
      .WillOnce(testing::Invoke(
          [&committed_stamp](
              fidl::WireServer<fuchsia_hardware_display::Coordinator>::CommitConfigRequestView req,
              MockDisplayCoordinator::CommitConfigCompleter::Sync&) {
            committed_stamp = req->stamp();
          }));

  bool callback_fired = false;
  zx::event release_fence = utils::CreateEvent();
  zx::event release_fence_copy;
  ASSERT_EQ(release_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &release_fence_copy), ZX_OK);
  std::vector<zx::event> release_fences;
  release_fences.push_back(std::move(release_fence));

  display_compositor_->RenderFrame(
      /*frame_number=*/1, zx::time_monotonic(1), std::span<const RenderData>(),
      std::move(release_fences), {}, {},
      [&callback_fired](const scheduling::Timestamps&) { callback_fired = true; });
  PumpLoops();
  ASSERT_NE(committed_stamp.value, fuchsia_hardware_display::kInvalidConfigStampValue);
  ASSERT_EQ(GetPendingApplyConfigs().size(), 1u);
  EXPECT_FALSE(callback_fired);

  // Dispatching `OnConfigLatched` on `display` retires the rendered frame and signals its
  // presentation callback and release fence.
  display.OnConfigLatched(zx::time_monotonic(100), committed_stamp);
  EXPECT_TRUE(callback_fired);
  EXPECT_TRUE(utils::IsEventSignalled(release_fence_copy, ZX_EVENT_SIGNALED));
  EXPECT_TRUE(GetPendingApplyConfigs().empty());

  // Destroying `DisplayCompositor` leaves an expired weak pointer in `display`'s callback table,
  // so subsequent `OnConfigLatched` calls safely no-op.
  ExpectDisplayCleanup();
  display_compositor_.reset();
  display.OnConfigLatched(zx::time_monotonic(200), {.value = committed_stamp.value + 1});
}

}  // namespace flatland::test
