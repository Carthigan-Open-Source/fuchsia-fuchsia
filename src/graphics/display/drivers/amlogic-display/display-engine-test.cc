// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/amlogic-display/display-engine.h"

#include <fidl/fuchsia.component.runner/cpp/fidl.h>
#include <fidl/fuchsia.images2/cpp/wire.h>
#include <fidl/fuchsia.sysmem2/cpp/wire_test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>
#include <lib/driver/incoming/cpp/namespace.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fdf/dispatcher.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/bti.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/resource.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls.h>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <initializer_list>
#include <limits>
#include <memory>
#include <span>
#include <string>
#include <utility>
#include <vector>

#include <fake-mmio-reg/fake-mmio-reg.h>
#include <fbl/algorithm.h>
#include <gtest/gtest.h>

#include "src/graphics/display/drivers/amlogic-display/board-resources.h"
#include "src/graphics/display/drivers/amlogic-display/common.h"
#include "src/graphics/display/drivers/amlogic-display/image-info.h"
#include "src/graphics/display/drivers/amlogic-display/pixel-grid-size2d.h"
#include "src/graphics/display/drivers/amlogic-display/rdma-regs.h"
#include "src/graphics/display/drivers/amlogic-display/rdma.h"
#include "src/graphics/display/drivers/amlogic-display/structured_config.h"
#include "src/graphics/display/drivers/amlogic-display/vout-dsi.h"
#include "src/graphics/display/drivers/amlogic-display/vpp-regs.h"
#include "src/graphics/display/drivers/amlogic-display/vpu-regs.h"
#include "src/graphics/display/drivers/amlogic-display/vpu.h"
#include "src/graphics/display/lib/api-protocols/cpp/display-engine-events-fidl.h"
#include "src/graphics/display/lib/api-types/cpp/alpha-mode.h"
#include "src/graphics/display/lib/api-types/cpp/color-conversion.h"
#include "src/graphics/display/lib/api-types/cpp/color.h"
#include "src/graphics/display/lib/api-types/cpp/config-check-result.h"
#include "src/graphics/display/lib/api-types/cpp/coordinate-transformation.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-capture-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/driver-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-layer.h"
#include "src/graphics/display/lib/api-types/cpp/image-metadata.h"
#include "src/graphics/display/lib/api-types/cpp/image-tiling-type.h"
#include "src/graphics/display/lib/api-types/cpp/mode-id.h"
#include "src/graphics/display/lib/api-types/cpp/pixel-format.h"
#include "src/graphics/display/lib/api-types/cpp/rectangle.h"
#include "src/graphics/display/lib/driver-utils/poll-until.h"
#include "src/lib/fsl/handles/object_info.h"
#include "src/lib/testing/predicates/status.h"

namespace amlogic_display {

namespace {

// TODO(https://fxbug.dev/42072949): Consider creating and using a unified set of sysmem
// testing doubles instead of writing fakes for each display driver test.
class FakeBufferCollectionBase
    : public fidl::testing::WireTestBase<fuchsia_sysmem2::BufferCollection> {
 public:
  FakeBufferCollectionBase() = default;
  ~FakeBufferCollectionBase() override = default;

  virtual void VerifyBufferCollectionConstraints(
      const fuchsia_sysmem2::wire::BufferCollectionConstraints& constraints) = 0;
  virtual void VerifyName(const std::string& name) = 0;

  void SetConstraints(SetConstraintsRequestView request,
                      SetConstraintsCompleter::Sync& completer) override {
    if (!request->has_constraints()) {
      return;
    }
    VerifyBufferCollectionConstraints(request->constraints());
    set_constraints_called_ = true;
  }

  void SetName(SetNameRequestView request, SetNameCompleter::Sync& completer) override {
    EXPECT_EQ(10u, request->priority());
    VerifyName(std::string(request->name().data(), request->name().size()));
    set_name_called_ = true;
  }

  void CheckAllBuffersAllocated(CheckAllBuffersAllocatedCompleter::Sync& completer) override {
    completer.Reply(fit::ok());
  }

  void WaitForAllBuffersAllocated(WaitForAllBuffersAllocatedCompleter::Sync& completer) override {
    zx::vmo vmo;
    EXPECT_OK(zx::vmo::create(zx_system_get_page_size(), 0u, &vmo));
    auto collection = fuchsia_sysmem2::wire::BufferCollectionInfo::Builder(arena_)
                          .buffers(std::vector{fuchsia_sysmem2::wire::VmoBuffer::Builder(arena_)
                                                   .vmo(std::move(vmo))
                                                   .vmo_usable_start(0)
                                                   .Build()})
                          .settings(fuchsia_sysmem2::wire::SingleBufferSettings::Builder(arena_)
                                        .image_format_constraints(image_format_constraints_)
                                        .Build())
                          .Build();
    auto response =
        fuchsia_sysmem2::wire::BufferCollectionWaitForAllBuffersAllocatedResponse::Builder(arena_)
            .buffer_collection_info(collection)
            .Build();
    completer.Reply(fit::ok(&response));
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    EXPECT_TRUE(false);
  }

  void set_allocated_image_format_constraints(
      const fuchsia_sysmem2::wire::ImageFormatConstraints& image_format_constraints) {
    image_format_constraints_ = image_format_constraints;
  }
  bool set_constraints_called() const { return set_constraints_called_; }
  bool set_name_called() const { return set_name_called_; }

 private:
  fidl::Arena<fidl::kDefaultArenaInitialCapacity> arena_;
  bool set_constraints_called_ = false;
  bool set_name_called_ = false;
  fuchsia_sysmem2::wire::ImageFormatConstraints image_format_constraints_;
};

class FakeBufferCollection : public FakeBufferCollectionBase {
 public:
  explicit FakeBufferCollection(
      const std::vector<fuchsia_images2::wire::PixelFormat>& pixel_format_types =
          {fuchsia_images2::wire::PixelFormat::kB8G8R8A8,
           fuchsia_images2::wire::PixelFormat::kR8G8B8A8})
      : supported_pixel_format_types_(pixel_format_types) {
    set_allocated_image_format_constraints(
        fuchsia_sysmem2::wire::ImageFormatConstraints::Builder(arena_)
            .pixel_format(fuchsia_images2::wire::PixelFormat::kB8G8R8A8)
            .pixel_format_modifier(fuchsia_images2::wire::PixelFormatModifier::kLinear)
            .min_size(fuchsia_math::wire::SizeU{.width = 1, .height = 4})
            .min_bytes_per_row(4096)
            .Build());
  }
  ~FakeBufferCollection() override = default;

  void VerifyBufferCollectionConstraints(
      const fuchsia_sysmem2::wire::BufferCollectionConstraints& constraints) override {
    EXPECT_TRUE(constraints.buffer_memory_constraints().inaccessible_domain_supported());
    EXPECT_FALSE(constraints.buffer_memory_constraints().cpu_domain_supported());
    EXPECT_EQ(64u, constraints.image_format_constraints().at(0).bytes_per_row_divisor());

    size_t expected_format_constraints_count = 0u;
    const std::span<const fuchsia_sysmem2::wire::ImageFormatConstraints> image_format_constraints(
        constraints.image_format_constraints().data(),
        constraints.image_format_constraints().size());

    const bool has_bgra =
        std::find(supported_pixel_format_types_.begin(), supported_pixel_format_types_.end(),
                  fuchsia_images2::wire::PixelFormat::kB8G8R8A8) !=
        supported_pixel_format_types_.end();
    if (has_bgra) {
      expected_format_constraints_count += 2;
      const bool image_constraints_contains_bgra32_and_linear = std::any_of(
          image_format_constraints.begin(), image_format_constraints.end(),
          [](const fuchsia_sysmem2::wire::ImageFormatConstraints& format) {
            return format.pixel_format() == fuchsia_images2::wire::PixelFormat::kB8G8R8A8 &&
                   format.pixel_format_modifier() ==
                       fuchsia_images2::wire::PixelFormatModifier::kLinear;
          });
      EXPECT_TRUE(image_constraints_contains_bgra32_and_linear);
    }

    const bool has_rgba =
        std::find(supported_pixel_format_types_.begin(), supported_pixel_format_types_.end(),
                  fuchsia_images2::wire::PixelFormat::kR8G8B8A8) !=
        supported_pixel_format_types_.end();
    if (has_rgba) {
      expected_format_constraints_count += 4;
      const bool image_constraints_contains_rgba32_and_linear = std::any_of(
          image_format_constraints.begin(), image_format_constraints.end(),
          [](const fuchsia_sysmem2::wire::ImageFormatConstraints& format) {
            return format.pixel_format() == fuchsia_images2::wire::PixelFormat::kR8G8B8A8 &&
                   format.pixel_format_modifier() ==
                       fuchsia_images2::wire::PixelFormatModifier::kLinear;
          });
      EXPECT_TRUE(image_constraints_contains_rgba32_and_linear);
      const bool image_constraints_contains_rgba32_and_afbc_16x16 = std::any_of(
          image_format_constraints.begin(), image_format_constraints.end(),
          [](const fuchsia_sysmem2::wire::ImageFormatConstraints& format) {
            return format.pixel_format() == fuchsia_images2::wire::PixelFormat::kR8G8B8A8 &&
                   format.pixel_format_modifier() ==
                       fuchsia_images2::wire::PixelFormatModifier::kArmAfbc16X16SplitBlockSparseYuv;
          });
      EXPECT_TRUE(image_constraints_contains_rgba32_and_afbc_16x16);
    }

    EXPECT_EQ(expected_format_constraints_count, constraints.image_format_constraints().size());
  }

  void VerifyName(const std::string& name) override { EXPECT_EQ(name, "Display"); }

 private:
  fidl::Arena<fidl::kDefaultArenaInitialCapacity> arena_;
  std::vector<fuchsia_images2::wire::PixelFormat> supported_pixel_format_types_;
};

class FakeBufferCollectionForCapture : public FakeBufferCollectionBase {
 public:
  FakeBufferCollectionForCapture() {
    set_allocated_image_format_constraints(
        fuchsia_sysmem2::wire::ImageFormatConstraints::Builder(arena_)
            .pixel_format(fuchsia_images2::wire::PixelFormat::kB8G8R8)
            .pixel_format_modifier(fuchsia_images2::wire::PixelFormatModifier::kLinear)
            .min_size(fuchsia_math::wire::SizeU{.width = 1, .height = 4})
            .min_bytes_per_row(4096)
            .Build());
  }
  ~FakeBufferCollectionForCapture() override = default;

  void VerifyBufferCollectionConstraints(
      const fuchsia_sysmem2::wire::BufferCollectionConstraints& constraints) override {
    EXPECT_TRUE(constraints.buffer_memory_constraints().inaccessible_domain_supported());
    EXPECT_FALSE(constraints.buffer_memory_constraints().cpu_domain_supported());
    EXPECT_EQ(64u, constraints.image_format_constraints().at(0).bytes_per_row_divisor());

    size_t expected_format_constraints_count = 1u;
    EXPECT_EQ(expected_format_constraints_count, constraints.image_format_constraints().size());

    const auto& image_format_constraints = constraints.image_format_constraints();
    EXPECT_EQ(image_format_constraints.at(0).pixel_format(),
              fuchsia_images2::wire::PixelFormat::kB8G8R8);
    EXPECT_TRUE(image_format_constraints.at(0).has_pixel_format_modifier());
    EXPECT_EQ(image_format_constraints.at(0).pixel_format_modifier(),
              fuchsia_images2::wire::PixelFormatModifier::kLinear);
  }

  void VerifyName(const std::string& name) override { EXPECT_EQ(name, "Display capture"); }

 private:
  fidl::Arena<fidl::kDefaultArenaInitialCapacity> arena_;
};

// This class is thread-unsafe. It must be created, used and destroyed in the
// `dispatcher` passed in the constructor.
class FakeAllocator : public fidl::testing::WireTestBase<fuchsia_sysmem2::Allocator> {
 public:
  using FakeBufferCollectionBuilder =
      fit::function<std::unique_ptr<FakeBufferCollectionBase>(void)>;

  FakeAllocator() = default;

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_sysmem2::Allocator> server_end) {
    ZX_ASSERT(dispatcher != nullptr);
    dispatcher_ = dispatcher;
    binding_.emplace(dispatcher_, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void set_fake_buffer_collection_builder(FakeBufferCollectionBuilder builder) {
    fake_buffer_collection_builder_ = std::move(builder);
  }

  void BindSharedCollection(BindSharedCollectionRequestView request,
                            BindSharedCollectionCompleter::Sync& completer) override {
    ZX_ASSERT(fake_buffer_collection_builder_ != nullptr);
    auto buffer_collection_id = next_buffer_collection_id_++;

    auto fake_buffer_collection = fake_buffer_collection_builder_();
    auto binding = std::make_unique<fidl::ServerBinding<fuchsia_sysmem2::BufferCollection>>(
        dispatcher_, std::move(request->buffer_collection_request()), fake_buffer_collection.get(),
        [this, buffer_collection_id](FakeBufferCollectionBase*, fidl::UnbindInfo) {
          inactive_buffer_collection_tokens_.push_back(
              std::move(active_buffer_collections_[buffer_collection_id].token_client));
          active_buffer_collections_.erase(buffer_collection_id);
        });

    active_buffer_collections_[buffer_collection_id] = {
        .token_client = std::move(request->token()),
        .fake_buffer_collection = std::move(fake_buffer_collection),
        .binding = std::move(binding),
    };
  }

  FakeBufferCollectionBase* GetMostRecentBufferCollection() {
    const display::DriverBufferCollectionId most_recent_collection_id(
        next_buffer_collection_id_.value() - 1);
    if (active_buffer_collections_.find(most_recent_collection_id) ==
        active_buffer_collections_.end()) {
      return nullptr;
    }
    return active_buffer_collections_.at(most_recent_collection_id).fake_buffer_collection.get();
  }

  std::vector<fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionToken>>
  GetActiveBufferCollectionTokenClients() const {
    std::vector<fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionToken>>
        unowned_token_clients;
    unowned_token_clients.reserve(active_buffer_collections_.size());

    for (const auto& kv : active_buffer_collections_) {
      unowned_token_clients.push_back(kv.second.token_client);
    }
    return unowned_token_clients;
  }

  std::vector<fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionToken>>
  GetInactiveBufferCollectionTokenClients() const {
    std::vector<fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionToken>>
        unowned_token_clients;
    unowned_token_clients.reserve(inactive_buffer_collection_tokens_.size());

    for (const auto& token : inactive_buffer_collection_tokens_) {
      unowned_token_clients.push_back(token);
    }
    return unowned_token_clients;
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    EXPECT_TRUE(false);
  }

 private:
  struct BufferCollection {
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token_client;
    std::unique_ptr<FakeBufferCollectionBase> fake_buffer_collection;
    std::unique_ptr<fidl::ServerBinding<fuchsia_sysmem2::BufferCollection>> binding;
  };

  std::unordered_map<display::DriverBufferCollectionId, BufferCollection>
      active_buffer_collections_;
  std::vector<fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>>
      inactive_buffer_collection_tokens_;

  display::DriverBufferCollectionId next_buffer_collection_id_ =
      display::DriverBufferCollectionId(0);
  FakeBufferCollectionBuilder fake_buffer_collection_builder_ = nullptr;

  async_dispatcher_t* dispatcher_ = nullptr;
  std::optional<fidl::ServerBinding<fuchsia_sysmem2::Allocator>> binding_;
};

// This class is thread-unsafe. It must be created, used and destroyed in the
// `dispatcher` passed in the constructor.
class FakeCanvas : public fidl::WireServer<fuchsia_hardware_amlogiccanvas::Device> {
 public:
  FakeCanvas() = default;

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_hardware_amlogiccanvas::Device> server_end) {
    binding_.emplace(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void Config(ConfigRequestView request, ConfigCompleter::Sync& completer) override {
    // The driver treats canvas index 0 as invalid for capture images
    // (https://fxbug.dev/42082204), so never hand it out.
    for (size_t i = 1; i < std::size(in_use_); i++) {
      ZX_DEBUG_ASSERT_MSG(i <= std::numeric_limits<uint8_t>::max(),
                          "Canvas index out of range: %zu", i);
      if (!in_use_[i]) {
        in_use_[i] = true;
        completer.ReplySuccess(static_cast<uint8_t>(i));
        return;
      }
    }
    completer.ReplyError(ZX_ERR_NO_MEMORY);
  }

  void Free(FreeRequestView request, FreeCompleter::Sync& completer) override {
    EXPECT_TRUE(in_use_[request->canvas_idx]);
    in_use_[request->canvas_idx] = false;
    completer.ReplySuccess();
  }

  void CheckThatNoEntriesInUse() {
    for (uint32_t i = 0; i < std::size(in_use_); i++) {
      EXPECT_FALSE(in_use_[i]);
    }
  }

 private:
  static constexpr uint32_t kCanvasEntries = 256;
  bool in_use_[kCanvasEntries] = {};
  std::optional<fidl::ServerBinding<fuchsia_hardware_amlogiccanvas::Device>> binding_;
};

class TestDriver : public fdf::DriverBase2 {
 public:
  TestDriver() : fdf::DriverBase2("test-driver") {}

  zx::result<> Start(fdf::DriverContext context) override {
    incoming_namespace_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());
    return zx::ok();
  }

  const std::shared_ptr<fdf::Namespace>& incoming_namespace() const { return incoming_namespace_; }

  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(fdf_internal::DriverServer2<TestDriver>::initialize,
                                          fdf_internal::DriverServer2<TestDriver>::destroy);
  }

 private:
  std::shared_ptr<fdf::Namespace> incoming_namespace_;
};

class AmlogicDisplayTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();

    // 1. Configure and serve FakePDev
    fdf_fake::FakePDev::Config config;
    config.use_fake_bti = true;
    fake_pdev_.SetConfig(std::move(config));

    auto pdev_handler = fake_pdev_.GetInstanceHandler(dispatcher);
    zx::result<> status = to_driver_vfs.AddService<fuchsia_hardware_platform_device::Service>(
        std::move(pdev_handler), "pdev");
    if (status.is_error()) {
      return status;
    }

    // 2. Serve FakeCanvas under service name "canvas" using Bind()
    fuchsia_hardware_amlogiccanvas::Service::InstanceHandler canvas_handler({
        .device =
            [this, dispatcher](fidl::ServerEnd<fuchsia_hardware_amlogiccanvas::Device> server_end) {
              canvas_.Bind(dispatcher, std::move(server_end));
            },
    });
    status = to_driver_vfs.AddService<fuchsia_hardware_amlogiccanvas::Service>(
        std::move(canvas_handler), "canvas");
    if (status.is_error()) {
      return status;
    }

    // 3. Serve FakeAllocator using Bind()
    status = to_driver_vfs.component().AddUnmanagedProtocol<fuchsia_sysmem2::Allocator>(
        [this, dispatcher](fidl::ServerEnd<fuchsia_sysmem2::Allocator> server_end) {
          allocator_.Bind(dispatcher, std::move(server_end));
        });
    if (status.is_error()) {
      return status;
    }

    return zx::ok();
  }

  FakeAllocator& allocator() { return allocator_; }
  FakeCanvas& canvas() { return canvas_; }

 private:
  fdf_fake::FakePDev fake_pdev_;
  FakeAllocator allocator_;
  FakeCanvas canvas_;
};

struct TestConfig {
  using DriverType = TestDriver;
  using EnvironmentType = AmlogicDisplayTestEnvironment;
};

class FakeSysmemTest : public testing::Test {
 public:
  static constexpr int kWidth = 1024;
  static constexpr int kHeight = 600;

  void SetUp() override {
    zx::result<> start_result = driver_test_.StartDriver();
    ASSERT_OK(start_result);

    display_engine_ = std::make_unique<DisplayEngine>(driver_test_.driver()->incoming_namespace(),
                                                      &engine_events_, structured_config::Config());
    ASSERT_EQ(display_engine_->GetCommonProtocolsAndResources(), ZX_OK);

    display_engine_->SetFormatSupportCheck([](auto) { return true; });

    zx::result<std::unique_ptr<VoutDsi>> create_dsi_vout_result =
        VoutDsi::CreateForTesting(display::PanelType::kBoeTv070wsmFitipowerJd9364Astro);
    ASSERT_OK(create_dsi_vout_result);
    display_engine_->SetVoutForTesting(std::move(create_dsi_vout_result).value());

    PixelGridSize2D layer_image_size = {
        .width = kWidth,
        .height = kHeight,
    };
    PixelGridSize2D display_contents_size = {
        .width = kWidth,
        .height = kHeight,
    };
    zx::result<std::unique_ptr<VideoInputUnit>> video_input_unit_result =
        VideoInputUnit::CreateForTesting(vpu_mmio_.GetMmioBuffer(), /*rdma=*/nullptr,
                                         layer_image_size, display_contents_size);
    ASSERT_OK(video_input_unit_result);
    display_engine_->SetVideoInputUnitForTesting(std::move(video_input_unit_result).value());

    SetBufferCollectionBuilder([] {
      // Allocate importable primary Image by default.
      const std::vector<fuchsia_images2::wire::PixelFormat> kPixelFormats = {
          fuchsia_images2::wire::PixelFormat::kB8G8R8A8,
          fuchsia_images2::wire::PixelFormat::kR8G8B8A8};
      return std::make_unique<FakeBufferCollection>(kPixelFormats);
    });
  }

  void TearDown() override {
    display_engine_.reset();
    zx::result<> stop_result = driver_test_.StopDriver();
    ASSERT_OK(stop_result);
  }

  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> ImportBufferCollection(
      display::DriverBufferCollectionId id) {
    auto [token_client, token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    EXPECT_OK(display_engine_->ImportBufferCollection(id, std::move(token_client)));
    return std::move(token_server);
  }

  void SetBufferCollectionBuilder(FakeAllocator::FakeBufferCollectionBuilder builder) {
    driver_test_.RunInEnvironmentTypeContext(
        [builder = std::move(builder)](AmlogicDisplayTestEnvironment& env) mutable {
          env.allocator().set_fake_buffer_collection_builder(std::move(builder));
        });
  }

  void SetBufferCollectionBuilderForCapture() {
    SetBufferCollectionBuilder([] { return std::make_unique<FakeBufferCollectionForCapture>(); });
  }

  void PollUntilActiveTokensCount(size_t expected_count) {
    EXPECT_TRUE(display::PollUntil(
        [&]() {
          return driver_test_.RunInEnvironmentTypeContext<bool>(
              [expected_count](AmlogicDisplayTestEnvironment& env) {
                return env.allocator().GetActiveBufferCollectionTokenClients().size() ==
                       expected_count;
              });
        },
        zx::msec(5), 1000));
  }

  void VerifyTokenIsActive(const zx::channel& token_server_channel) {
    auto [server_koid, server_related_koid] = fsl::GetKoids(token_server_channel.get());
    driver_test_.RunInEnvironmentTypeContext([&](AmlogicDisplayTestEnvironment& env) {
      auto active_buffer_token_clients = env.allocator().GetActiveBufferCollectionTokenClients();
      ASSERT_EQ(active_buffer_token_clients.size(), 1u);

      auto [client_koid, client_related_koid] =
          fsl::GetKoids(active_buffer_token_clients[0].channel()->get());
      EXPECT_NE(client_koid, ZX_KOID_INVALID);
      EXPECT_NE(client_related_koid, ZX_KOID_INVALID);
      EXPECT_EQ(client_koid, server_related_koid);
      EXPECT_EQ(server_koid, client_related_koid);

      auto inactive_buffer_token_clients =
          env.allocator().GetInactiveBufferCollectionTokenClients();
      EXPECT_EQ(inactive_buffer_token_clients.size(), 0u);
    });
  }

  void VerifyTokenIsInactive(const zx::channel& token_server_channel) {
    auto [server_koid, server_related_koid] = fsl::GetKoids(token_server_channel.get());
    driver_test_.RunInEnvironmentTypeContext([&](AmlogicDisplayTestEnvironment& env) {
      auto active_buffer_token_clients = env.allocator().GetActiveBufferCollectionTokenClients();
      EXPECT_EQ(active_buffer_token_clients.size(), 0u);

      auto inactive_buffer_token_clients =
          env.allocator().GetInactiveBufferCollectionTokenClients();
      ASSERT_EQ(inactive_buffer_token_clients.size(), 1u);

      auto [client_koid, client_related_koid] =
          fsl::GetKoids(inactive_buffer_token_clients[0].channel()->get());
      EXPECT_NE(client_koid, ZX_KOID_INVALID);
      EXPECT_NE(client_related_koid, ZX_KOID_INVALID);
      EXPECT_EQ(client_koid, server_related_koid);
      EXPECT_EQ(server_koid, client_related_koid);
    });
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;

  fdf_testing::ForegroundDriverTest<TestConfig> driver_test_;

  display::DisplayEngineEventsFidl engine_events_;

  ddk_fake::FakeMmioRegRegion vpu_mmio_ =
      ddk_fake::FakeMmioRegRegion(/*reg_size=*/4, /*reg_count=*/0x10000);

  std::unique_ptr<DisplayEngine> display_engine_;
};

TEST_F(FakeSysmemTest, ImportBufferCollection) {
  constexpr display::DriverBufferCollectionId kValidBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token1_server =
      ImportBufferCollection(kValidBufferCollectionId);

  // `driver_buffer_collection_id` must be unused.
  auto [token2_client, token2_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  EXPECT_STATUS(
      display_engine_->ImportBufferCollection(kValidBufferCollectionId, std::move(token2_client)),
      zx::error(ZX_ERR_ALREADY_EXISTS));

  PollUntilActiveTokensCount(1);

  // Verify that the current buffer collection token is used (active).
  VerifyTokenIsActive(token1_server.channel());

  // Test ReleaseBufferCollection().
  constexpr display::DriverBufferCollectionId kInvalidBufferCollectionId(2);
  EXPECT_STATUS(display_engine_->ReleaseBufferCollection(kInvalidBufferCollectionId),
                zx::error(ZX_ERR_NOT_FOUND));
  EXPECT_OK(display_engine_->ReleaseBufferCollection(kValidBufferCollectionId));

  PollUntilActiveTokensCount(0);

  // Verify that the current buffer collection token is released (inactive).
  VerifyTokenIsInactive(token1_server.channel());
}

TEST_F(FakeSysmemTest, ImportImage) {
  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  static constexpr display::ImageBufferUsage kDisplayUsage({
      .tiling_type = display::ImageTilingType::kLinear,
  });
  EXPECT_OK(display_engine_->SetBufferCollectionConstraints(kDisplayUsage, kBufferCollectionId));

  constexpr display::DriverBufferCollectionId kInvalidBufferCollectionId(100);
  EXPECT_STATUS(
      display_engine_->SetBufferCollectionConstraints(kDisplayUsage, kInvalidBufferCollectionId),
      zx::error(ZX_ERR_NOT_FOUND));

  // Invalid import: Bad image type.
  static constexpr display::ImageMetadata kInvalidTilingMetadata({
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kCapture,
  });
  EXPECT_STATUS(display_engine_->ImportImage(kInvalidTilingMetadata, kBufferCollectionId,
                                             /*buffer_index=*/0),
                zx::error(ZX_ERR_INVALID_ARGS));

  // Invalid import: Invalid collection ID.
  static constexpr display::ImageMetadata kDisplayImageMetadata({
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  });
  EXPECT_STATUS(display_engine_->ImportImage(kDisplayImageMetadata, kInvalidBufferCollectionId,
                                             /*buffer_index=*/0),
                zx::error(ZX_ERR_NOT_FOUND));

  // Invalid import: Invalid buffer collection index.
  constexpr uint64_t kInvalidBufferIndex = 100u;
  EXPECT_STATUS(
      display_engine_->ImportImage(kDisplayImageMetadata, kBufferCollectionId, kInvalidBufferIndex),
      zx::error(ZX_ERR_OUT_OF_RANGE));

  // Valid import.
  zx::result<display::DriverImageId> successful_import_result =
      display_engine_->ImportImage(kDisplayImageMetadata, kBufferCollectionId,
                                   /*buffer_index=*/0);
  ASSERT_TRUE(successful_import_result.is_ok());
  display::DriverImageId driver_image_id = std::move(successful_import_result).value();
  EXPECT_NE(driver_image_id, display::kInvalidDriverImageId);

  // Release the image.
  display_engine_->ReleaseImage(driver_image_id);

  EXPECT_OK(display_engine_->ReleaseBufferCollection(kBufferCollectionId));
}

TEST_F(FakeSysmemTest, ImportImageForCapture) {
  SetBufferCollectionBuilderForCapture();

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  // Driver sets BufferCollection buffer memory constraints.
  static constexpr display::ImageBufferUsage kCaptureUsage({
      .tiling_type = display::ImageTilingType::kCapture,
  });
  EXPECT_OK(display_engine_->SetBufferCollectionConstraints(kCaptureUsage, kBufferCollectionId));

  // Invalid import: invalid buffer collection ID.
  const display::DriverBufferCollectionId kInvalidBufferCollectionId(100);
  EXPECT_STATUS(display_engine_->ImportImageForCapture(kInvalidBufferCollectionId,
                                                       /*buffer_index=*/0),
                zx::error(ZX_ERR_NOT_FOUND));

  // Invalid import: index out of range.
  const uint64_t kInvalidIndex = 100;
  EXPECT_STATUS(display_engine_->ImportImageForCapture(kBufferCollectionId, kInvalidIndex),
                zx::error(ZX_ERR_OUT_OF_RANGE));

  // Valid import.
  zx::result<display::DriverCaptureImageId> successful_import_result =
      display_engine_->ImportImageForCapture(kBufferCollectionId,
                                             /*buffer_index=*/0);
  ASSERT_OK(successful_import_result);
  display::DriverCaptureImageId capture_image_id = std::move(successful_import_result).value();
  EXPECT_NE(capture_image_id, display::kInvalidDriverCaptureImageId);

  // Release the image.
  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id));

  EXPECT_OK(display_engine_->ReleaseBufferCollection(kBufferCollectionId));
}

TEST_F(FakeSysmemTest, SysmemRequirements) {
  std::atomic<FakeBufferCollectionBase*> collection = nullptr;
  SetBufferCollectionBuilder([&collection] {
    const std::vector<fuchsia_images2::wire::PixelFormat> kPixelFormats = {
        fuchsia_images2::wire::PixelFormat::kB8G8R8A8,
        fuchsia_images2::wire::PixelFormat::kR8G8B8A8};
    auto new_buffer_collection = std::make_unique<FakeBufferCollection>(kPixelFormats);
    collection.store(new_buffer_collection.get());
    return new_buffer_collection;
  });

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  EXPECT_TRUE(display::PollUntil([&] { return collection.load() != nullptr; }, zx::msec(5), 1000));

  static constexpr display::ImageBufferUsage kDisplayUsage({
      .tiling_type = display::ImageTilingType::kLinear,
  });
  EXPECT_OK(display_engine_->SetBufferCollectionConstraints(kDisplayUsage, kBufferCollectionId));

  EXPECT_TRUE(display::PollUntil(
      [&] {
        return driver_test_.RunInEnvironmentTypeContext<bool>(
            [&](AmlogicDisplayTestEnvironment& env) {
              FakeBufferCollectionBase* col = collection.load();
              return col != nullptr && col->set_constraints_called();
            });
      },
      zx::msec(5), 1000));

  EXPECT_TRUE(
      driver_test_.RunInEnvironmentTypeContext<bool>([&](AmlogicDisplayTestEnvironment& env) {
        FakeBufferCollectionBase* col = collection.load();
        return col != nullptr && col->set_name_called();
      }));
}

TEST_F(FakeSysmemTest, SysmemRequirements_BgraOnly) {
  std::atomic<FakeBufferCollectionBase*> collection = nullptr;
  SetBufferCollectionBuilder([&collection] {
    const std::vector<fuchsia_images2::wire::PixelFormat> kPixelFormats = {
        fuchsia_images2::wire::PixelFormat::kB8G8R8A8,
    };
    auto new_buffer_collection = std::make_unique<FakeBufferCollection>(kPixelFormats);
    collection.store(new_buffer_collection.get());
    return new_buffer_collection;
  });
  display_engine_->SetFormatSupportCheck(
      [](display::PixelFormat format) { return format == display::PixelFormat::kB8G8R8A8; });

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  EXPECT_TRUE(display::PollUntil([&] { return collection.load() != nullptr; }, zx::msec(5), 1000));

  static constexpr display::ImageBufferUsage kDisplayUsage({
      .tiling_type = display::ImageTilingType::kLinear,
  });
  EXPECT_OK(display_engine_->SetBufferCollectionConstraints(kDisplayUsage, kBufferCollectionId));

  EXPECT_TRUE(display::PollUntil(
      [&] {
        return driver_test_.RunInEnvironmentTypeContext<bool>(
            [&](AmlogicDisplayTestEnvironment& env) {
              FakeBufferCollectionBase* col = collection.load();
              return col != nullptr && col->set_constraints_called();
            });
      },
      zx::msec(5), 1000));

  EXPECT_TRUE(
      driver_test_.RunInEnvironmentTypeContext<bool>([&](AmlogicDisplayTestEnvironment& env) {
        FakeBufferCollectionBase* col = collection.load();
        return col != nullptr && col->set_name_called();
      }));
}

TEST(AmlogicDisplay, FloatToFix3_10) {
  EXPECT_EQ(0x0000u, VideoInputUnit::FloatToFixed3_10(0.0f));
  EXPECT_EQ(0x0066u, VideoInputUnit::FloatToFixed3_10(0.1f));
  EXPECT_EQ(0x1f9au, VideoInputUnit::FloatToFixed3_10(-0.1f));
  // Test for maximum positive (<4)
  EXPECT_EQ(0x0FFFu, VideoInputUnit::FloatToFixed3_10(4.0f));
  EXPECT_EQ(0x0FFFu, VideoInputUnit::FloatToFixed3_10(40.0f));
  EXPECT_EQ(0x0FFFu, VideoInputUnit::FloatToFixed3_10(3.9999f));
  // Test for minimum negative (>= -4)
  EXPECT_EQ(0x1000u, VideoInputUnit::FloatToFixed3_10(-4.0f));
  EXPECT_EQ(0x1000u, VideoInputUnit::FloatToFixed3_10(-14.0f));
}

TEST(AmlogicDisplay, FloatToFixed2_10) {
  EXPECT_EQ(0x0000u, VideoInputUnit::FloatToFixed2_10(0.0f));
  EXPECT_EQ(0x0066u, VideoInputUnit::FloatToFixed2_10(0.1f));
  EXPECT_EQ(0x0f9au, VideoInputUnit::FloatToFixed2_10(-0.1f));
  // Test for maximum positive (<2)
  EXPECT_EQ(0x07FFu, VideoInputUnit::FloatToFixed2_10(2.0f));
  EXPECT_EQ(0x07FFu, VideoInputUnit::FloatToFixed2_10(20.0f));
  EXPECT_EQ(0x07FFu, VideoInputUnit::FloatToFixed2_10(1.9999f));
  // Test for minimum negative (>= -2)
  EXPECT_EQ(0x0800u, VideoInputUnit::FloatToFixed2_10(-2.0f));
  EXPECT_EQ(0x0800u, VideoInputUnit::FloatToFixed2_10(-14.0f));
}

TEST_F(FakeSysmemTest, NoLeakCaptureCanvas) {
  SetBufferCollectionBuilderForCapture();

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  zx::result<display::DriverCaptureImageId> successful_import_result =
      display_engine_->ImportImageForCapture(kBufferCollectionId,
                                             /*buffer_index=*/0);
  ASSERT_OK(successful_import_result);
  display::DriverCaptureImageId capture_image_id = std::move(successful_import_result).value();
  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id));

  driver_test_.RunInEnvironmentTypeContext(
      [](AmlogicDisplayTestEnvironment& env) { env.canvas().CheckThatNoEntriesInUse(); });
}

// Builds a fullscreen image layer for the panel used by `FakeSysmemTest`.
display::DriverLayer MakePanelImageLayer(display::DriverImageId image_id) {
  constexpr int32_t kPanelWidth = 600;
  constexpr int32_t kPanelHeight = 1024;
  return display::DriverLayer({
      .display_destination =
          display::Rectangle({.x = 0, .y = 0, .width = kPanelWidth, .height = kPanelHeight}),
      .image_source =
          display::Rectangle({.x = 0, .y = 0, .width = kPanelWidth, .height = kPanelHeight}),
      .image_id = image_id,
      .image_metadata = display::ImageMetadata({
          .width = kPanelWidth,
          .height = kPanelHeight,
          .tiling_type = display::ImageTilingType::kLinear,
      }),
      .fallback_color = display::Color({
          .format = display::PixelFormat::kB8G8R8A8,
          .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0, 0, 0, 0, 0},
      }),
  });
}

TEST_F(FakeSysmemTest, StartCaptureRejectsUnknownCaptureImageHandles) {
  display_engine_->SetDisplayAttachedForTesting(true);

  // Import a display image so a display image ID exists that must not resolve
  // in the capture namespace.
  constexpr display::DriverBufferCollectionId kDisplayCollectionId(1);
  auto display_token = ImportBufferCollection(kDisplayCollectionId);
  zx::result<display::DriverImageId> display_import = display_engine_->ImportImage(
      MakePanelImageLayer(display::kInvalidDriverImageId).image_metadata(), kDisplayCollectionId,
      /*buffer_index=*/0);
  ASSERT_OK(display_import);
  EXPECT_EQ(display_import.value(), display::DriverImageId(1));

  EXPECT_STATUS(
      display_engine_->StartCapture(display::DriverCaptureImageId(display_import->value())),
      zx::error(ZX_ERR_NOT_FOUND));
  EXPECT_STATUS(display_engine_->StartCapture(display::DriverCaptureImageId(0xdeadbeef)),
                zx::error(ZX_ERR_NOT_FOUND));
  EXPECT_STATUS(display_engine_->ReleaseCapture(display::DriverCaptureImageId(0xdeadbeef)),
                zx::error(ZX_ERR_NOT_FOUND));

  // A released capture handle must not resolve a second time.
  SetBufferCollectionBuilderForCapture();
  constexpr display::DriverBufferCollectionId kCaptureCollectionId(2);
  auto capture_token = ImportBufferCollection(kCaptureCollectionId);
  zx::result<display::DriverCaptureImageId> capture_import =
      display_engine_->ImportImageForCapture(kCaptureCollectionId, /*buffer_index=*/0);
  ASSERT_OK(capture_import);
  EXPECT_EQ(capture_import.value(), display::DriverCaptureImageId(1'000'000'001));
  EXPECT_OK(display_engine_->ReleaseCapture(capture_import.value()));
  EXPECT_STATUS(display_engine_->ReleaseCapture(capture_import.value()),
                zx::error(ZX_ERR_NOT_FOUND));

  display_engine_->ReleaseImage(display_import.value());
  EXPECT_OK(display_engine_->ReleaseBufferCollection(kDisplayCollectionId));
  EXPECT_OK(display_engine_->ReleaseBufferCollection(kCaptureCollectionId));
  driver_test_.RunInEnvironmentTypeContext(
      [](AmlogicDisplayTestEnvironment& env) { env.canvas().CheckThatNoEntriesInUse(); });
}

TEST_F(FakeSysmemTest, CheckConfigurationRejectsUnknownDisplayImageHandles) {
  constexpr display::ModeId kPanelModeId(1);
  display_engine_->SetDisplayAttachedForTesting(true);

  constexpr display::DriverBufferCollectionId kDisplayCollectionId(1);
  auto display_token = ImportBufferCollection(kDisplayCollectionId);
  zx::result<display::DriverImageId> display_import = display_engine_->ImportImage(
      MakePanelImageLayer(display::kInvalidDriverImageId).image_metadata(), kDisplayCollectionId,
      /*buffer_index=*/0);
  ASSERT_OK(display_import);
  EXPECT_EQ(display_import.value(), display::DriverImageId(1));

  const display::DriverLayer valid_layer = MakePanelImageLayer(display_import.value());
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kPanelModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&valid_layer, 1)),
            display::ConfigCheckResult::kOk);

  // An image ID that was never imported is invalid on any hardware.
  const display::DriverLayer unknown_layer =
      MakePanelImageLayer(display::DriverImageId(0xdeadbeef));
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kPanelModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&unknown_layer, 1)),
            display::ConfigCheckResult::kInvalidConfig);

  // Capture image IDs live in a separate namespace and must not resolve as
  // display images.
  SetBufferCollectionBuilderForCapture();
  constexpr display::DriverBufferCollectionId kCaptureCollectionId(2);
  auto capture_token = ImportBufferCollection(kCaptureCollectionId);
  zx::result<display::DriverCaptureImageId> capture_import =
      display_engine_->ImportImageForCapture(kCaptureCollectionId, /*buffer_index=*/0);
  ASSERT_OK(capture_import);
  display_engine_->ReleaseImage(display_import.value());
  const display::DriverLayer cross_namespace_layer =
      MakePanelImageLayer(display::DriverImageId(capture_import->value()));
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kPanelModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&cross_namespace_layer, 1)),
            display::ConfigCheckResult::kInvalidConfig);

  // Submitting or releasing unknown display image IDs must be a harmless no-op.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kPanelModeId,
                                       display::ColorConversion::kIdentity,
                                       std::span(&unknown_layer, 1), display::DriverConfigStamp(1));
  display_engine_->ReleaseImage(display::DriverImageId(0xdeadbeef));
  display_engine_->ReleaseImage(display::DriverImageId(capture_import->value()));

  EXPECT_OK(display_engine_->ReleaseCapture(capture_import.value()));
  EXPECT_OK(display_engine_->ReleaseBufferCollection(kDisplayCollectionId));
  EXPECT_OK(display_engine_->ReleaseBufferCollection(kCaptureCollectionId));
  driver_test_.RunInEnvironmentTypeContext(
      [](AmlogicDisplayTestEnvironment& env) { env.canvas().CheckThatNoEntriesInUse(); });
}

class FakeBufferCollectionForBackedAfbc : public FakeBufferCollectionBase {
 public:
  FakeBufferCollectionForBackedAfbc(zx::vmo backing_vmo, uint32_t width, uint32_t height)
      : backing_vmo_(std::move(backing_vmo)),
        afbc_constraints_(
            fuchsia_sysmem2::wire::ImageFormatConstraints::Builder(arena_)
                .pixel_format(fuchsia_images2::wire::PixelFormat::kR8G8B8A8)
                .pixel_format_modifier(
                    fuchsia_images2::wire::PixelFormatModifier::kArmAfbc16X16SplitBlockSparseYuv)
                .min_size(fuchsia_math::wire::SizeU{.width = width, .height = height})
                .bytes_per_row_divisor(64)
                .Build()) {}
  ~FakeBufferCollectionForBackedAfbc() override = default;

  void VerifyBufferCollectionConstraints(
      const fuchsia_sysmem2::wire::BufferCollectionConstraints& constraints) override {}
  void VerifyName(const std::string& name) override { EXPECT_EQ(name, "Display"); }

  void WaitForAllBuffersAllocated(WaitForAllBuffersAllocatedCompleter::Sync& completer) override {
    zx::vmo vmo_dup;
    EXPECT_OK(backing_vmo_.duplicate(ZX_RIGHT_SAME_RIGHTS, &vmo_dup));
    auto collection = fuchsia_sysmem2::wire::BufferCollectionInfo::Builder(arena_)
                          .buffers(std::vector{fuchsia_sysmem2::wire::VmoBuffer::Builder(arena_)
                                                   .vmo(std::move(vmo_dup))
                                                   .vmo_usable_start(0)
                                                   .Build()})
                          .settings(fuchsia_sysmem2::wire::SingleBufferSettings::Builder(arena_)
                                        .image_format_constraints(afbc_constraints_)
                                        .Build())
                          .Build();
    auto response =
        fuchsia_sysmem2::wire::BufferCollectionWaitForAllBuffersAllocatedResponse::Builder(arena_)
            .buffer_collection_info(collection)
            .Build();
    completer.Reply(fit::ok(&response));
  }

 private:
  fidl::Arena<fidl::kDefaultArenaInitialCapacity> arena_;
  zx::vmo backing_vmo_;
  fuchsia_sysmem2::wire::ImageFormatConstraints afbc_constraints_;
};

class AfbcAndCaptureEngineTest : public FakeSysmemTest {
 public:
  static constexpr int32_t kAstroWidth = 600;
  static constexpr int32_t kAstroHeight = 1024;
  static constexpr display::ModeId kAstroModeId = display::ModeId(1);
  // Large enough to back a kAstroWidth x kAstroHeight AFBC image.
  static constexpr size_t kAstroAfbcImageBytes = 4u * 1024u * 1024u;

  void SetUp() override {
    FakeSysmemTest::SetUp();
    display_engine_->SetVpuForTesting(
        std::make_unique<Vpu>(vpu_mmio_.GetMmioBuffer(), hhi_mmio_.GetMmioBuffer(),
                              aobus_mmio_.GetMmioBuffer(), reset_mmio_.GetMmioBuffer()));

    inspect_node_ = inspector_.GetRoot().CreateChild("test_viu");
    ASSERT_NO_FATAL_FAILURE(InstallVideoInputUnit({.width = kAstroWidth, .height = kAstroHeight}));
    display_engine_->SetDisplayAttachedForTesting(true);
    display_engine_->SetFullyInitializedForTesting();
    vpu_mmio_[VPU_RDMA_ACCESS_AUTO3].SetWriteCallback(
        [this](uint64_t value) { afbc_rdma_auto3_ = value; });
    vpu_mmio_[VPU_RDMA_STATUS].SetReadCallback([this] { return rdma_status_; });
    vpu_mmio_[VPP_DUMMY_DATA1].SetReadCallback([this] { return vpp_dummy_data1_; });
    vpu_mmio_[VPP_OSD_SC_DUMMY_DATA].SetReadCallback([this] { return vpp_osd_sc_dummy_data_; });
    vpu_mmio_[VPU_VPP_OUT_H_V_SIZE].SetWriteCallback(
        [this](uint64_t value) { vpp_out_h_v_size_ = value; });
    vpu_mmio_[VPU_VIU_OSD1_CTRL_STAT].SetReadCallback([this] { return osd1_ctrl_stat_; });
    vpu_mmio_[VPU_VIU_OSD1_CTRL_STAT].SetWriteCallback([this](uint64_t value) {
      osd1_ctrl_stat_ = value;
      if (OsdCtrlStatReg::Get(VPU_VIU_OSD1_CTRL_STAT)
              .FromValue(static_cast<uint32_t>(value))
              .blk_en() != 0) {
        osd1_blk_en_ever_written_ = true;
      }
    });
    vpu_mmio_[VPU_MAFBC_SURFACE_CFG].SetReadCallback([this] { return afbc_surface_cfg_; });
    vpu_mmio_[VPU_MAFBC_SURFACE_CFG].SetWriteCallback(
        [this](uint64_t value) { afbc_surface_cfg_ = value; });
    vpu_mmio_[VPU_VPP_POST_MATRIX_EN_CTRL].SetReadCallback(
        [this] { return vpp_post_matrix_en_ctrl_; });
    vpu_mmio_[VPU_VPP_POST_MATRIX_EN_CTRL].SetWriteCallback(
        [this](uint64_t value) { vpp_post_matrix_en_ctrl_ = value; });
    vpu_mmio_[VPU_OSD1_BLEND_SRC_CTRL].SetReadCallback([this] { return osd1_blend_src_ctrl_; });
    vpu_mmio_[VPU_OSD1_BLEND_SRC_CTRL].SetWriteCallback(
        [this](uint64_t value) { osd1_blend_src_ctrl_ = value; });
  }

  void InstallVideoInputUnit(PixelGridSize2D size) {
    if (rdma_dispatcher_->get() != nullptr) {
      fdf_dispatcher_shutdown_async(rdma_dispatcher_->get());
      driver_test_.runtime().RunUntil([this] { return rdma_dispatcher_shutdown_.signaled(); });
      rdma_dispatcher_ = fdf::UnownedSynchronizedDispatcher{};
      rdma_dispatcher_shutdown_.Reset();
    }
    rdma_ = nullptr;
    video_input_unit_ = nullptr;

    zx::bti dma_bti;
    ASSERT_OK(display_engine_->bti_for_testing().duplicate(ZX_RIGHT_SAME_RIGHTS, &dma_bti));
    zx::interrupt rdma_irq;
    ASSERT_OK(zx::interrupt::create(zx::resource(), 0u, ZX_INTERRUPT_VIRTUAL, &rdma_irq));
    zx::result<fdf::SynchronizedDispatcher> dispatcher_result = fdf::SynchronizedDispatcher::Create(
        fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "test_rdma_irq",
        [this](fdf_dispatcher_t*) { rdma_dispatcher_shutdown_.Signal(); },
        /*scheduler_role=*/{});
    ASSERT_OK(dispatcher_result);
    rdma_dispatcher_ = dispatcher_result->borrow();

    auto rdma = std::make_unique<RdmaEngine>(vpu_mmio_.GetMmioBuffer(), std::move(dma_bti),
                                             std::move(rdma_irq),
                                             std::move(dispatcher_result).value(), &inspect_node_);
    ASSERT_OK(rdma->SetupRdma());
    rdma_ = rdma.get();

    zx::result<std::unique_ptr<VideoInputUnit>> viu_result =
        VideoInputUnit::CreateForTesting(vpu_mmio_.GetMmioBuffer(), std::move(rdma), size, size);
    ASSERT_OK(viu_result);
    video_input_unit_ = viu_result.value().get();
    display_engine_->SetVideoInputUnitForTesting(std::move(viu_result).value());
  }

  void TearDown() override {
    if (rdma_dispatcher_->get() != nullptr) {
      fdf_dispatcher_shutdown_async(rdma_dispatcher_->get());
      driver_test_.runtime().RunUntil([this]() { return rdma_dispatcher_shutdown_.signaled(); });
    }
    rdma_ = nullptr;
    video_input_unit_ = nullptr;
    display_engine_.reset();
    vpu_mmio_[VPU_RDMA_ACCESS_AUTO3].SetWriteCallback([](uint64_t) {});
    vpu_mmio_[VPU_RDMA_STATUS].SetReadCallback([] { return 0; });
    vpu_mmio_[VPP_DUMMY_DATA1].SetReadCallback([] { return 0; });
    vpu_mmio_[VPP_OSD_SC_DUMMY_DATA].SetReadCallback([] { return 0; });
    vpu_mmio_[VPU_VPP_OUT_H_V_SIZE].SetWriteCallback([](uint64_t) {});
    vpu_mmio_[VPU_VIU_OSD1_CTRL_STAT].SetReadCallback([] { return 0; });
    vpu_mmio_[VPU_VIU_OSD1_CTRL_STAT].SetWriteCallback([](uint64_t) {});
    vpu_mmio_[VPU_MAFBC_SURFACE_CFG].SetReadCallback([] { return 0; });
    vpu_mmio_[VPU_MAFBC_SURFACE_CFG].SetWriteCallback([](uint64_t) {});
    vpu_mmio_[VPU_VPP_POST_MATRIX_EN_CTRL].SetReadCallback([] { return 0; });
    vpu_mmio_[VPU_VPP_POST_MATRIX_EN_CTRL].SetWriteCallback([](uint64_t) {});
    vpu_mmio_[VPU_OSD1_BLEND_SRC_CTRL].SetReadCallback([] { return 0; });
    vpu_mmio_[VPU_OSD1_BLEND_SRC_CTRL].SetWriteCallback([](uint64_t) {});
    FakeSysmemTest::TearDown();
  }

  // Simulates hardware completing RDMA up through `table_index` at VSync and
  // returns the config stamp observed by `GetLastConfigStampApplied()`.
  display::DriverConfigStamp CompletePendingRdmaOnVsync(uint32_t table_index) {
    vpp_dummy_data1_ = rdma_->GetRdmaTableValueForTesting(table_index, IDX_RDMA_CFG_STAMP_HIGH);
    vpp_osd_sc_dummy_data_ =
        rdma_->GetRdmaTableValueForTesting(table_index, IDX_RDMA_CFG_STAMP_LOW);
    rdma_status_ = RdmaStatusReg::Get().FromValue(0).set_done(1u << kRdmaChannel).reg_value();
    const display::DriverConfigStamp applied = video_input_unit_->GetLastConfigStampApplied();
    rdma_status_ = 0;
    return applied;
  }

  // Imports one linear display image, one AFBC display image, and one capture
  // image.
  //
  // Keeps the buffer collection tokens alive for the rest of the test.
  void ImportAfbcAndCaptureImages() {
    linear_token_ = ImportBufferCollection(display::DriverBufferCollectionId(3));
    zx::result<display::DriverImageId> linear_import = display_engine_->ImportImage(
        kAfbcImageMetadata, display::DriverBufferCollectionId(3), /*buffer_index=*/0);
    ASSERT_OK(linear_import);
    linear_image_id_ = linear_import.value();

    ASSERT_OK(zx::vmo::create(fbl::round_up(kAstroAfbcImageBytes, zx_system_get_page_size()), 0u,
                              &afbc_vmo_));
    SetBufferCollectionBuilder([this] {
      zx::vmo vmo_dup;
      EXPECT_OK(afbc_vmo_.duplicate(ZX_RIGHT_SAME_RIGHTS, &vmo_dup));
      return std::make_unique<FakeBufferCollectionForBackedAfbc>(std::move(vmo_dup), kAstroWidth,
                                                                 kAstroHeight);
    });
    afbc_token_ = ImportBufferCollection(display::DriverBufferCollectionId(1));
    zx::result<display::DriverImageId> afbc_import = display_engine_->ImportImage(
        kAfbcImageMetadata, display::DriverBufferCollectionId(1), /*buffer_index=*/0);
    ASSERT_OK(afbc_import);
    afbc_image_id_ = afbc_import.value();

    SetBufferCollectionBuilderForCapture();
    capture_token_ = ImportBufferCollection(display::DriverBufferCollectionId(2));
    zx::result<display::DriverCaptureImageId> capture_import =
        display_engine_->ImportImageForCapture(display::DriverBufferCollectionId(2),
                                               /*buffer_index=*/0);
    ASSERT_OK(capture_import);
    capture_image_id_ = capture_import.value();

    linear_layers_ = {display::DriverLayer({
        .display_destination = kFullScreenRect,
        .image_source = kFullScreenRect,
        .image_id = linear_image_id_,
        .image_metadata = kAfbcImageMetadata,
        .fallback_color = display::Color({
            .format = display::PixelFormat::kB8G8R8A8,
            .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0, 0, 0, 0, 0},
        }),
    })};

    afbc_layers_ = {display::DriverLayer({
        .display_destination = kFullScreenRect,
        .image_source = kFullScreenRect,
        .image_id = afbc_image_id_,
        .image_metadata = kAfbcImageMetadata,
        .fallback_color = display::Color({
            .format = display::PixelFormat::kB8G8R8A8,
            .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0, 0, 0, 0, 0},
        }),
    })};
  }

  void ReleaseAfbcAndCaptureImages() {
    EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id_));
    display_engine_->ReleaseImage(afbc_image_id_);
    display_engine_->ReleaseImage(linear_image_id_);
  }

 protected:
  static constexpr display::ImageMetadata kAfbcImageMetadata = display::ImageMetadata({
      .width = kAstroWidth,
      .height = kAstroHeight,
      .tiling_type = display::ImageTilingType::kLinear,
  });
  static constexpr display::Rectangle kFullScreenRect =
      display::Rectangle({.x = 0, .y = 0, .width = kAstroWidth, .height = kAstroHeight});

  zx::vmo afbc_vmo_;
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> linear_token_;
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> afbc_token_;
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> capture_token_;
  display::DriverImageId linear_image_id_ = display::kInvalidDriverImageId;
  display::DriverImageId afbc_image_id_ = display::kInvalidDriverImageId;
  display::DriverCaptureImageId capture_image_id_ = display::kInvalidDriverCaptureImageId;
  std::vector<display::DriverLayer> linear_layers_;
  std::vector<display::DriverLayer> afbc_layers_;

  ddk_fake::FakeMmioRegRegion hhi_mmio_{/*reg_size=*/4, /*reg_count=*/0x1000};
  ddk_fake::FakeMmioRegRegion aobus_mmio_{/*reg_size=*/4, /*reg_count=*/0x1000};
  ddk_fake::FakeMmioRegRegion reset_mmio_{/*reg_size=*/4, /*reg_count=*/0x1000};
  inspect::Inspector inspector_;
  inspect::Node inspect_node_;
  fdf::UnownedSynchronizedDispatcher rdma_dispatcher_;
  libsync::Completion rdma_dispatcher_shutdown_;
  RdmaEngine* rdma_ = nullptr;
  VideoInputUnit* video_input_unit_ = nullptr;
  uint64_t afbc_rdma_auto3_ = 0;
  uint64_t rdma_status_ = 0;
  uint64_t vpp_dummy_data1_ = 0;
  uint64_t vpp_osd_sc_dummy_data_ = 0;
  uint64_t vpp_out_h_v_size_ = 0;
  uint64_t osd1_ctrl_stat_ = 0;
  bool osd1_blk_en_ever_written_ = false;
  uint64_t afbc_surface_cfg_ = 0;
  uint64_t vpp_post_matrix_en_ctrl_ = 0;
  uint64_t osd1_blend_src_ctrl_ = 0;
};

TEST_F(AfbcAndCaptureEngineTest, StartCaptureRejectedWhileAfbcImageDisplayed) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  afbc_rdma_auto3_ = 0;

  // Scanning out the AFBC image arms the AFBC RDMA channel.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, afbc_layers_,
                                       display::DriverConfigStamp(1));
  EXPECT_NE(afbc_rdma_auto3_, 0u);

  // VDIN1 capture must be rejected while AFBC scanout is active: capturing
  // the decoder's output would turn an out-of-bounds AFBC body offset into a
  // physical memory read primitive.
  EXPECT_STATUS(display_engine_->StartCapture(capture_image_id_), zx::error(ZX_ERR_NOT_SUPPORTED));

  // Switching to a linear image clears the AFBC scanout state, so capture may
  // start.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(2));
  EXPECT_OK(display_engine_->StartCapture(capture_image_id_));

  display_engine_->OnCaptureCompleteForTesting();

  ReleaseAfbcAndCaptureImages();
}

TEST_F(AfbcAndCaptureEngineTest, AfbcConfigRejectedWhileCaptureActive) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  // With no image displayed, capture may start.
  ASSERT_OK(display_engine_->StartCapture(capture_image_id_));

  // An AFBC layer is rejected at check time while capture is active...
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity, afbc_layers_),
            display::ConfigCheckResult::kUnsupportedConfig);

  // ...and ignored at submit time, leaving the AFBC RDMA channel unarmed.
  afbc_rdma_auto3_ = 0;
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, afbc_layers_,
                                       display::DriverConfigStamp(1));
  EXPECT_EQ(afbc_rdma_auto3_, 0u);

  // Completing the capture allows AFBC configurations again.
  display_engine_->OnCaptureCompleteForTesting();
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity, afbc_layers_),
            display::ConfigCheckResult::kOk);

  ReleaseAfbcAndCaptureImages();
}

display::DriverLayer MakeSolidColorLayer(
    display::Rectangle display_destination, display::Color fallback_color,
    display::AlphaMode alpha_mode = display::AlphaMode::kDisable) {
  return display::DriverLayer({
      .display_destination = display_destination,
      .image_source = display::Rectangle({.x = 0, .y = 0, .width = 0, .height = 0}),
      .image_id = display::kInvalidDriverImageId,
      .image_metadata = display::ImageMetadata({
          .width = 0,
          .height = 0,
          .tiling_type = display::ImageTilingType::kLinear,
      }),
      .fallback_color = fallback_color,
      .alpha_mode = alpha_mode,
      .alpha_coefficient = 1.0f,
      .image_source_transformation = display::CoordinateTransformation::kIdentity,
  });
}

TEST_F(AfbcAndCaptureEngineTest, CheckConfigurationSolidColorLayer) {
  static constexpr display::Color kOpaqueBlackRgba({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0xff, 0, 0, 0, 0},
  });
  static constexpr display::Color kOpaqueBlackBgra({
      .format = display::PixelFormat::kB8G8R8A8,
      .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0xff, 0, 0, 0, 0},
  });
  static constexpr display::Color kOpaqueRedRgba({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = std::initializer_list<uint8_t>{0xff, 0, 0, 0xff, 0, 0, 0, 0},
  });
  static constexpr display::Color kTranslucentBlackRgba({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0x80, 0, 0, 0, 0},
  });
  static constexpr display::Color kOpaqueBlackRgb565({
      .format = display::PixelFormat::kR5G6B5,
      .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0, 0, 0, 0, 0},
  });

  // Fullscreen opaque black in RGBA8888 or BGRA8888 is accepted.
  const display::DriverLayer rgba_black = MakeSolidColorLayer(kFullScreenRect, kOpaqueBlackRgba);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&rgba_black, 1)),
            display::ConfigCheckResult::kOk);

  const display::DriverLayer bgra_black = MakeSolidColorLayer(kFullScreenRect, kOpaqueBlackBgra);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&bgra_black, 1)),
            display::ConfigCheckResult::kOk);

  // Color conversion (including non-zero preoffsets and postoffsets) is applied
  // by the VPP post-processing matrix and is accepted.
  const display::ColorConversion kMatrixOnlyConversion({
      .preoffsets = {0.0f, 0.0f, 0.0f},
      .coefficients =
          {
              std::array<float, 3>{1.0f, 0.0f, 0.0f},
              std::array<float, 3>{0.0f, 0.85f, 0.0f},
              std::array<float, 3>{0.0f, 0.0f, 0.7f},
          },
      .postoffsets = {0.0f, 0.0f, 0.0f},
  });
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                kMatrixOnlyConversion, std::span(&rgba_black, 1)),
            display::ConfigCheckResult::kOk);

  const display::ColorConversion kNonZeroPreoffset({
      .preoffsets = {0.1f, 0.0f, 0.0f},
      .coefficients = display::ColorConversion::kIdentity.coefficients(),
      .postoffsets = {0.0f, 0.0f, 0.0f},
  });
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId, kNonZeroPreoffset,
                                                std::span(&rgba_black, 1)),
            display::ConfigCheckResult::kOk);

  const display::ColorConversion kNonZeroPostoffset({
      .preoffsets = {0.0f, 0.0f, 0.0f},
      .coefficients = display::ColorConversion::kIdentity.coefficients(),
      .postoffsets = {0.0f, 0.1f, 0.0f},
  });
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId, kNonZeroPostoffset,
                                                std::span(&rgba_black, 1)),
            display::ConfigCheckResult::kOk);

  // Non-black, translucent, unsupported format, non-disable alpha mode, and
  // non-fullscreen destination are rejected.
  const display::DriverLayer red_layer = MakeSolidColorLayer(kFullScreenRect, kOpaqueRedRgba);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&red_layer, 1)),
            display::ConfigCheckResult::kUnsupportedConfig);

  const display::DriverLayer translucent_layer =
      MakeSolidColorLayer(kFullScreenRect, kTranslucentBlackRgba);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&translucent_layer, 1)),
            display::ConfigCheckResult::kUnsupportedConfig);

  const display::DriverLayer premultiplied_layer =
      MakeSolidColorLayer(kFullScreenRect, kOpaqueBlackRgba, display::AlphaMode::kPremultiplied);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&premultiplied_layer, 1)),
            display::ConfigCheckResult::kUnsupportedConfig);

  const display::DriverLayer hw_multiply_layer =
      MakeSolidColorLayer(kFullScreenRect, kOpaqueBlackRgba, display::AlphaMode::kHwMultiply);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&hw_multiply_layer, 1)),
            display::ConfigCheckResult::kUnsupportedConfig);

  const display::DriverLayer rgb565_layer =
      MakeSolidColorLayer(kFullScreenRect, kOpaqueBlackRgb565);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&rgb565_layer, 1)),
            display::ConfigCheckResult::kUnsupportedConfig);

  const display::DriverLayer partial_layer = MakeSolidColorLayer(
      display::Rectangle({.x = 0, .y = 0, .width = kAstroWidth / 2, .height = kAstroHeight}),
      kOpaqueBlackRgba);
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&partial_layer, 1)),
            display::ConfigCheckResult::kUnsupportedConfig);
}

TEST_F(AfbcAndCaptureEngineTest,
       SubmitOpaqueBlackColorLayerSchedulesRdmaDisableAndClearsAfbcState) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  static constexpr display::Color kOpaqueBlackRgba({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0xff, 0, 0, 0, 0},
  });
  const display::DriverLayer black_layer = MakeSolidColorLayer(kFullScreenRect, kOpaqueBlackRgba);

  // Start scanning out an AFBC image (RDMA table 0, rdma_active_ becomes true).
  afbc_rdma_auto3_ = 0;
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, afbc_layers_,
                                       display::DriverConfigStamp(1));
  EXPECT_NE(afbc_rdma_auto3_, 0u);
  const auto image_blend_src = Osd1BlendSrcCtrlReg::Get().FromValue(
      rdma_->GetRdmaTableValueForTesting(/*table_index=*/0, IDX_OSD1_BLEND_SRC_CTRL));
  EXPECT_EQ(image_blend_src.postbld_src3_sel(), Osd1BlendSrcCtrlReg::kPostBlendSourceOsd1);
  EXPECT_EQ(image_blend_src.path_sel_enable(), 1u);
  EXPECT_STATUS(display_engine_->StartCapture(capture_image_id_), zx::error(ZX_ERR_NOT_SUPPORTED));

  // Simulate active OSD1, MAFBC surface 0, post-blend source, and post-matrix
  // hardware state, including unrelated bits that must be preserved by
  // read-modify-write.
  const uint32_t kInitialOsd1CtrlStat = OsdCtrlStatReg::Get(VPU_VIU_OSD1_CTRL_STAT)
                                            .FromValue(0)
                                            .set_osd_en(1)
                                            .set_osd_mem_mode(1)
                                            .set_blk_en(1)
                                            .reg_value();
  const uint32_t kInitialAfbcSurfaceCfg = AfbcSurfaceCfgReg::Get(VPU_MAFBC_SURFACE_CFG)
                                              .FromValue(0)
                                              .set_s1_en(1)
                                              .set_s0_en(1)
                                              .reg_value();
  const uint32_t kInitialPostMatrixEnCtrl =
      hwreg::RegisterAddr<MatrixEnCtrlReg>(VPU_VPP_POST_MATRIX_EN_CTRL)
          .FromValue(0)
          .set_enable_sync_sel(1)
          .set_conv_en_pre(1)
          .reg_value();
  const uint32_t kInitialOsd1BlendSrcCtrl =
      Osd1BlendSrcCtrlReg::Get()
          .FromValue(0)
          .set_postbld_src3_sel(Osd1BlendSrcCtrlReg::kPostBlendSourceOsd1)
          .set_path_sel_enable(1)
          .reg_value();
  osd1_ctrl_stat_ = kInitialOsd1CtrlStat;
  afbc_surface_cfg_ = kInitialAfbcSurfaceCfg;
  vpp_post_matrix_en_ctrl_ = kInitialPostMatrixEnCtrl;
  osd1_blend_src_ctrl_ = kInitialOsd1BlendSrcCtrl;

  // Submitting the opaque-black solid-color layer while RDMA is already active
  // (before VSync) schedules the disable in RDMA table 1, immediately disarms
  // AFBC channel 7, leaves live MMIO registers untouched mid-frame, and does
  // not prematurely report the new config stamp before RDMA completes.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity,
                                       std::span(&black_layer, 1), display::DriverConfigStamp(2));
  EXPECT_EQ(afbc_rdma_auto3_, 0u);
  EXPECT_EQ(osd1_ctrl_stat_, kInitialOsd1CtrlStat);
  EXPECT_EQ(afbc_surface_cfg_, kInitialAfbcSurfaceCfg);
  EXPECT_EQ(vpp_post_matrix_en_ctrl_, kInitialPostMatrixEnCtrl);
  EXPECT_EQ(osd1_blend_src_ctrl_, kInitialOsd1BlendSrcCtrl);
  EXPECT_EQ(video_input_unit_->GetLastConfigStampApplied(), display::kInvalidDriverConfigStamp);

  // Verify the RDMA table entries disable OSD1, disconnect it from VPP
  // post-blending, disable AFBC surface 0, and disable the post-processing
  // matrix while preserving unrelated bits.
  EXPECT_EQ(rdma_->GetRdmaTableValueForTesting(/*table_index=*/1, IDX_BLK0_CFG_W0), 0u);
  const auto table_ctrl_stat =
      OsdCtrlStatReg::Get(VPU_VIU_OSD1_CTRL_STAT)
          .FromValue(rdma_->GetRdmaTableValueForTesting(/*table_index=*/1, IDX_CTRL_STAT));
  EXPECT_EQ(table_ctrl_stat.blk_en(), 0u);
  EXPECT_EQ(table_ctrl_stat.osd_mem_mode(), 0u);
  EXPECT_EQ(table_ctrl_stat.osd_en(), 1u);

  const auto table_surface_cfg =
      AfbcSurfaceCfgReg::Get(VPU_MAFBC_SURFACE_CFG)
          .FromValue(rdma_->GetRdmaTableValueForTesting(/*table_index=*/1, IDX_AFBC_SURFACE_CFG));
  EXPECT_EQ(table_surface_cfg.s0_en(), 0u);
  EXPECT_EQ(table_surface_cfg.s1_en(), 1u);

  const auto table_blend_src = Osd1BlendSrcCtrlReg::Get().FromValue(
      rdma_->GetRdmaTableValueForTesting(/*table_index=*/1, IDX_OSD1_BLEND_SRC_CTRL));
  EXPECT_EQ(table_blend_src.postbld_src3_sel(), Osd1BlendSrcCtrlReg::kPostBlendSourceNone);
  EXPECT_EQ(table_blend_src.path_sel_enable(), 1u);

  const auto table_matrix_en =
      hwreg::RegisterAddr<MatrixEnCtrlReg>(VPU_VPP_POST_MATRIX_EN_CTRL)
          .FromValue(rdma_->GetRdmaTableValueForTesting(/*table_index=*/1, IDX_MATRIX_EN_CTRL));
  EXPECT_EQ(table_matrix_en.conv_en_pre(), 0u);
  EXPECT_EQ(table_matrix_en.enable_sync_sel(), 1u);

  // Once hardware finishes RDMA at VSync, the new config stamp is reported.
  EXPECT_EQ(CompletePendingRdmaOnVsync(/*table_index=*/1), display::DriverConfigStamp(2));

  // AFBC scanout state was cleared, so capture may start.
  ASSERT_OK(display_engine_->StartCapture(capture_image_id_));

  // Submitting an opaque-black layer with non-zero color conversion offsets
  // while capture is active leaves the capture running and programs the post
  // color-conversion matrix in RDMA table 0 (recycled after VSync).
  const display::ColorConversion kOffsetConversion({
      .preoffsets = {0.1f, 0.0f, 0.0f},
      .coefficients = display::ColorConversion::kIdentity.coefficients(),
      .postoffsets = {0.0f, 0.2f, 0.0f},
  });
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId, kOffsetConversion,
                                       std::span(&black_layer, 1), display::DriverConfigStamp(3));
  EXPECT_EQ(video_input_unit_->GetLastConfigStampApplied(), display::DriverConfigStamp(2));
  const auto offset_matrix_en =
      hwreg::RegisterAddr<MatrixEnCtrlReg>(VPU_VPP_POST_MATRIX_EN_CTRL)
          .FromValue(rdma_->GetRdmaTableValueForTesting(/*table_index=*/0, IDX_MATRIX_EN_CTRL));
  EXPECT_EQ(offset_matrix_en.conv_en_pre(), 1u);
  EXPECT_EQ(offset_matrix_en.enable_sync_sel(), 1u);
  EXPECT_NE(rdma_->GetRdmaTableValueForTesting(/*table_index=*/0, IDX_MATRIX_PRE_OFFSET0_1), 0u);
  EXPECT_NE(rdma_->GetRdmaTableValueForTesting(/*table_index=*/0, IDX_MATRIX_OFFSET0_1), 0u);
  EXPECT_EQ(CompletePendingRdmaOnVsync(/*table_index=*/0), display::DriverConfigStamp(3));

  // The active capture must remain in progress (not silently aborted) until
  // capture completion fires.
  EXPECT_STATUS(display_engine_->StartCapture(capture_image_id_), zx::error(ZX_ERR_SHOULD_WAIT));
  display_engine_->OnCaptureCompleteForTesting();
  EXPECT_OK(display_engine_->StartCapture(capture_image_id_));
  display_engine_->OnCaptureCompleteForTesting();

  ReleaseAfbcAndCaptureImages();
}

TEST_F(AfbcAndCaptureEngineTest, SubmitOpaqueBlackColorLayerInitializesVideoInputUnitSizing) {
  // Start with uninitialized VideoInputUnit dimensions, matching production
  // VideoInputUnit::Create() before any image configuration has been applied.
  ASSERT_NO_FATAL_FAILURE(InstallVideoInputUnit(kInvalidPixelGridSize2D));
  EXPECT_FALSE(video_input_unit_->display_contents_size().IsValid());

  vpp_out_h_v_size_ = 0;
  osd1_blk_en_ever_written_ = false;

  static constexpr display::Color kOpaqueBlackRgba({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = std::initializer_list<uint8_t>{0, 0, 0, 0xff, 0, 0, 0, 0},
  });
  const display::DriverLayer black_layer = MakeSolidColorLayer(kFullScreenRect, kOpaqueBlackRgba);

  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity,
                                       std::span(&black_layer, 1), display::DriverConfigStamp(1));

  // VPP output sizing and cached display contents dimensions must be
  // initialized without ever turning OSD1 DMA or post-blending on.
  EXPECT_EQ(video_input_unit_->display_contents_size(),
            (PixelGridSize2D{.width = kAstroWidth, .height = kAstroHeight}));
  EXPECT_EQ(vpp_out_h_v_size_,
            (static_cast<uint64_t>(kAstroWidth) << 16) | static_cast<uint64_t>(kAstroHeight));
  EXPECT_FALSE(osd1_blk_en_ever_written_);
  const auto initial_blend_src =
      Osd1BlendSrcCtrlReg::Get().FromValue(static_cast<uint32_t>(osd1_blend_src_ctrl_));
  EXPECT_EQ(initial_blend_src.postbld_src3_sel(), Osd1BlendSrcCtrlReg::kPostBlendSourceNone);
  EXPECT_EQ(initial_blend_src.path_sel_enable(), 1u);
  EXPECT_EQ(CompletePendingRdmaOnVsync(/*table_index=*/0), display::DriverConfigStamp(1));
}

TEST(VpuPostBlendBackgroundTest, DummyDataMatchesInternalColorSpace) {
  ddk_fake::FakeMmioRegRegion vpu_mmio(/*reg_size=*/4, /*reg_count=*/0x10000);
  ddk_fake::FakeMmioRegRegion hhi_mmio(/*reg_size=*/4, /*reg_count=*/0x1000);
  ddk_fake::FakeMmioRegRegion aobus_mmio(/*reg_size=*/4, /*reg_count=*/0x1000);
  ddk_fake::FakeMmioRegRegion reset_mmio(/*reg_size=*/4, /*reg_count=*/0x1000);

  uint64_t osd1_matrix_en = 0;
  uint64_t dummy_data = 0x0010'8000;
  vpu_mmio[VPP_WRAP_OSD1_MATRIX_EN_CTRL].SetReadCallback([&] { return osd1_matrix_en; });
  vpu_mmio[VPP_WRAP_OSD1_MATRIX_EN_CTRL].SetWriteCallback(
      [&](uint64_t value) { osd1_matrix_en = value; });
  vpu_mmio[kVppPostBlendBlendDummyData].SetWriteCallback(
      [&](uint64_t value) { dummy_data = value; });

  Vpu vpu(vpu_mmio.GetMmioBuffer(), hhi_mmio.GetMmioBuffer(), aobus_mmio.GetMmioBuffer(),
          reset_mmio.GetMmioBuffer());

  vpu.SetupPostProcessorColorConversion(ColorSpaceConversionMode::kRgbInternalYuvOut);
  EXPECT_EQ(dummy_data, 0x0010'8080u);

  vpu.SetupPostProcessorColorConversion(ColorSpaceConversionMode::kRgbInternalRgbOut);
  EXPECT_EQ(dummy_data, 0x0000'0000u);

  // Seamless takeover (bootloader left RGB->YUV enabled): YUV limited black.
  osd1_matrix_en = 1;
  dummy_data = 0x0010'8000;
  vpu.SetupPostBlendBlackBackground();
  EXPECT_EQ(dummy_data, 0x0010'8080u);

  // Seamless takeover with RGB internal path: RGB black.
  osd1_matrix_en = 0;
  dummy_data = 0x0010'8000;
  vpu.SetupPostBlendBlackBackground();
  EXPECT_EQ(dummy_data, 0x0000'0000u);
}

TEST_F(AfbcAndCaptureEngineTest, SubmitSolidColorLayerWhenDisplayDetachedIsNoOp) {
  display_engine_->SetDisplayAttachedForTesting(false);

  static constexpr display::Color kTranslucentRedRgba({
      .format = display::PixelFormat::kR8G8B8A8,
      .bytes = std::initializer_list<uint8_t>{0xff, 0, 0, 0x80, 0, 0, 0, 0},
  });
  const display::DriverLayer invalid_when_attached_layer =
      MakeSolidColorLayer(kFullScreenRect, kTranslucentRedRgba, display::AlphaMode::kHwMultiply);

  // CheckConfiguration() accepts any config when the display is detached;
  // SubmitConfiguration() must return cleanly without hitting assertions.
  EXPECT_EQ(display_engine_->CheckConfiguration(kPanelDisplayId, kAstroModeId,
                                                display::ColorConversion::kIdentity,
                                                std::span(&invalid_when_attached_layer, 1)),
            display::ConfigCheckResult::kOk);
  display_engine_->SubmitConfiguration(
      kPanelDisplayId, kAstroModeId, display::ColorConversion::kIdentity,
      std::span(&invalid_when_attached_layer, 1), display::DriverConfigStamp(1));
  EXPECT_EQ(video_input_unit_->GetLastConfigStampApplied(), display::kInvalidDriverConfigStamp);
}

}  // namespace

}  // namespace amlogic_display
