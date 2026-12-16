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
#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>
#include <lib/driver/incoming/cpp/namespace.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fake-registers/fake-registers.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fdf/dispatcher.h>
#include <lib/image-format/image_format.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/registers/registers-io.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/bti.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/resource.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/object.h>

#include <array>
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
#include <soc/aml-common/aml-registers.h>

#include "src/graphics/display/drivers/amlogic-display/board-resources.h"
#include "src/graphics/display/drivers/amlogic-display/common.h"
#include "src/graphics/display/drivers/amlogic-display/image-info.h"
#include "src/graphics/display/drivers/amlogic-display/pixel-grid-size2d.h"
#include "src/graphics/display/drivers/amlogic-display/rdma-regs.h"
#include "src/graphics/display/drivers/amlogic-display/rdma.h"
#include "src/graphics/display/drivers/amlogic-display/structured_config.h"
#include "src/graphics/display/drivers/amlogic-display/vout-dsi.h"
#include "src/graphics/display/drivers/amlogic-display/vpp-regs.h"
#include "src/graphics/display/drivers/amlogic-display/vpu.h"
#include "src/graphics/display/lib/api-protocols/cpp/display-engine-events-fidl.h"
#include "src/graphics/display/lib/api-types/cpp/color-conversion.h"
#include "src/graphics/display/lib/api-types/cpp/color.h"
#include "src/graphics/display/lib/api-types/cpp/config-check-result.h"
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
    auto buffer_builder = fuchsia_sysmem2::wire::VmoBuffer::Builder(arena_);
    if (!omit_vmo_) {
      zx::vmo vmo;
      EXPECT_OK(zx::vmo::create(vmo_size_, 0u, &vmo));
      buffer_builder.vmo(std::move(vmo));
    }
    if (!omit_vmo_usable_start_) {
      buffer_builder.vmo_usable_start(vmo_usable_start_);
    }
    auto collection = fuchsia_sysmem2::wire::BufferCollectionInfo::Builder(arena_)
                          .buffers(std::vector{buffer_builder.Build()})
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
  void set_vmo_size(uint64_t vmo_size) { vmo_size_ = vmo_size; }
  void set_vmo_usable_start(uint64_t vmo_usable_start) { vmo_usable_start_ = vmo_usable_start; }
  void set_omit_vmo(bool omit_vmo) { omit_vmo_ = omit_vmo; }
  void set_omit_vmo_usable_start(bool omit_vmo_usable_start) {
    omit_vmo_usable_start_ = omit_vmo_usable_start;
  }
  bool set_constraints_called() const { return set_constraints_called_; }
  bool set_name_called() const { return set_name_called_; }

 private:
  fidl::Arena<fidl::kDefaultArenaInitialCapacity> arena_;
  bool set_constraints_called_ = false;
  bool set_name_called_ = false;
  bool omit_vmo_ = false;
  bool omit_vmo_usable_start_ = false;
  uint64_t vmo_size_ = zx_system_get_page_size();
  uint64_t vmo_usable_start_ = 0;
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

class FakeBufferCollectionForAfbc : public FakeBufferCollectionBase {
 public:
  FakeBufferCollectionForAfbc(fuchsia_images2::wire::PixelFormatModifier format_modifier,
                              uint64_t vmo_size, uint64_t vmo_usable_start) {
    set_vmo_size(vmo_size);
    set_vmo_usable_start(vmo_usable_start);
    set_allocated_image_format_constraints(
        fuchsia_sysmem2::wire::ImageFormatConstraints::Builder(arena_)
            .pixel_format(fuchsia_images2::wire::PixelFormat::kR8G8B8A8)
            .pixel_format_modifier(format_modifier)
            .bytes_per_row_divisor(64)
            .start_offset_divisor(64)
            .Build());
  }
  ~FakeBufferCollectionForAfbc() override = default;

  void VerifyBufferCollectionConstraints(
      const fuchsia_sysmem2::wire::BufferCollectionConstraints& constraints) override {
    EXPECT_TRUE(constraints.buffer_memory_constraints().inaccessible_domain_supported());
    EXPECT_FALSE(constraints.buffer_memory_constraints().cpu_domain_supported());
  }

  void VerifyName(const std::string& name) override { EXPECT_EQ(name, "Display"); }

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
    constexpr uint8_t kBootloaderSplashCanvasIndex = 0x40;
    if (request->canvas_idx == kBootloaderSplashCanvasIndex && !in_use_[request->canvas_idx]) {
      bootloader_canvas_release_count_++;
      completer.ReplySuccess();
      return;
    }
    EXPECT_TRUE(in_use_[request->canvas_idx]);
    in_use_[request->canvas_idx] = false;
    completer.ReplySuccess();
  }

  bool IsInUse(uint8_t canvas_idx) const { return in_use_[canvas_idx]; }
  size_t bootloader_canvas_release_count() const { return bootloader_canvas_release_count_; }

  void CheckThatNoEntriesInUse() {
    for (uint32_t i = 0; i < std::size(in_use_); i++) {
      EXPECT_FALSE(in_use_[i]);
    }
  }

 private:
  static constexpr uint32_t kCanvasEntries = 256;
  bool in_use_[kCanvasEntries] = {};
  size_t bootloader_canvas_release_count_ = 0;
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

    // 1. Configure and serve FakePDev with an inspectable fake BTI
    zx::result<zx::bti> fake_bti_result = fake_bti::CreateFakeBti();
    if (fake_bti_result.is_error()) {
      return fake_bti_result.take_error();
    }
    zx_status_t dup_status = fake_bti_result->duplicate(ZX_RIGHT_SAME_RIGHTS, &bti_);
    if (dup_status != ZX_OK) {
      return zx::error(dup_status);
    }

    fdf_fake::FakePDev::Config config;
    config.use_fake_bti = true;
    config.btis[static_cast<uint32_t>(BtiResourceIndex::kDma)] = std::move(fake_bti_result).value();
    fake_pdev_.SetConfig(std::move(config));

    auto pdev_handler = fake_pdev_.GetInstanceHandler(dispatcher);
    zx::result<> status = to_driver_vfs.AddService<fuchsia_hardware_platform_device::Service>(
        std::move(pdev_handler), "pdev");
    if (status.is_error()) {
      return status;
    }

    // 2. Serve FakeCanvas under service name "canvas" using Bind()
    fuchsia_hardware_amlogiccanvas::Service::InstanceHandler canvas_handler({
        .device = [this,
                   dispatcher](fidl::ServerEnd<fuchsia_hardware_amlogiccanvas::Device> server_end) {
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
  zx::unowned_bti bti() const { return bti_.borrow(); }

 private:
  zx::bti bti_;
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

    structured_config::Config config;
    config.enable_capture() = true;
    display_engine_ = std::make_unique<DisplayEngine>(driver_test_.driver()->incoming_namespace(),
                                                      &engine_events_, config);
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

  // Invalid import: Empty image dimensions.
  static constexpr display::ImageMetadata kEmptyImageMetadata({
      .width = 0,
      .height = 0,
      .tiling_type = display::ImageTilingType::kLinear,
  });
  EXPECT_STATUS(
      display_engine_->ImportImage(kEmptyImageMetadata, kBufferCollectionId, /*buffer_index=*/0),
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
    for (const auto& entry : aml_registers::kDisplayHiuMasks) {
      hhi_registers_.SetMask<uint32_t>(entry.mmio_offset, entry.value, entry.count);
    }
    ao_rti_registers_.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                        aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
    ASSERT_OK(registers_loop_.StartThread("display-registers"));
    zx::result hhi_client = hhi_registers_.Connect();
    ASSERT_OK(hhi_client);
    zx::result hhi_regs = registers::Registers::Create(std::move(*hhi_client));
    ASSERT_OK(hhi_regs);
    zx::result ao_rti_client = ao_rti_registers_.Connect();
    ASSERT_OK(ao_rti_client);
    zx::result ao_rti_regs = registers::Registers::Create(std::move(*ao_rti_client));
    ASSERT_OK(ao_rti_regs);
    display_engine_->SetVpuForTesting(
        std::make_unique<Vpu>(vpu_mmio_.GetMmioBuffer(), std::move(*hhi_regs),
                              std::move(*ao_rti_regs), reset_mmio_.GetMmioBuffer()));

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

    inspect_node_ = inspector_.GetRoot().CreateChild("test_viu");
    auto rdma = std::make_unique<RdmaEngine>(vpu_mmio_.GetMmioBuffer(), std::move(dma_bti),
                                             std::move(rdma_irq),
                                             std::move(dispatcher_result).value(), &inspect_node_);
    ASSERT_OK(rdma->SetupRdma());

    const PixelGridSize2D size = {.width = kAstroWidth, .height = kAstroHeight};
    zx::result<std::unique_ptr<VideoInputUnit>> viu_result =
        VideoInputUnit::CreateForTesting(vpu_mmio_.GetMmioBuffer(), std::move(rdma), size, size);
    ASSERT_OK(viu_result);
    display_engine_->SetVideoInputUnitForTesting(std::move(viu_result).value());
    display_engine_->SetDisplayAttachedForTesting(true);
    display_engine_->SetFullyInitializedForTesting();
    vpu_mmio_[VPU_RDMA_ACCESS_AUTO3].SetWriteCallback(
        [this](uint64_t value) { afbc_rdma_auto3_ = value; });
  }

  void ShutdownRdmaDispatcher() {
    if (rdma_dispatcher_->get() != nullptr) {
      fdf_dispatcher_shutdown_async(rdma_dispatcher_->get());
      driver_test_.runtime().RunUntil([this]() { return rdma_dispatcher_shutdown_.signaled(); });
      rdma_dispatcher_ = fdf::UnownedSynchronizedDispatcher{};
    }
  }

  void TearDown() override {
    ShutdownRdmaDispatcher();
    display_engine_.reset();
    driver_test_.RunInEnvironmentTypeContext(
        [](AmlogicDisplayTestEnvironment& env) { env.canvas().CheckThatNoEntriesInUse(); });
    registers_loop_.Shutdown();
    vpu_mmio_[VPU_RDMA_ACCESS_AUTO3].SetWriteCallback([](uint64_t) {});
    FakeSysmemTest::TearDown();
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

  void SimulateRdmaCompletionAndVsync(display::DriverConfigStamp stamp) {
    vpu_mmio_[VPU_RDMA_STATUS].SetReadCallback(
        []() { return RdmaStatusReg::Get().FromValue(0).set_done(1 << kRdmaChannel).reg_value(); });
    vpu_mmio_[VPP_DUMMY_DATA1].SetReadCallback(
        [stamp]() { return static_cast<uint32_t>(stamp.value() >> 32); });
    vpu_mmio_[VPP_OSD_SC_DUMMY_DATA].SetReadCallback(
        [stamp]() { return static_cast<uint32_t>(stamp.value() & 0xFFFFFFFF); });
    display_engine_->OnVsyncForTesting(zx::time_monotonic(0));
    vpu_mmio_[VPU_RDMA_STATUS].SetReadCallback([]() { return 0; });
  }

  bool IsCanvasInUse(uint8_t canvas_idx) {
    return driver_test_.RunInEnvironmentTypeContext<bool>(
        [canvas_idx](AmlogicDisplayTestEnvironment& env) {
          return env.canvas().IsInUse(canvas_idx);
        });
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

  async::Loop registers_loop_{&kAsyncLoopConfigNeverAttachToThread};
  fake_registers::FakeRegisters hhi_registers_{registers_loop_.dispatcher()};
  fake_registers::FakeRegisters ao_rti_registers_{registers_loop_.dispatcher()};
  ddk_fake::FakeMmioRegRegion reset_mmio_{/*reg_size=*/4, /*reg_count=*/0x1000};
  inspect::Inspector inspector_;
  inspect::Node inspect_node_;
  fdf::UnownedSynchronizedDispatcher rdma_dispatcher_;
  libsync::Completion rdma_dispatcher_shutdown_;
  uint64_t afbc_rdma_auto3_ = 0;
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

TEST_F(FakeSysmemTest, ImportAfbcImageSubpageOffsetCrossesPageBoundary) {
  const uint64_t kPageSize = zx_system_get_page_size();
  // A 16x16 RGBA8 AFBC image occupies 2048 bytes (< kPageSize). With a sub-page
  // offset of kPageSize - 1024 (64-byte aligned), subpage_offset + image_bytes
  // equals kPageSize + 1024, which crosses into a second page even though
  // round_up(image_bytes, kPageSize) alone is only 1 page.
  const uint64_t kSubpageOffset = kPageSize - 1024;
  const uint64_t kPinOffset = 2 * kPageSize;
  const uint64_t kVmoUsableStart = kPinOffset + kSubpageOffset;
  const uint64_t kVmoSize = 4 * kPageSize;
  constexpr zx_paddr_t kFakeBasePaddr = 0x1'2345'0000;

  driver_test_.RunInEnvironmentTypeContext([](AmlogicDisplayTestEnvironment& env) {
    static constexpr std::array<zx_paddr_t, 1> kFakePaddrs = {kFakeBasePaddr};
    ASSERT_OK(fake_bti::SetPaddrs(env.bti(), cpp20::span<const zx_paddr_t>(kFakePaddrs)));
  });

  SetBufferCollectionBuilder([kVmoSize, kVmoUsableStart] {
    return std::make_unique<FakeBufferCollectionForAfbc>(
        fuchsia_images2::wire::PixelFormatModifier::kArmAfbc16X16SplitBlockSparseYuv, kVmoSize,
        kVmoUsableStart);
  });

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  static constexpr display::ImageMetadata kAfbcImageMetadata({
      .width = 16,
      .height = 16,
      .tiling_type = display::ImageTilingType::kLinear,
  });

  zx::result<display::DriverImageId> import_result =
      display_engine_->ImportImage(kAfbcImageMetadata, kBufferCollectionId, /*buffer_index=*/0);
  ASSERT_OK(import_result);
  const display::DriverImageId driver_image_id = import_result.value();
  ASSERT_NE(driver_image_id, display::kInvalidDriverImageId);

  // Verify BTI pinned [kPinOffset, kPinOffset + 2 * kPageSize), covering the
  // extra page crossed due to kSubpageOffset.
  driver_test_.RunInEnvironmentTypeContext(
      [kPinOffset, kPageSize](AmlogicDisplayTestEnvironment& env) {
        zx::result<std::vector<fake_bti::FakeBtiPinnedVmoInfo>> pinned_vmos =
            fake_bti::GetPinnedVmo(env.bti());
        ASSERT_OK(pinned_vmos);
        ASSERT_EQ(pinned_vmos->size(), 1u);
        EXPECT_EQ(pinned_vmos->at(0).offset, kPinOffset);
        EXPECT_EQ(pinned_vmos->at(0).size, 2 * kPageSize);

        zx_info_bti_t bti_info{};
        ASSERT_OK(env.bti()->get_info(ZX_INFO_BTI, &bti_info, sizeof(bti_info), nullptr, nullptr));
        EXPECT_EQ(bti_info.pmo_count, 1u);
      });

  // Verify ImageInfo records paddr + kSubpageOffset so the VPU MAFBC decoder
  // reads the AFBC header starting at vmo_usable_start rather than the page
  // boundary.
  const ImageInfo* image_info = display_engine_->FindImportedImageForTesting(driver_image_id);
  ASSERT_NE(image_info, nullptr);
  EXPECT_TRUE(image_info->is_afbc);
  EXPECT_EQ(image_info->image_width, 16u);
  EXPECT_EQ(image_info->image_height, 16u);
  EXPECT_EQ(image_info->paddr, kFakeBasePaddr + kSubpageOffset);

  display_engine_->ReleaseImage(driver_image_id);

  driver_test_.RunInEnvironmentTypeContext([](AmlogicDisplayTestEnvironment& env) {
    zx::result<std::vector<fake_bti::FakeBtiPinnedVmoInfo>> pinned_vmos =
        fake_bti::GetPinnedVmo(env.bti());
    ASSERT_OK(pinned_vmos);
    EXPECT_TRUE(pinned_vmos->empty());

    zx_info_bti_t bti_info{};
    ASSERT_OK(env.bti()->get_info(ZX_INFO_BTI, &bti_info, sizeof(bti_info), nullptr, nullptr));
    EXPECT_EQ(bti_info.pmo_count, 0u);
  });

  EXPECT_OK(display_engine_->ReleaseBufferCollection(kBufferCollectionId));
}

TEST_F(FakeSysmemTest, ImportImageMissingVmo) {
  std::atomic<FakeBufferCollectionBase*> collection = nullptr;
  SetBufferCollectionBuilder([&collection] {
    auto new_buffer_collection = std::make_unique<FakeBufferCollection>();
    new_buffer_collection->set_omit_vmo(true);
    collection.store(new_buffer_collection.get());
    return new_buffer_collection;
  });

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  static constexpr display::ImageMetadata kDisplayImageMetadata({
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  });
  EXPECT_STATUS(display_engine_->ImportImage(kDisplayImageMetadata, kBufferCollectionId,
                                             /*buffer_index=*/0),
                zx::error(ZX_ERR_INVALID_ARGS));

  EXPECT_OK(display_engine_->ReleaseBufferCollection(kBufferCollectionId));
}

TEST_F(FakeSysmemTest, ImportImageMissingVmoUsableStart) {
  std::atomic<FakeBufferCollectionBase*> collection = nullptr;
  SetBufferCollectionBuilder([&collection] {
    auto new_buffer_collection = std::make_unique<FakeBufferCollection>();
    new_buffer_collection->set_omit_vmo_usable_start(true);
    collection.store(new_buffer_collection.get());
    return new_buffer_collection;
  });

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  static constexpr display::ImageMetadata kDisplayImageMetadata({
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  });
  EXPECT_STATUS(display_engine_->ImportImage(kDisplayImageMetadata, kBufferCollectionId,
                                             /*buffer_index=*/0),
                zx::error(ZX_ERR_INVALID_ARGS));

  EXPECT_OK(display_engine_->ReleaseBufferCollection(kBufferCollectionId));
}

TEST_F(FakeSysmemTest, ImportAfbcImagePageAlignedOffset) {
  const uint64_t kPageSize = zx_system_get_page_size();
  // A 16x16 RGBA8 AFBC image occupies 2048 bytes (< kPageSize). With a page-aligned
  // offset (kSubpageOffset = 0), only 1 page needs to be pinned, and ImageInfo::paddr
  // matches kFakeBasePaddr directly without any sub-page adjustment.
  const uint64_t kPinOffset = 2 * kPageSize;
  const uint64_t kVmoUsableStart = kPinOffset;
  const uint64_t kVmoSize = 4 * kPageSize;
  constexpr zx_paddr_t kFakeBasePaddr = 0x1'2345'0000;

  driver_test_.RunInEnvironmentTypeContext([](AmlogicDisplayTestEnvironment& env) {
    static constexpr std::array<zx_paddr_t, 1> kFakePaddrs = {kFakeBasePaddr};
    ASSERT_OK(fake_bti::SetPaddrs(env.bti(), cpp20::span<const zx_paddr_t>(kFakePaddrs)));
  });

  SetBufferCollectionBuilder([kVmoSize, kVmoUsableStart] {
    return std::make_unique<FakeBufferCollectionForAfbc>(
        fuchsia_images2::wire::PixelFormatModifier::kArmAfbc16X16SplitBlockSparseYuv, kVmoSize,
        kVmoUsableStart);
  });

  constexpr display::DriverBufferCollectionId kBufferCollectionId(1);
  fidl::ServerEnd<fuchsia_sysmem2::BufferCollectionToken> token_server =
      ImportBufferCollection(kBufferCollectionId);

  static constexpr display::ImageMetadata kAfbcImageMetadata({
      .width = 16,
      .height = 16,
      .tiling_type = display::ImageTilingType::kLinear,
  });

  zx::result<display::DriverImageId> import_result =
      display_engine_->ImportImage(kAfbcImageMetadata, kBufferCollectionId, /*buffer_index=*/0);
  ASSERT_OK(import_result);
  const display::DriverImageId driver_image_id = import_result.value();
  ASSERT_NE(driver_image_id, display::kInvalidDriverImageId);

  // Verify BTI pinned exactly [kPinOffset, kPinOffset + 1 * kPageSize).
  driver_test_.RunInEnvironmentTypeContext(
      [kPinOffset, kPageSize](AmlogicDisplayTestEnvironment& env) {
        zx::result<std::vector<fake_bti::FakeBtiPinnedVmoInfo>> pinned_vmos =
            fake_bti::GetPinnedVmo(env.bti());
        ASSERT_OK(pinned_vmos);
        ASSERT_EQ(pinned_vmos->size(), 1u);
        EXPECT_EQ(pinned_vmos->at(0).offset, kPinOffset);
        EXPECT_EQ(pinned_vmos->at(0).size, 1 * kPageSize);

        zx_info_bti_t bti_info{};
        ASSERT_OK(env.bti()->get_info(ZX_INFO_BTI, &bti_info, sizeof(bti_info), nullptr, nullptr));
        EXPECT_EQ(bti_info.pmo_count, 1u);
      });

  const ImageInfo* image_info = display_engine_->FindImportedImageForTesting(driver_image_id);
  ASSERT_NE(image_info, nullptr);
  EXPECT_TRUE(image_info->is_afbc);
  EXPECT_EQ(image_info->image_width, 16u);
  EXPECT_EQ(image_info->image_height, 16u);
  EXPECT_EQ(image_info->paddr, kFakeBasePaddr);

  display_engine_->ReleaseImage(driver_image_id);

  driver_test_.RunInEnvironmentTypeContext([](AmlogicDisplayTestEnvironment& env) {
    zx::result<std::vector<fake_bti::FakeBtiPinnedVmoInfo>> pinned_vmos =
        fake_bti::GetPinnedVmo(env.bti());
    ASSERT_OK(pinned_vmos);
    EXPECT_TRUE(pinned_vmos->empty());

    zx_info_bti_t bti_info{};
    ASSERT_OK(env.bti()->get_info(ZX_INFO_BTI, &bti_info, sizeof(bti_info), nullptr, nullptr));
    EXPECT_EQ(bti_info.pmo_count, 0u);
  });

  EXPECT_OK(display_engine_->ReleaseBufferCollection(kBufferCollectionId));
}

TEST_F(AfbcAndCaptureEngineTest, ReleaseImageDeferredWhilePendingAndActive) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  const ImageInfo* linear_info = display_engine_->FindImportedImageForTesting(linear_image_id_);
  ASSERT_NE(linear_info, nullptr);
  const uint8_t linear_canvas_idx = linear_info->canvas_idx;
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  // Schedule linear_image_id_ on RDMA (pending; no VSync has latched it yet).
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(1));

  // Releasing while pending in RDMA must invalidate the ID immediately so it
  // cannot be submitted again, while deferring canvas/PMT cleanup.
  display_engine_->ReleaseImage(linear_image_id_);
  EXPECT_EQ(display_engine_->FindImportedImageForTesting(linear_image_id_), nullptr);
  EXPECT_EQ(display_engine_->CheckConfiguration(
                kPanelDisplayId, kAstroModeId, display::ColorConversion::kIdentity, linear_layers_),
            display::ConfigCheckResult::kInvalidConfig);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  // Latching stamp 1 means linear_image_id_ is now actively scanning out, so
  // it must still remain pinned.
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(1));
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  // Switching to afbc_image_id_ (stamp 2) and latching it supersedes stamp 1,
  // draining the deferred release and freeing the linear image's canvas.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, afbc_layers_,
                                       display::DriverConfigStamp(2));
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(2));
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 0u);
  EXPECT_FALSE(IsCanvasInUse(linear_canvas_idx));

  // Releasing afbc_image_id_ while stamp 2 is actively scanning out defers its
  // destruction until Deinitialize() stops hardware scanout.
  display_engine_->ReleaseImage(afbc_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);

  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id_));
  ShutdownRdmaDispatcher();
  display_engine_->Deinitialize();
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 0u);
}

TEST_F(AfbcAndCaptureEngineTest, ReleaseImageImmediateWhenAlreadySuperseded) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  const ImageInfo* linear_info = display_engine_->FindImportedImageForTesting(linear_image_id_);
  ASSERT_NE(linear_info, nullptr);
  const uint8_t linear_canvas_idx = linear_info->canvas_idx;

  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(1));
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(1));

  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, afbc_layers_,
                                       display::DriverConfigStamp(2));
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(2));

  // Stamp 1 is strictly older than the applied stamp 2, so ReleaseImage frees
  // linear_image_id_ immediately without deferring.
  display_engine_->ReleaseImage(linear_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 0u);
  EXPECT_FALSE(IsCanvasInUse(linear_canvas_idx));

  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id_));
  display_engine_->ReleaseImage(afbc_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
}

TEST_F(AfbcAndCaptureEngineTest, ReleaseImageImmediateWhenNeverSubmitted) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  const ImageInfo* linear_info = display_engine_->FindImportedImageForTesting(linear_image_id_);
  ASSERT_NE(linear_info, nullptr);
  const uint8_t linear_canvas_idx = linear_info->canvas_idx;

  display_engine_->ReleaseImage(linear_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 0u);
  EXPECT_FALSE(IsCanvasInUse(linear_canvas_idx));

  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id_));
  display_engine_->ReleaseImage(afbc_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 0u);
}

TEST_F(AfbcAndCaptureEngineTest, ReleaseImageDeferredAcrossResubmissionAndPendingRdma) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  const ImageInfo* linear_info = display_engine_->FindImportedImageForTesting(linear_image_id_);
  ASSERT_NE(linear_info, nullptr);
  const uint8_t linear_canvas_idx = linear_info->canvas_idx;

  // Submit linear_image_id_ at stamp 1 and latch it.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(1));
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(1));

  // Resubmit the same image at stamp 2, then release it while stamp 2 is pending.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(2));
  display_engine_->ReleaseImage(linear_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  // A VSync while RDMA is still pending (!ChannelDone) must not drain stamp 2.
  vpu_mmio_[VPU_RDMA_STATUS].SetReadCallback([]() { return 0; });
  display_engine_->OnVsyncForTesting(zx::time_monotonic(0));
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  // Latching stamp 2 still keeps linear_image_id_ pinned because stamp 2 is active.
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(2));
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  // Submitting and latching stamp 3 with afbc_image_id_ drains linear_image_id_.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, afbc_layers_,
                                       display::DriverConfigStamp(3));
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(3));
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 0u);
  EXPECT_FALSE(IsCanvasInUse(linear_canvas_idx));

  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id_));
  display_engine_->ReleaseImage(afbc_image_id_);
}

TEST_F(AfbcAndCaptureEngineTest, SelectiveDrainOfMultiplePendingReleaseImages) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  const ImageInfo* linear_info = display_engine_->FindImportedImageForTesting(linear_image_id_);
  ASSERT_NE(linear_info, nullptr);
  const uint8_t linear_canvas_idx = linear_info->canvas_idx;

  // Queue stamp 1 (linear) and stamp 2 (AFBC), and release both before VSync.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(1));
  display_engine_->ReleaseImage(linear_image_id_);

  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, afbc_layers_,
                                       display::DriverConfigStamp(2));
  display_engine_->ReleaseImage(afbc_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 2u);
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  // Latching stamp 2 must drain only stamp 1 (linear) while keeping stamp 2 (AFBC).
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(2));
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
  EXPECT_FALSE(IsCanvasInUse(linear_canvas_idx));

  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id_));
}

TEST_F(AfbcAndCaptureEngineTest, InvalidOrNonMonotonicConfigStampCannotBypassDeferredRelease) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  const ImageInfo* linear_info = display_engine_->FindImportedImageForTesting(linear_image_id_);
  ASSERT_NE(linear_info, nullptr);
  const uint8_t linear_canvas_idx = linear_info->canvas_idx;

  // Submit and latch a valid configuration at stamp 10.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(10));
  SimulateRdmaCompletionAndVsync(display::DriverConfigStamp(10));

  // Invalid, equal, decreasing, and RDMA-sentinel stamps must all be rejected
  // and must not overwrite linear_image_id_'s last_submitted_config_stamp.
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::kInvalidDriverConfigStamp);
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(5));
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(10));
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(kRdmaTableReserved));

  // Releasing linear_image_id_ must still defer destruction because stamp 10 is active.
  display_engine_->ReleaseImage(linear_image_id_);
  EXPECT_EQ(display_engine_->PendingReleaseImageCountForTesting(), 1u);
  EXPECT_TRUE(IsCanvasInUse(linear_canvas_idx));

  EXPECT_OK(display_engine_->ReleaseCapture(capture_image_id_));
  display_engine_->ReleaseImage(afbc_image_id_);
}

TEST_F(AfbcAndCaptureEngineTest, BootloaderCanvasReleasedOnceAfterFirstLatchedVsync) {
  ASSERT_NO_FATAL_FAILURE(ImportAfbcAndCaptureImages());

  auto release_count = [&] {
    return driver_test_.RunInEnvironmentTypeContext<size_t>([](AmlogicDisplayTestEnvironment& env) {
      return env.canvas().bootloader_canvas_release_count();
    });
  };

  // Before any Fuchsia frame latches, bootloader splash slot 0x40 must stay reserved.
  EXPECT_EQ(release_count(), 0u);
  display_engine_->SubmitConfiguration(kPanelDisplayId, kAstroModeId,
                                       display::ColorConversion::kIdentity, linear_layers_,
                                       display::DriverConfigStamp(1));
  EXPECT_EQ(release_count(), 0u);

  // VSync with RDMA still pending must not release slot 0x40.
  vpu_mmio_[VPU_RDMA_STATUS].SetReadCallback([] { return 0; });
  display_engine_->OnVsyncForTesting(zx::time_monotonic(0));
  EXPECT_EQ(release_count(), 0u);

  // Once stamp 1 latches on VSync, slot 0x40 is released exactly once.
  vpu_mmio_[VPU_RDMA_STATUS].SetReadCallback(
      [] { return RdmaStatusReg::Get().FromValue(0).set_done(1u << kRdmaChannel).reg_value(); });
  vpu_mmio_[VPP_DUMMY_DATA1].SetReadCallback([] { return 0; });
  vpu_mmio_[VPP_OSD_SC_DUMMY_DATA].SetReadCallback([] { return 1; });
  display_engine_->OnVsyncForTesting(zx::time_monotonic(0));
  EXPECT_EQ(release_count(), 1u);

  // Subsequent VSyncs do not issue duplicate FIDL calls.
  display_engine_->OnVsyncForTesting(zx::time_monotonic(1));
  EXPECT_EQ(release_count(), 1u);

  ReleaseAfbcAndCaptureImages();
}

TEST_F(AfbcAndCaptureEngineTest, BootloaderCanvasReleasedOnDeinitializeBeforeFirstVsync) {
  auto release_count = [&] {
    return driver_test_.RunInEnvironmentTypeContext<size_t>([](AmlogicDisplayTestEnvironment& env) {
      return env.canvas().bootloader_canvas_release_count();
    });
  };

  EXPECT_EQ(release_count(), 0u);
  if (rdma_dispatcher_->get() != nullptr) {
    fdf_dispatcher_shutdown_async(rdma_dispatcher_->get());
    driver_test_.runtime().RunUntil([this] { return rdma_dispatcher_shutdown_.signaled(); });
    rdma_dispatcher_ = fdf::UnownedSynchronizedDispatcher{};
  }
  display_engine_->Deinitialize();
  EXPECT_EQ(release_count(), 1u);
}

TEST_F(FakeSysmemTest, CaptureDisabledByConfig) {
  display_engine_.reset();
  structured_config::Config config;
  config.enable_capture() = false;
  display_engine_ = std::make_unique<DisplayEngine>(driver_test_.driver()->incoming_namespace(),
                                                    &engine_events_, config);
  ASSERT_EQ(display_engine_->GetCommonProtocolsAndResources(), ZX_OK);
  display_engine_->SetFormatSupportCheck([](auto) { return true; });

  const display::EngineInfo engine_info = display_engine_->CompleteCoordinatorConnection();
  EXPECT_FALSE(engine_info.is_capture_supported());

  constexpr display::DriverBufferCollectionId kBufferCollectionId(42);
  auto [token_client, token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  EXPECT_OK(display_engine_->ImportBufferCollection(kBufferCollectionId, std::move(token_client)));

  static constexpr display::ImageBufferUsage kCaptureUsage({
      .tiling_type = display::ImageTilingType::kCapture,
  });
  EXPECT_STATUS(display_engine_->SetBufferCollectionConstraints(kCaptureUsage, kBufferCollectionId),
                ZX_ERR_NOT_SUPPORTED);
  EXPECT_STATUS(display_engine_->ImportImageForCapture(kBufferCollectionId, /*buffer_index=*/0),
                ZX_ERR_NOT_SUPPORTED);
  EXPECT_STATUS(display_engine_->StartCapture(display::DriverCaptureImageId(1)),
                ZX_ERR_NOT_SUPPORTED);
  EXPECT_STATUS(display_engine_->ReleaseCapture(display::DriverCaptureImageId(1)),
                ZX_ERR_NOT_SUPPORTED);

  EXPECT_OK(display_engine_->ReleaseBufferCollection(kBufferCollectionId));
}

}  // namespace

}  // namespace amlogic_display
