// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/default.h>
#include <lib/async/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/ddk/debug.h>
#include <lib/driver/mmio/cpp/mmio.h>
#include <lib/driver/mock-mmio/cpp/region.h>
#include <lib/fake-bti/bti.h>
#include <lib/image-format/image_format.h>
#include <lib/zbi-format/graphics.h>
#include <lib/zbitl/items/graphics.h>
#include <stdint.h>
#include <unistd.h>
#include <zircon/syscalls.h>

#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <memory>
#include <mutex>
#include <utility>
#include <vector>

#include <zxtest/zxtest.h>

#include "src/camera/drivers/hw_accel/ge2d/ge2d.h"
#include "src/camera/drivers/hw_accel/ge2d/ge2d_regs.h"
#include "src/camera/drivers/hw_accel/task/task.h"
#include "src/camera/drivers/test_utils/fake_buffer_collection.h"
#include "src/devices/lib/sysmem/sysmem.h"
#include "src/lib/fsl/handles/object_info.h"

namespace ge2d {
namespace {

constexpr uint32_t kWidth = 1080;
constexpr uint32_t kHeight = 768;
constexpr uint32_t kNumberOfBuffers = 8;
constexpr uint32_t kNumberOfMmios = 1000;
constexpr uint32_t kImageFormatTableSize = 8;
constexpr uint32_t kMaxTasks = 10;

static uint8_t GenFakeCanvasId(zx_handle_t vmo) {
  zx_info_handle_basic_t info;
  zx_object_get_info(vmo, ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);

  uint8_t out_id = 0;
  for (uint32_t i = 0; i < 8; i++) {
    out_id ^= (info.koid >> (i * 8)) & 0xff;
  }

  return out_id;
}

class FakeCanvasProtocol : public fidl::WireServer<fuchsia_hardware_amlogiccanvas::Device> {
 public:
  explicit FakeCanvasProtocol(async_dispatcher_t* dispatcher = nullptr)
      : dispatcher_(dispatcher ? dispatcher : async_get_default_dispatcher()) {}

  void OnFidlClosed(fidl::UnbindInfo info) {}

  void Serve(fidl::ServerEnd<fuchsia_hardware_amlogiccanvas::Device> server_end) {
    binding_.emplace(dispatcher_, std::move(server_end), this,
                     std::mem_fn(&FakeCanvasProtocol::OnFidlClosed));
  }

  void Config(ConfigRequestView request, ConfigCompleter::Sync& completer) override {
    uint8_t id = GenFakeCanvasId(request->vmo.get());
    request->vmo.reset();
    completer.ReplySuccess(id);
  }

  void Free(FreeRequestView request, FreeCompleter::Sync& completer) override {
    completer.ReplySuccess();
  }

 private:
  async_dispatcher_t* dispatcher_;
  std::optional<fidl::ServerBinding<fuchsia_hardware_amlogiccanvas::Device>> binding_;
};

template <typename T>
mock_mmio::Register& GetMockReg(mock_mmio::Region& registers) {
  return registers[T::Get().addr()];
}

void DuplicateWatermarkInfo(const water_mark_info_t& input, const zx::vmo& vmo, uint32_t count,
                            std::vector<water_mark_info_t>* output) {
  for (uint32_t i = 0; i < count; i++) {
    output->push_back(input);
    output->back().watermark_vmo = vmo.get();
  }
}

void CreateContiguousWatermarkVmos(const zx::bti& bti_handle, uint32_t watermark_size,
                                   uint32_t input_watermark_count,
                                   std::vector<zx::vmo>& watermark_input_contiguous_vmos,
                                   zx::vmo& watermark_blended_contiguous_vmo) {
  for (uint32_t i = 0; i < input_watermark_count; i++) {
    zx::vmo vmo;
    EXPECT_OK(zx::vmo::create_contiguous(bti_handle, watermark_size, 0, &vmo));
    watermark_input_contiguous_vmos.push_back(std::move(vmo));
  }
  EXPECT_OK(
      zx::vmo::create_contiguous(bti_handle, watermark_size, 0, &watermark_blended_contiguous_vmo));
}

// Integration test for the driver defined in zircon/system/dev/camera/arm-isp.
class TaskTest : public zxtest::Test {
 public:
  void ProcessFrameCallback(uint32_t input_buffer_index, uint32_t output_buffer_index,
                            frame_status_t status, uint64_t capture_timestamp) {
    std::lock_guard al(lock_);
    callback_check_.emplace_back(input_buffer_index, output_buffer_index, capture_timestamp);
    frame_ready_ = true;
    event_.notify_one();
    if (status != FRAME_STATUS_OK) {
      frame_status_error_ = true;
    }
  }

  void ResChangeCallback() {
    std::lock_guard al(lock_);
    frame_ready_ = true;
    event_.notify_one();
  }

  void RemoveTaskCallback(task_remove_status_t status) {
    std::lock_guard al(lock_);
    frame_ready_ = true;
    event_.notify_one();
  }

  void WaitAndReset() {
    std::lock_guard al(lock_);
    while (frame_ready_ == false) {
      event_.wait(lock_);
    }
    frame_ready_ = false;
  }

  uint32_t GetCallbackSize() {
    std::lock_guard al(lock_);
    return static_cast<uint32_t>(callback_check_.size());
  }

  uint32_t GetCallbackBackOutputBufferIndex() {
    std::lock_guard al(lock_);
    return std::get<1>(callback_check_.back());
  }

  uint32_t GetCallbackBackInputBufferIndex() {
    std::lock_guard al(lock_);
    return std::get<0>(callback_check_.back());
  }

  uint64_t GetCallbackBackCaptureTimestamp() {
    std::lock_guard al(lock_);
    return std::get<2>(callback_check_.back());
  }

 protected:
  enum class TaskType { kResize, kWatermark };

  void SetUpBufferCollections(uint32_t buffer_collection_count) {
    frame_ready_ = false;
    ASSERT_OK(camera::GetImageFormat(output_image_format_table_[0],
                                     static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12),
                                     kWidth, kHeight));
    ASSERT_OK(camera::GetImageFormat(output_image_format_table_[1],
                                     static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12),
                                     kWidth / 2, kHeight / 2));
    ASSERT_OK(camera::GetImageFormat(output_image_format_table_[2],
                                     static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12),
                                     kWidth / 4, kHeight / 4));
    // Set up fake Resize info, Watermark info, Watermark vmo.
    resize_info_.crop.x = 100;
    resize_info_.crop.y = 100;
    resize_info_.crop.width = 50;
    resize_info_.crop.height = 50;
    resize_info_.output_rotation = GE2D_ROTATION_ROTATION_0;
    watermark_info_.loc_x = 100;
    watermark_info_.loc_y = 100;
    ASSERT_OK(
        camera::GetImageFormat(watermark_info_.wm_image_format,
                               static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kR8G8B8A8),
                               kWidth / 4, kHeight / 4));
    ASSERT_OK(fake_bti_create(bti_handle_.reset_and_get_address()));

    uint32_t watermark_size = static_cast<uint32_t>(
        ImageFormatImageSize(sysmem::banjo_to_fidl(watermark_info_.wm_image_format)));

    zx_status_t status = zx_vmo_create_contiguous(bti_handle_.get(), watermark_size, 0,
                                                  watermark_vmo_.reset_and_get_address());
    ASSERT_OK(status);

    DuplicateWatermarkInfo(watermark_info_, watermark_vmo_, kImageFormatTableSize,
                           &duplicated_watermark_info_);
    // Slot 2 has frame dimensions equal to the watermark (kWidth/4 x kHeight/4), so place its
    // watermark at (0, 0) to stay within frame bounds.
    duplicated_watermark_info_[2].loc_x = 0;
    duplicated_watermark_info_[2].loc_y = 0;

    status = camera::CreateContiguousBufferCollectionInfo(
        input_buffer_collection_, output_image_format_table_[0], bti_handle_.get(),
        buffer_collection_count);
    ASSERT_OK(status);

    status = camera::CreateContiguousBufferCollectionInfo(
        output_buffer_collection_, output_image_format_table_[0], bti_handle_.get(),
        buffer_collection_count);
    ASSERT_OK(status);

    CreateContiguousWatermarkVmos(
        bti_handle_, watermark_size, static_cast<uint32_t>(duplicated_watermark_info_.size()),
        watermark_input_contiguous_vmos_, watermark_blended_contiguous_vmo_);
  }

  // Sets up Ge2dDevice, initialize a task.
  // Returns a task id.
  zx_status_t SetupForFrameProcessing(mock_mmio::Region& fake_regs, uint32_t& resize_task,
                                      uint32_t& watermark_task) {
    SetUpBufferCollections(kNumberOfBuffers);

    zx::port port;
    EXPECT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));

    frame_callback_.frame_ready = [](void* ctx, const frame_available_info* info) {
      EXPECT_EQ(static_cast<TaskTest*>(ctx)->output_image_format_index_,
                info->metadata.image_format_index);
      return static_cast<TaskTest*>(ctx)->ProcessFrameCallback(info->metadata.input_buffer_index,
                                                               info->buffer_id, info->frame_status,
                                                               info->metadata.capture_timestamp);
    };
    frame_callback_.ctx = this;

    res_callback_.frame_resolution_changed = [](void* ctx, const frame_available_info* info) {
      EXPECT_EQ(static_cast<TaskTest*>(ctx)->output_image_format_index_,
                info->metadata.image_format_index);
      return static_cast<TaskTest*>(ctx)->ResChangeCallback();
    };
    res_callback_.ctx = this;

    remove_task_callback_.task_removed = [](void* ctx, task_remove_status_t status) {
      return static_cast<TaskTest*>(ctx)->RemoveTaskCallback(status);
    };
    remove_task_callback_.ctx = this;

    EXPECT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &irq_));
    EXPECT_OK(port.duplicate(ZX_RIGHT_SAME_RIGHTS, &port_));

    zx::interrupt irq;
    EXPECT_OK(irq_.duplicate(ZX_RIGHT_SAME_RIGHTS, &irq));

    ge2d_device_ = std::make_unique<Ge2dDevice>(
        nullptr, fdf::MmioBuffer(fake_regs.GetMmioBuffer()), std::move(irq), std::move(bti_handle_),
        std::move(port), std::move(watermark_input_contiguous_vmos_),
        std::move(watermark_blended_contiguous_vmo_), take_fake_canvas());

    uint32_t task_id;
    zx::vmo watermark_vmo;
    EXPECT_OK(watermark_vmo_.duplicate(ZX_RIGHT_SAME_RIGHTS, &watermark_vmo));
    zx_status_t status = ge2d_device_->Ge2dInitTaskWaterMark(
        &input_buffer_collection_, &output_buffer_collection_, duplicated_watermark_info_.data(),
        duplicated_watermark_info_.size(), output_image_format_table_, kImageFormatTableSize, 0,
        &frame_callback_, &res_callback_, &remove_task_callback_, &task_id);
    EXPECT_OK(status);
    watermark_task = task_id;

    status = ge2d_device_->Ge2dInitTaskResize(
        &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
        &output_image_format_table_[0], output_image_format_table_, kImageFormatTableSize, 0,
        &frame_callback_, &res_callback_, &remove_task_callback_, &task_id);
    EXPECT_OK(status);
    resize_task = task_id;
    output_image_format_index_ = 0;

    // Start the thread.
    EXPECT_OK(ge2d_device_->StartThread());

    return ZX_OK;
  }

  void SetUp() override {
    loop_.StartThread("canvas-handler-loop");
    auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_amlogiccanvas::Device>();
    ASSERT_OK(endpoints);
    canvas_.SyncCall(&FakeCanvasProtocol::Serve, std::move(endpoints.value().server));
    fake_canvas_ = std::move(endpoints.value().client);
    borrowed_fake_canvas_ = fake_canvas_.borrow();
  }

  fidl::ClientEnd<fuchsia_hardware_amlogiccanvas::Device> take_fake_canvas() {
    return std::move(fake_canvas_);
  }

  fidl::UnownedClientEnd<fuchsia_hardware_amlogiccanvas::Device> fake_canvas() {
    return borrowed_fake_canvas_.value();
  }

  void TearDown() override {
    EXPECT_OK(camera::DestroyContiguousBufferCollection(input_buffer_collection_));
    EXPECT_OK(camera::DestroyContiguousBufferCollection(output_buffer_collection_));
  }

  void TriggerInterrupts(TaskType type) {
    uint32_t count = (type == TaskType::kWatermark) ? 3 : 1;
    for (uint32_t i = 0; i < count; i++) {
      // Trigger the interrupt manually.
      zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
      EXPECT_OK(port_.queue(&packet));
    }
  }

  zx::vmo watermark_vmo_;
  zx::bti bti_handle_;
  zx::port port_;
  zx::interrupt irq_;
  hw_accel_frame_callback_t frame_callback_;
  hw_accel_res_change_callback_t res_callback_;
  hw_accel_remove_task_callback_t remove_task_callback_;
  // Array of output Image formats.
  image_format_2_t output_image_format_table_[kImageFormatTableSize] = {};
  resize_info_t resize_info_;
  water_mark_info_t watermark_info_;
  std::vector<water_mark_info_t> duplicated_watermark_info_;
  buffer_collection_info_2_t input_buffer_collection_;
  buffer_collection_info_2_t output_buffer_collection_;
  std::vector<zx::vmo> watermark_input_contiguous_vmos_;
  zx::vmo watermark_blended_contiguous_vmo_;
  std::unique_ptr<Ge2dDevice> ge2d_device_;
  uint32_t output_image_format_index_;
  bool frame_status_error_ = false;

 private:
  std::vector<std::tuple<uint32_t, uint32_t, uint64_t>> callback_check_;
  bool frame_ready_;
  std::mutex lock_;
  std::condition_variable_any event_;
  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  async_patterns::TestDispatcherBound<FakeCanvasProtocol> canvas_{loop_.dispatcher(),
                                                                  std::in_place};
  fidl::ClientEnd<fuchsia_hardware_amlogiccanvas::Device> fake_canvas_;
  std::optional<fidl::UnownedClientEnd<fuchsia_hardware_amlogiccanvas::Device>>
      borrowed_fake_canvas_;
};

TEST_F(TaskTest, BasicCreationTest) {
  SetUpBufferCollections(kNumberOfBuffers);
  auto resize_task = std::make_unique<Ge2dTask>();
  auto watermark_task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = resize_task->InitResize(
      &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
      &output_image_format_table_[0], output_image_format_table_, kImageFormatTableSize, 0,
      &frame_callback_, &res_callback_, &remove_task_callback_, bti_handle_, fake_canvas());
  EXPECT_OK(status);
  status = watermark_task->InitWatermark(
      &input_buffer_collection_, &output_buffer_collection_, duplicated_watermark_info_.data(),
      output_image_format_table_, kImageFormatTableSize, 0, watermark_input_contiguous_vmos_,
      watermark_blended_contiguous_vmo_, &frame_callback_, &res_callback_, &remove_task_callback_,
      bti_handle_, fake_canvas());
  EXPECT_OK(status);
}

// This test sanity checks the canvas id's returned for a Frame by generating
// a fake canvas id that is a function of the vmo handle.
TEST_F(TaskTest, CanvasIdTest) {
  SetUpBufferCollections(kNumberOfBuffers);
  auto task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = task->InitResize(&input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                            &output_image_format_table_[0], output_image_format_table_,
                            kImageFormatTableSize, 0, &frame_callback_, &res_callback_,
                            &remove_task_callback_, bti_handle_, fake_canvas());
  EXPECT_OK(status);
  for (uint32_t i = 0; i < input_buffer_collection_.buffer_count; i++) {
    zx_handle_t vmo_handle = input_buffer_collection_.buffers[i].vmo;
    const image_canvas_id_t& canvas_ids = task->GetInputCanvasIds(i);
    // We only test the UV Frame here because for the canvas id allocation of
    // the Y frame, the vmo handle is duplicated, so the vmo's won't match.
    EXPECT_EQ(GenFakeCanvasId(vmo_handle), canvas_ids.canvas_idx[kUVComponent].id());
  }
  std::deque<fzl::VmoPool::Buffer> output_buffers;
  for (uint32_t i = 0; i < output_buffer_collection_.buffer_count; i++) {
    output_buffers.push_front(*task->WriteLockOutputBuffer());
  }
  uint32_t count = 0;
  while (!output_buffers.empty()) {
    count++;
    auto buffer = std::move(output_buffers.back());
    output_buffers.pop_back();
    zx_handle_t vmo_handle = buffer.vmo_handle();
    const image_canvas_id_t& canvas_ids = task->GetOutputCanvasIds(vmo_handle);
    // We only test the UV Frame here because for the canvas id allocation of
    // the Y frame, the vmo handle is duplicated, so the vmo's won't match.
    EXPECT_EQ(GenFakeCanvasId(vmo_handle), canvas_ids.canvas_idx[kUVComponent].id());
    task->ReleaseOutputBuffer(std::move(buffer));
  }
  ZX_ASSERT(count == output_buffer_collection_.buffer_count);
}

TEST_F(TaskTest, WatermarkResTest) {
  SetUpBufferCollections(kNumberOfBuffers);
  auto wm_task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = wm_task->InitWatermark(
      &input_buffer_collection_, &output_buffer_collection_, duplicated_watermark_info_.data(),
      output_image_format_table_, kImageFormatTableSize, 0, watermark_input_contiguous_vmos_,
      watermark_blended_contiguous_vmo_, &frame_callback_, &res_callback_, &remove_task_callback_,
      bti_handle_, fake_canvas());
  EXPECT_OK(status);
  image_format_2_t format = wm_task->WatermarkFormat();
  EXPECT_EQ(format.display_width, kWidth / 4);
  EXPECT_EQ(format.display_height, kHeight / 4);
}

TEST_F(TaskTest, InitOutputResTest) {
  SetUpBufferCollections(kNumberOfBuffers);
  auto resize_task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = resize_task->InitResize(
      &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
      &output_image_format_table_[2], output_image_format_table_, kImageFormatTableSize, 2,
      &frame_callback_, &res_callback_, &remove_task_callback_, bti_handle_, fake_canvas());
  EXPECT_OK(status);
  image_format_2_t format = resize_task->output_format();
  EXPECT_EQ(format.display_width, kWidth / 4);
  EXPECT_EQ(format.display_height, kHeight / 4);
}

TEST_F(TaskTest, InitInputResTest) {
  SetUpBufferCollections(kNumberOfBuffers);
  auto resize_task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = resize_task->InitResize(
      &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
      &output_image_format_table_[2], output_image_format_table_, kImageFormatTableSize, 2,
      &frame_callback_, &res_callback_, &remove_task_callback_, bti_handle_, fake_canvas());
  EXPECT_OK(status);
  image_format_2_t format = resize_task->input_format();
  EXPECT_EQ(format.display_width, kWidth / 4);
  EXPECT_EQ(format.display_height, kHeight / 4);
}

TEST_F(TaskTest, InvalidFormatTest) {
  SetUpBufferCollections(kNumberOfBuffers);
  image_format_2_t format;
  EXPECT_OK(camera::GetImageFormat(
      format, static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12), kWidth, kHeight));
  format.pixel_format.type = ZBI_PIXEL_FORMAT_MONO_8;
  auto task = std::make_unique<Ge2dTask>();
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            task->InitResize(&input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                             &format, output_image_format_table_, kImageFormatTableSize, 0,
                             &frame_callback_, &res_callback_, &remove_task_callback_, bti_handle_,
                             fake_canvas()));
}

TEST_F(TaskTest, InvalidVmoTest) {
  SetUpBufferCollections(0);
  auto task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = task->InitResize(&input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                            &output_image_format_table_[0], output_image_format_table_,
                            kImageFormatTableSize, 0, &frame_callback_, &res_callback_,
                            &remove_task_callback_, bti_handle_, fake_canvas());
  // Expecting Task setup to be returning an error when there are
  // no VMOs in the buffer collection. At the moment VmoPool library
  // doesn't return an error.
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);
}

TEST_F(TaskTest, InitTaskTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  [[maybe_unused]] uint32_t resize_task_id, watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  std::vector<uint32_t> received_ids;
  for (uint32_t i = 0; i < kMaxTasks; i++) {
    uint32_t task_id;
    zx_status_t status = ge2d_device_->Ge2dInitTaskResize(
        &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
        &output_image_format_table_[0], output_image_format_table_, kImageFormatTableSize, 0,
        &frame_callback_, &res_callback_, &remove_task_callback_, &task_id);
    EXPECT_OK(status);
    // Check to see if we are getting unique task ids.
    auto entry = find(received_ids.begin(), received_ids.end(), task_id);
    EXPECT_EQ(received_ids.end(), entry);
    received_ids.push_back(task_id);
    status = ge2d_device_->Ge2dInitTaskWaterMark(
        &input_buffer_collection_, &output_buffer_collection_, duplicated_watermark_info_.data(),
        duplicated_watermark_info_.size(), output_image_format_table_, kImageFormatTableSize, 0,
        &frame_callback_, &res_callback_, &remove_task_callback_, &task_id);
    EXPECT_OK(status);
    // Check to see if we are getting unique task ids.
    entry = find(received_ids.begin(), received_ids.end(), task_id);
    EXPECT_EQ(received_ids.end(), entry);
    received_ids.push_back(task_id);
  }
  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, RemoveTaskTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id, watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Valid id.
  ASSERT_NO_DEATH(([this, resize_task_id]() { ge2d_device_->Ge2dRemoveTask(resize_task_id); }));
  ASSERT_NO_DEATH(
      ([this, watermark_task_id]() { ge2d_device_->Ge2dRemoveTask(watermark_task_id); }));

  // Invalid id.
  ASSERT_DEATH(([this, resize_task_id]() { ge2d_device_->Ge2dRemoveTask(resize_task_id + 10); }));
  ASSERT_DEATH(
      ([this, watermark_task_id]() { ge2d_device_->Ge2dRemoveTask(watermark_task_id + 10); }));

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, UseAfterFreeRegressionTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id, watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  struct SyncState {
    std::mutex lock;
    std::condition_variable cv;
    bool removed = false;
    task_remove_status_t status = TASK_REMOVE_STATUS_ERROR_INVALID;
  } sync;
  const hw_accel_remove_task_callback_t sync_remove_callback = {
      .task_removed =
          [](void* ctx, task_remove_status_t status) {
            auto* state = static_cast<SyncState*>(ctx);
            std::lock_guard lock(state->lock);
            state->removed = true;
            state->status = status;
            state->cv.notify_one();
          },
      .ctx = &sync,
  };
  struct StopOnExit {
    Ge2dDevice* device;
    ~StopOnExit() { device->StopThread(); }
  } stop_on_exit{ge2d_device_.get()};

  uint32_t sync_task_id = 0;
  ASSERT_OK(ge2d_device_->Ge2dInitTaskResize(
      &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
      &output_image_format_table_[0], output_image_format_table_, kImageFormatTableSize, 0,
      &frame_callback_, &res_callback_, &sync_remove_callback, &sync_task_id));

  // Gate the processing thread in WaitForInterrupt on an initial resize frame so resize_task_id
  // and watermark_task_id remain in task_map_ while RemoveTask and subsequent ops are queued.
  ASSERT_OK(ge2d_device_->Ge2dProcessFrame(resize_task_id, 0, 0));

  const rect_t crop_rect = {.x = 0, .y = 0, .width = 32, .height = 32};
  ge2d_device_->Ge2dRemoveTask(resize_task_id);
  ge2d_device_->Ge2dSetCropRect(resize_task_id, &crop_rect);
  EXPECT_OK(ge2d_device_->Ge2dSetOutputResolution(resize_task_id, 1));
  EXPECT_OK(ge2d_device_->Ge2dProcessFrame(resize_task_id, 1, 0));
  ge2d_device_->Ge2dRemoveTask(resize_task_id);
  ge2d_device_->Ge2dRemoveTask(watermark_task_id);
  EXPECT_OK(ge2d_device_->Ge2dSetInputAndOutputResolution(watermark_task_id, 1));
  ge2d_device_->Ge2dRemoveTask(sync_task_id);

  // Unblock the initial frame (plus an extra packet so unfixed code would not block on the second
  // frame) and wait for the trailing sync_task_id removal to prove the queue drained completely.
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  ASSERT_OK(port_.queue(&packet));
  ASSERT_OK(port_.queue(&packet));

  {
    std::unique_lock lock(sync.lock);
    sync.cv.wait(lock, [&sync] { return sync.removed; });
    EXPECT_EQ(TASK_REMOVE_STATUS_OK, sync.status);
  }

  EXPECT_EQ(1u, GetCallbackSize());
  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, ProcessInvalidFrameTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  [[maybe_unused]] uint32_t resize_task_id, watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Invalid task id.
  zx_status_t status = ge2d_device_->Ge2dProcessFrame(0xFF, 0, 0);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, InvalidBufferProcessFrameTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  [[maybe_unused]] uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Invalid buffer id.
  zx_status_t status = ge2d_device_->Ge2dProcessFrame(watermark_task_id, kNumberOfBuffers, 0);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, ProcessFrameTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Valid buffer & task id.
  zx_status_t status = ge2d_device_->Ge2dProcessFrame(resize_task_id, kNumberOfBuffers - 1, 0);
  EXPECT_OK(status);

  // Trigger the interrupt manually.
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  EXPECT_OK(port_.queue(&packet));

  // Check if the callback was called.
  WaitAndReset();
  EXPECT_EQ(1, GetCallbackSize());
  EXPECT_FALSE(frame_status_error_);

  ASSERT_OK(ge2d_device_->StopThread());

  fake_regs.VerifyAll();
}

TEST_F(TaskTest, SetOutputResTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  output_image_format_index_ = 2;
  zx_status_t status = ge2d_device_->Ge2dSetOutputResolution(resize_task_id, 2);
  EXPECT_OK(status);
  WaitAndReset();

  // Valid buffer & task id.
  status = ge2d_device_->Ge2dProcessFrame(resize_task_id, kNumberOfBuffers - 1, 0);
  EXPECT_OK(status);

  // Trigger the interrupt manually.
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  EXPECT_OK(port_.queue(&packet));

  // Check if the callback was called.
  // The callback first tests to make sure the output res index matches what we
  // changed it to above.
  WaitAndReset();
  EXPECT_EQ(1, GetCallbackSize());
  EXPECT_FALSE(frame_status_error_);

  ASSERT_OK(ge2d_device_->StopThread());

  fake_regs.VerifyAll();
}

TEST_F(TaskTest, SetInputAndOutputResTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  zx_status_t status = ge2d_device_->Ge2dSetInputAndOutputResolution(resize_task_id, 2);
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, status);

  output_image_format_index_ = 2;
  status = ge2d_device_->Ge2dSetInputAndOutputResolution(watermark_task_id, 2);
  EXPECT_OK(status);
  WaitAndReset();

  // Valid buffer & task id.
  status = ge2d_device_->Ge2dProcessFrame(watermark_task_id, kNumberOfBuffers - 1, 0);
  EXPECT_OK(status);

  // Trigger the three interrupts manually.
  TriggerInterrupts(TaskType::kWatermark);
  // Check if the callback was called.
  // The callback first tests to make sure the output res index matches what we
  // changed it to above.
  WaitAndReset();
  EXPECT_EQ(1, GetCallbackSize());
  EXPECT_FALSE(frame_status_error_);

  ASSERT_OK(ge2d_device_->StopThread());

  fake_regs.VerifyAll();
}

TEST_F(TaskTest, ReleaseValidFrameTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Valid buffer & task id.
  zx_status_t status = ge2d_device_->Ge2dProcessFrame(resize_task_id, kNumberOfBuffers - 1, 0);
  EXPECT_OK(status);

  // Trigger the interrupt manually.
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  EXPECT_OK(port_.queue(&packet));

  // Check if the callback was called.
  WaitAndReset();
  EXPECT_EQ(1, GetCallbackSize());
  EXPECT_FALSE(frame_status_error_);

  // There is no output buffer to release at the moment. But let's keep this code
  // in place so we can add a test for this later.
  ASSERT_NO_DEATH(([this, resize_task_id]() {
    ge2d_device_->Ge2dReleaseFrame(resize_task_id, GetCallbackBackOutputBufferIndex());
  }));

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, ReleaseInValidFrameTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Valid buffer & task id.
  zx_status_t status = ge2d_device_->Ge2dProcessFrame(resize_task_id, kNumberOfBuffers - 1, 0);
  EXPECT_OK(status);

  // Trigger the interrupt manually.
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  EXPECT_OK(port_.queue(&packet));

  // Check if the callback was called.
  WaitAndReset();
  EXPECT_EQ(1, GetCallbackSize());
  EXPECT_FALSE(frame_status_error_);

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, MultipleProcessFrameTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Process few frames, putting them in a queue
  zx_status_t status = ge2d_device_->Ge2dProcessFrame(resize_task_id, kNumberOfBuffers - 1, 0);
  EXPECT_OK(status);
  status = ge2d_device_->Ge2dProcessFrame(watermark_task_id, kNumberOfBuffers - 2, 0);
  EXPECT_OK(status);
  status = ge2d_device_->Ge2dProcessFrame(resize_task_id, kNumberOfBuffers - 3, 0);
  EXPECT_OK(status);
  status = ge2d_device_->Ge2dProcessFrame(watermark_task_id, kNumberOfBuffers - 4, 0);
  EXPECT_OK(status);

  constexpr TaskType kType[] = {
      TaskType::kResize,
      TaskType::kWatermark,
      TaskType::kResize,
  };

  // Trigger interrupt manually thrice, making sure callback is called once
  // each time.
  for (uint32_t t = 1; t <= 3; t++) {
    TriggerInterrupts(kType[t - 1]);

    // Check if the callback was called once.
    WaitAndReset();
    EXPECT_EQ(t, GetCallbackSize());
    EXPECT_FALSE(frame_status_error_);
    EXPECT_EQ(kNumberOfBuffers - t, GetCallbackBackInputBufferIndex());
  }

  // This time adding another frame to process while its
  // waiting for an interrupt.
  status = ge2d_device_->Ge2dProcessFrame(resize_task_id, kNumberOfBuffers - 5, 0);
  EXPECT_OK(status);

  constexpr TaskType kType2[] = {
      TaskType::kWatermark,
      TaskType::kResize,
  };
  for (uint32_t t = 1; t <= 2; t++) {
    TriggerInterrupts(kType2[t - 1]);

    // Check if the callback was called once.
    WaitAndReset();
    EXPECT_EQ(t + 3, GetCallbackSize());
    EXPECT_FALSE(frame_status_error_);
    EXPECT_EQ(kNumberOfBuffers - (t + 3), GetCallbackBackInputBufferIndex());
  }

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, DropFrameTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // We process kNumberOfBuffers frames.
  for (uint32_t i = 0; i < kNumberOfBuffers; i++) {
    auto status = ge2d_device_->Ge2dProcessFrame(resize_task_id, i, 0);
    EXPECT_OK(status);
  }

  // Ensure that all of them are processed. This ensures that all o/p buffers are used.
  for (uint32_t t = 1; t <= kNumberOfBuffers; t++) {
    // Trigger the interrupt manually.
    zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
    EXPECT_OK(port_.queue(&packet));

    // Check if the callback was called.
    WaitAndReset();
    EXPECT_EQ(t, GetCallbackSize());
    EXPECT_FALSE(frame_status_error_);
    EXPECT_EQ(t - 1, GetCallbackBackInputBufferIndex());
  }

  // Adding one more frame to process.
  auto status = ge2d_device_->Ge2dProcessFrame(resize_task_id, 0, 0);
  EXPECT_OK(status);

  // Trigger the interrupt manually.
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  EXPECT_OK(port_.queue(&packet));

  // Check if the callback was called.
  WaitAndReset();
  EXPECT_EQ(kNumberOfBuffers + 1, GetCallbackSize());
  EXPECT_TRUE(frame_status_error_);

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, NonContigVmoTest) {
  zx::bti bti_handle;
  hw_accel_frame_callback_t frame_callback;
  hw_accel_res_change_callback_t res_callback;
  hw_accel_remove_task_callback_t remove_task_callback;

  zx::vmo watermark_vmo;
  buffer_collection_info_2_t input_buffer_collection;
  buffer_collection_info_2_t output_buffer_collection;
  image_format_2_t image_format_table[kImageFormatTableSize];
  water_mark_info_t watermark_info;
  ASSERT_OK(fake_bti_create(bti_handle.reset_and_get_address()));

  image_format_2_t format;
  EXPECT_OK(camera::GetImageFormat(
      format, static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12), kWidth, kHeight));
  EXPECT_OK(camera::GetImageFormat(image_format_table[0],
                                   static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12),
                                   kWidth, kHeight));
  zx_status_t status = camera::CreateContiguousBufferCollectionInfo(input_buffer_collection, format,
                                                                    bti_handle.get(), 0);
  ASSERT_OK(status);

  status = camera::CreateContiguousBufferCollectionInfo(output_buffer_collection, format,
                                                        bti_handle.get(), 0);
  ASSERT_OK(status);

  uint32_t watermark_size =
      (kWidth / 4) * (kHeight / 4) * zbitl::BytesPerPixel(ZBI_PIXEL_FORMAT_ARGB_8888);
  status = zx::vmo::create_contiguous(bti_handle, watermark_size, 0, &watermark_vmo);
  ASSERT_OK(status);
  auto task = std::make_unique<Ge2dTask>();
  EXPECT_OK(camera::GetImageFormat(
      watermark_info.wm_image_format,
      static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kR8G8B8A8), kWidth / 4, kHeight / 4));

  std::vector<water_mark_info_t> duplicated_watermark_info;
  DuplicateWatermarkInfo(watermark_info, watermark_vmo, kImageFormatTableSize,
                         &duplicated_watermark_info);

  std::vector<zx::vmo> watermark_input_contiguous_vmos;
  zx::vmo watermark_blended_contiguous_vmo;
  CreateContiguousWatermarkVmos(bti_handle, watermark_size,
                                static_cast<uint32_t>(duplicated_watermark_info.size()),
                                watermark_input_contiguous_vmos, watermark_blended_contiguous_vmo);

  status = task->InitWatermark(&input_buffer_collection, &output_buffer_collection,
                               duplicated_watermark_info.data(), image_format_table,
                               kImageFormatTableSize, 0, watermark_input_contiguous_vmos,
                               watermark_blended_contiguous_vmo, &frame_callback, &res_callback,
                               &remove_task_callback, bti_handle, fake_canvas());
  // Expecting Task setup to be returning an error when watermark vmo is not
  // contig.
  EXPECT_NE(ZX_OK, status);

  // Cleanup
  EXPECT_OK(camera::DestroyContiguousBufferCollection(input_buffer_collection));
  EXPECT_OK(camera::DestroyContiguousBufferCollection(output_buffer_collection));
}

TEST_F(TaskTest, InvalidBufferCollectionTest) {
  zx::bti bti_handle;
  hw_accel_frame_callback_t frame_callback;
  hw_accel_res_change_callback_t res_callback;
  hw_accel_remove_task_callback_t remove_task_callback;

  zx::vmo watermark_vmo;
  image_format_2_t image_format_table[kImageFormatTableSize];
  water_mark_info_t watermark_info;
  ASSERT_OK(fake_bti_create(bti_handle.reset_and_get_address()));

  uint32_t watermark_size =
      (kWidth / 4) * (kHeight / 4) * zbitl::BytesPerPixel(ZBI_PIXEL_FORMAT_ARGB_8888);
  zx_status_t status = zx::vmo::create_contiguous(bti_handle, watermark_size, 0, &watermark_vmo);
  ASSERT_OK(status);
  auto task = std::make_unique<Ge2dTask>();
  image_format_2_t format;
  EXPECT_OK(camera::GetImageFormat(
      format, static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12), kWidth, kHeight));
  EXPECT_OK(camera::GetImageFormat(image_format_table[0],
                                   static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12),
                                   kWidth, kHeight));
  EXPECT_OK(camera::GetImageFormat(
      watermark_info.wm_image_format,
      static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kR8G8B8A8), kWidth / 4, kHeight / 4));

  std::vector<water_mark_info_t> duplicated_watermark_info;
  DuplicateWatermarkInfo(watermark_info, watermark_vmo, kImageFormatTableSize,
                         &duplicated_watermark_info);

  std::vector<zx::vmo> watermark_input_contiguous_vmos;
  zx::vmo watermark_blended_contiguous_vmo;
  CreateContiguousWatermarkVmos(bti_handle, watermark_size,
                                static_cast<uint32_t>(duplicated_watermark_info.size()),
                                watermark_input_contiguous_vmos, watermark_blended_contiguous_vmo);

  status = task->InitWatermark(
      nullptr, nullptr, duplicated_watermark_info.data(), image_format_table, kImageFormatTableSize,
      0, watermark_input_contiguous_vmos, watermark_blended_contiguous_vmo, &frame_callback,
      &res_callback, &remove_task_callback, bti_handle, fake_canvas());
  EXPECT_NE(ZX_OK, status);
}

TEST_F(TaskTest, ReuseWatermarkContiguousVmoTest) {
  SetUpBufferCollections(kNumberOfBuffers);
  auto watermark_task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = watermark_task->InitWatermark(
      &input_buffer_collection_, &output_buffer_collection_, duplicated_watermark_info_.data(),
      output_image_format_table_, kImageFormatTableSize, 0, watermark_input_contiguous_vmos_,
      watermark_blended_contiguous_vmo_, &frame_callback_, &res_callback_, &remove_task_callback_,
      bti_handle_, fake_canvas());
  EXPECT_OK(status);

  EXPECT_EQ(fsl::GetKoid(watermark_blended_contiguous_vmo_.get()),
            fsl::GetKoid(watermark_task->watermark_blended_vmo().get()));
}

TEST_F(TaskTest, CreateWatermarkContiguousVmoTest) {
  SetUpBufferCollections(kNumberOfBuffers);

  // Change the blended watermark VMO to an invalid size (1 byte). The watermark task will
  // need to create its own contiguous VMO to use instead.
  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create_contiguous(bti_handle_, 1, 0, &vmo));
  watermark_blended_contiguous_vmo_.reset(vmo.get());
  auto original_watermark_koid = fsl::GetKoid(watermark_blended_contiguous_vmo_.get());

  auto watermark_task = std::make_unique<Ge2dTask>();
  zx_status_t status;
  status = watermark_task->InitWatermark(
      &input_buffer_collection_, &output_buffer_collection_, duplicated_watermark_info_.data(),
      output_image_format_table_, kImageFormatTableSize, 0, watermark_input_contiguous_vmos_,
      watermark_blended_contiguous_vmo_, &frame_callback_, &res_callback_, &remove_task_callback_,
      bti_handle_, fake_canvas());
  EXPECT_OK(status);

  // The InitWatermark task should detect that the original watermark_blended_contiguous_vmo_ is too
  // small and fallback creating a new VMO with the right size. This means that the InitWatermark
  // task uses a different VMO koid than the original watermark VMO.
  EXPECT_NE(original_watermark_koid, fsl::GetKoid(watermark_task->watermark_blended_vmo().get()));

  // Additionally, the InitWatermark task will update watermark_blended_contiguous_vmo_ to point to
  // the newly created fallback VMO, so their koids should now match. Subsequent InitWatermark tasks
  // will not need to create fallback VMOs.
  EXPECT_EQ(fsl::GetKoid(watermark_blended_contiguous_vmo_.get()),
            fsl::GetKoid(watermark_task->watermark_blended_vmo().get()));
}

TEST_F(TaskTest, InvalidDimensionsAndCropsRejectedTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  uint32_t task_id = 0;
  // Null resize_info, input_image_format, or format-table pointers.
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskResize(
                &input_buffer_collection_, &output_buffer_collection_, nullptr,
                &output_image_format_table_[0], output_image_format_table_, kImageFormatTableSize,
                0, &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskResize(&input_buffer_collection_, &output_buffer_collection_,
                                             &resize_info_, nullptr, output_image_format_table_,
                                             kImageFormatTableSize, 0, &frame_callback_,
                                             &res_callback_, &remove_task_callback_, &task_id));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskResize(&input_buffer_collection_, &output_buffer_collection_,
                                             &resize_info_, &output_image_format_table_[0], nullptr,
                                             kImageFormatTableSize, 0, &frame_callback_,
                                             &res_callback_, &remove_task_callback_, &task_id));
  EXPECT_EQ(
      ZX_ERR_INVALID_ARGS,
      ge2d_device_->Ge2dInitTaskWaterMark(
          &input_buffer_collection_, &output_buffer_collection_, duplicated_watermark_info_.data(),
          duplicated_watermark_info_.size(), nullptr, kImageFormatTableSize, 0, &frame_callback_,
          &res_callback_, &remove_task_callback_, &task_id));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
                &input_buffer_collection_, duplicated_watermark_info_.data(),
                duplicated_watermark_info_.size(), nullptr, kImageFormatTableSize, 0,
                &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));

  // Zero-width, zero-height, out-of-frame, and overflowing crop rectangles.
  const rect_t bad_crops[] = {
      {.x = 0, .y = 0, .width = 0, .height = 50},
      {.x = 0, .y = 0, .width = 50, .height = 0},
      {.x = kWidth, .y = 0, .width = 10, .height = 10},
      {.x = 0, .y = kHeight, .width = 10, .height = 10},
      {.x = std::numeric_limits<uint32_t>::max(), .y = 0, .width = 2, .height = 10},
  };
  for (const auto& bad_crop : bad_crops) {
    resize_info_t bad_info = resize_info_;
    bad_info.crop = bad_crop;
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dInitTaskResize(
                  &input_buffer_collection_, &output_buffer_collection_, &bad_info,
                  &output_image_format_table_[0], output_image_format_table_, kImageFormatTableSize,
                  0, &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));
  }

  // Zero, oversized (> kMaxDimension), mismatched display/coded height, and invalid stride formats.
  image_format_2_t zero_width_fmt = output_image_format_table_[0];
  zero_width_fmt.coded_width = 0;
  zero_width_fmt.display_width = 0;
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskResize(
                &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                &zero_width_fmt, output_image_format_table_, kImageFormatTableSize, 0,
                &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));

  image_format_2_t oversized_fmt = output_image_format_table_[0];
  oversized_fmt.coded_width = kMaxDimension + 1;
  oversized_fmt.display_width = kMaxDimension + 1;
  oversized_fmt.bytes_per_row = kMaxDimension + 129;
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskResize(
                &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                &oversized_fmt, output_image_format_table_, kImageFormatTableSize, 0,
                &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));

  // Height in 8185..8191 (e.g., 8190) rounds up to 8192 (0x2000) in aml-canvas and overflows
  // its 13-bit dmc_cav_height bitfield.
  image_format_2_t oversized_height_fmt = output_image_format_table_[0];
  oversized_height_fmt.coded_height = 8190;
  oversized_height_fmt.display_height = 8190;
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskResize(
                &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                &oversized_height_fmt, output_image_format_table_, kImageFormatTableSize, 0,
                &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));

  // Unpopulated/zeroed format table slot 3 must be rejected on dynamic resolution switch.
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, ge2d_device_->Ge2dSetOutputResolution(resize_task_id, 3));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dSetInputAndOutputResolution(watermark_task_id, 3));

  // Valid pixel format (kNv12 / kR8G8B8A8) slots with invalid dimensions, mismatched display/coded
  // height, undersized stride, unaligned stride, or stride exceeding canvas limits must be rejected
  // both as the initial slot (exercising AllocInputCanvasIds/AllocOutputCanvasIds) and on dynamic
  // resolution switches (exercising valid_input_formats_/valid_output_formats_).
  image_format_2_t bad_format_table[kImageFormatTableSize];
  for (auto& slot : bad_format_table) {
    slot = output_image_format_table_[0];
  }
  bad_format_table[1].coded_width = 0;
  bad_format_table[1].display_width = 0;
  bad_format_table[2].coded_width = kMaxDimension + 1;
  bad_format_table[2].display_width = kMaxDimension + 1;
  bad_format_table[2].bytes_per_row = kMaxDimension + 129;
  bad_format_table[3].bytes_per_row = kWidth - 8;  // Undersized for kNv12 (still 8-byte aligned).
  bad_format_table[4].bytes_per_row = kWidth + 4;  // Not 8-byte aligned for aml-canvas.
  bad_format_table[5].bytes_per_row = kMaxCanvasStride + 8;  // Exceeds 12-bit dmc_cav_width.
  bad_format_table[6].display_height = 2;                    // display_height < coded_height.
  ASSERT_OK(camera::GetImageFormat(
      bad_format_table[7], static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kR8G8B8A8),
      kWidth, kHeight));
  bad_format_table[7].bytes_per_row = kWidth * 4 - 8;  // Undersized for kR8G8B8A8.

  for (uint32_t bad_idx = 1; bad_idx < kImageFormatTableSize; bad_idx++) {
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dInitTaskResize(
                  &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                  &output_image_format_table_[0], bad_format_table, kImageFormatTableSize, bad_idx,
                  &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
                  &input_buffer_collection_, duplicated_watermark_info_.data(),
                  duplicated_watermark_info_.size(), bad_format_table, kImageFormatTableSize,
                  bad_idx, &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));
  }

  uint32_t custom_resize_id = 0;
  ASSERT_OK(ge2d_device_->Ge2dInitTaskResize(
      &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
      &output_image_format_table_[0], bad_format_table, kImageFormatTableSize, 0, &frame_callback_,
      &res_callback_, &remove_task_callback_, &custom_resize_id));
  uint32_t custom_inplace_wm_id = 0;
  ASSERT_OK(ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
      &input_buffer_collection_, duplicated_watermark_info_.data(),
      duplicated_watermark_info_.size(), bad_format_table, kImageFormatTableSize, 0,
      &frame_callback_, &res_callback_, &remove_task_callback_, &custom_inplace_wm_id));
  for (uint32_t bad_idx = 1; bad_idx < kImageFormatTableSize; bad_idx++) {
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dSetOutputResolution(custom_resize_id, bad_idx));
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dSetInputAndOutputResolution(custom_inplace_wm_id, bad_idx));
  }

  // Non-initial format slot with valid dimensions/stride whose required bytes exceed the
  // buffer collection VMOs (and a slot with height 8190 > kMaxCanvasHeight) must be rejected
  // both on initial init and on dynamic resolution switches.
  image_format_2_t vmo_and_height_table[kImageFormatTableSize];
  for (auto& slot : vmo_and_height_table) {
    slot = output_image_format_table_[0];
  }
  ASSERT_OK(camera::GetImageFormat(
      vmo_and_height_table[1], static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12),
      kWidth * 2, kHeight));  // Valid format, but requires ~2x the buffer collection VMO size.
  vmo_and_height_table[2].coded_height = 8190;
  vmo_and_height_table[2].display_height = 8190;
  for (uint32_t bad_idx : {1u, 2u}) {
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dInitTaskResize(
                  &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
                  &output_image_format_table_[0], vmo_and_height_table, kImageFormatTableSize,
                  bad_idx, &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
                  &input_buffer_collection_, duplicated_watermark_info_.data(),
                  duplicated_watermark_info_.size(), vmo_and_height_table, kImageFormatTableSize,
                  bad_idx, &frame_callback_, &res_callback_, &remove_task_callback_, &task_id));
  }
  uint32_t vmo_check_resize_id = 0;
  ASSERT_OK(ge2d_device_->Ge2dInitTaskResize(
      &input_buffer_collection_, &output_buffer_collection_, &resize_info_,
      &output_image_format_table_[0], vmo_and_height_table, kImageFormatTableSize, 0,
      &frame_callback_, &res_callback_, &remove_task_callback_, &vmo_check_resize_id));
  uint32_t vmo_check_wm_id = 0;
  ASSERT_OK(ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
      &input_buffer_collection_, duplicated_watermark_info_.data(),
      duplicated_watermark_info_.size(), vmo_and_height_table, kImageFormatTableSize, 0,
      &frame_callback_, &res_callback_, &remove_task_callback_, &vmo_check_wm_id));
  for (uint32_t bad_idx : {1u, 2u}) {
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dSetOutputResolution(vmo_check_resize_id, bad_idx));
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dSetInputAndOutputResolution(vmo_check_wm_id, bad_idx));
  }

  // Invalid watermark parameters for both Ge2dInitTaskWaterMark and Ge2dInitTaskInPlaceWaterMark.
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, ge2d_device_->Ge2dInitTaskWaterMark(
                                     &input_buffer_collection_, &output_buffer_collection_, nullptr,
                                     duplicated_watermark_info_.size(), output_image_format_table_,
                                     kImageFormatTableSize, 0, &frame_callback_, &res_callback_,
                                     &remove_task_callback_, &task_id));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
                &input_buffer_collection_, nullptr, duplicated_watermark_info_.size(),
                output_image_format_table_, kImageFormatTableSize, 0, &frame_callback_,
                &res_callback_, &remove_task_callback_, &task_id));

  auto expect_bad_wm_rejected = [&](const std::vector<water_mark_info_t>& wm) {
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dInitTaskWaterMark(
                  &input_buffer_collection_, &output_buffer_collection_, wm.data(), wm.size(),
                  output_image_format_table_, kImageFormatTableSize, 0, &frame_callback_,
                  &res_callback_, &remove_task_callback_, &task_id));
    EXPECT_EQ(ZX_ERR_INVALID_ARGS,
              ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
                  &input_buffer_collection_, wm.data(), wm.size(), output_image_format_table_,
                  kImageFormatTableSize, 0, &frame_callback_, &res_callback_,
                  &remove_task_callback_, &task_id));
  };

  // Zero height and height > kMaxCanvasHeight (rounds to 0x2000 in aml-canvas).
  auto bad_wm = duplicated_watermark_info_;
  bad_wm[0].wm_image_format.coded_height = 0;
  bad_wm[0].wm_image_format.display_height = 0;
  expect_bad_wm_rejected(bad_wm);

  bad_wm = duplicated_watermark_info_;
  bad_wm[0].loc_y = 0;
  bad_wm[0].wm_image_format.coded_height = kMaxCanvasHeight + 1;
  bad_wm[0].wm_image_format.display_height = kMaxCanvasHeight + 1;
  expect_bad_wm_rejected(bad_wm);

  // Mismatched display_height < coded_height.
  bad_wm = duplicated_watermark_info_;
  bad_wm[0].wm_image_format.display_height = 2;
  expect_bad_wm_rejected(bad_wm);

  // Undersized stride (< coded_width * 4).
  bad_wm = duplicated_watermark_info_;
  bad_wm[0].wm_image_format.bytes_per_row = 32;
  expect_bad_wm_rejected(bad_wm);

  // Stride near UINT32_MAX (> 0xFFFFFFE0) would panic in fbl::round_up if unchecked.
  bad_wm = duplicated_watermark_info_;
  bad_wm[0].wm_image_format.bytes_per_row = std::numeric_limits<uint32_t>::max();
  expect_bad_wm_rejected(bad_wm);

  bad_wm = duplicated_watermark_info_;
  bad_wm[0].wm_image_format.bytes_per_row = 0xFFFFFFE1;
  expect_bad_wm_rejected(bad_wm);

  // Stride that exceeds aml-canvas 12-bit dmc_cav_width after 32-byte alignment.
  bad_wm = duplicated_watermark_info_;
  bad_wm[0].wm_image_format.bytes_per_row = kMaxCanvasStride;
  expect_bad_wm_rejected(bad_wm);

  // Odd display_width == kMaxDimension (0x1FFF) increments to 0x2000 (> kMaxDimension) and
  // exceeds canvas stride limits even when loc_x == 0.
  bad_wm = duplicated_watermark_info_;
  bad_wm[0].loc_x = 0;
  bad_wm[0].loc_y = 0;
  bad_wm[0].wm_image_format.coded_width = kMaxDimension;
  bad_wm[0].wm_image_format.display_width = kMaxDimension;
  bad_wm[0].wm_image_format.bytes_per_row = kMaxDimension * 4;
  expect_bad_wm_rejected(bad_wm);

  // Watermark placed outside frame bounds (both exceeding kMaxDimension and exceeding frame width).
  bad_wm = duplicated_watermark_info_;
  bad_wm[0].loc_x = kMaxDimension;
  expect_bad_wm_rejected(bad_wm);

  bad_wm = duplicated_watermark_info_;
  bad_wm[0].loc_x = kWidth - 10;
  expect_bad_wm_rejected(bad_wm);

  // Odd watermark width rounded up to even must still fit inside frame width
  // (e.g., width 73 -> 74 at loc_x = kWidth - 73 exceeds kWidth by 1, while kWidth - 74 fits).
  bad_wm = duplicated_watermark_info_;
  bad_wm[0].loc_x = kWidth - 73;
  bad_wm[0].loc_y = 0;
  bad_wm[0].wm_image_format.coded_width = 73;
  bad_wm[0].wm_image_format.display_width = 73;
  bad_wm[0].wm_image_format.coded_height = 42;
  bad_wm[0].wm_image_format.display_height = 42;
  bad_wm[0].wm_image_format.bytes_per_row = 73 * 4;
  expect_bad_wm_rejected(bad_wm);

  bad_wm[0].loc_x = kWidth - 74;
  EXPECT_OK(ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
      &input_buffer_collection_, bad_wm.data(), bad_wm.size(), output_image_format_table_,
      kImageFormatTableSize, 0, &frame_callback_, &res_callback_, &remove_task_callback_,
      &task_id));

  // Non-initial slot whose watermark falls outside that slot's frame bounds must be rejected on
  // dynamic resolution switch, and must skip mapping/copying the unreachable watermark VMO.
  auto oob_slot1_wm = duplicated_watermark_info_;
  oob_slot1_wm[1].loc_x = kWidth / 2 - 10;  // Slot 1 is kWidth/2 wide; loc_x + kWidth/4 > kWidth/2.
  oob_slot1_wm[1].watermark_vmo = ZX_HANDLE_INVALID;
  uint32_t oob_slot1_task_id = 0;
  ASSERT_OK(ge2d_device_->Ge2dInitTaskInPlaceWaterMark(
      &input_buffer_collection_, oob_slot1_wm.data(), oob_slot1_wm.size(),
      output_image_format_table_, kImageFormatTableSize, 0, &frame_callback_, &res_callback_,
      &remove_task_callback_, &oob_slot1_task_id));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            ge2d_device_->Ge2dSetInputAndOutputResolution(oob_slot1_task_id, 1));

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, SetCropRectValidationTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  // Attempt to overwrite the initial valid crop ({100, 100, 50, 50}) with invalid crops.
  ge2d_device_->Ge2dSetCropRect(resize_task_id, nullptr);
  const rect_t invalid_crops[] = {
      {.x = 0, .y = 0, .width = 0, .height = 50},
      {.x = 0, .y = 0, .width = 50, .height = 0},
      {.x = kWidth, .y = 0, .width = 10, .height = 10},
      {.x = std::numeric_limits<uint32_t>::max(), .y = 0, .width = 10, .height = 10},
  };
  for (const auto& bad : invalid_crops) {
    ge2d_device_->Ge2dSetCropRect(resize_task_id, &bad);
  }
  // Setting crop on a watermark task should also be ignored.
  const rect_t valid_crop = {.x = 10, .y = 20, .width = 30, .height = 40};
  ge2d_device_->Ge2dSetCropRect(watermark_task_id, &valid_crop);

  ASSERT_OK(ge2d_device_->Ge2dProcessFrame(resize_task_id, 0, 0));
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  ASSERT_OK(port_.queue(&packet));
  WaitAndReset();
  EXPECT_EQ(1u, GetCallbackSize());

  // Hardware registers must reflect the preserved initial crop [100..149] x [100..149].
  auto src1_x = Src1XStartEnd::Get().FromValue(
      static_cast<uint32_t>(GetMockReg<Src1XStartEnd>(fake_regs).Read()));
  auto src1_y = Src1YStartEnd::Get().FromValue(
      static_cast<uint32_t>(GetMockReg<Src1YStartEnd>(fake_regs).Read()));
  EXPECT_EQ(100u, src1_x.start());
  EXPECT_EQ(149u, src1_x.end());
  EXPECT_EQ(100u, src1_y.start());
  EXPECT_EQ(149u, src1_y.end());

  // Now apply a valid crop update and verify it takes effect.
  ge2d_device_->Ge2dSetCropRect(resize_task_id, &valid_crop);
  ASSERT_OK(ge2d_device_->Ge2dProcessFrame(resize_task_id, 1, 0));
  ASSERT_OK(port_.queue(&packet));
  WaitAndReset();
  EXPECT_EQ(2u, GetCallbackSize());

  src1_x = Src1XStartEnd::Get().FromValue(
      static_cast<uint32_t>(GetMockReg<Src1XStartEnd>(fake_regs).Read()));
  src1_y = Src1YStartEnd::Get().FromValue(
      static_cast<uint32_t>(GetMockReg<Src1YStartEnd>(fake_regs).Read()));
  EXPECT_EQ(10u, src1_x.start());
  EXPECT_EQ(39u, src1_x.end());
  EXPECT_EQ(20u, src1_y.start());
  EXPECT_EQ(59u, src1_y.end());

  ASSERT_OK(ge2d_device_->StopThread());
}

TEST_F(TaskTest, ExtremeScaleRatioTest) {
  mock_mmio::Region fake_regs(sizeof(uint32_t), kNumberOfMmios);

  // Populate slot 3 with a valid 2x2 NV12 output format so 1080x768 -> 2x2 exercises >= 256x
  // downscaling (both float-to-uint32 saturation and 29-bit phase_step clamping).
  ASSERT_OK(camera::GetImageFormat(output_image_format_table_[3],
                                   static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12), 2,
                                   2));

  uint32_t resize_task_id;
  uint32_t watermark_task_id;
  ASSERT_OK(SetupForFrameProcessing(fake_regs, resize_task_id, watermark_task_id));

  const rect_t full_crop = {.x = 0, .y = 0, .width = kWidth, .height = kHeight};
  ge2d_device_->Ge2dSetCropRect(resize_task_id, &full_crop);
  output_image_format_index_ = 3;
  ASSERT_OK(ge2d_device_->Ge2dSetOutputResolution(resize_task_id, 3));
  WaitAndReset();

  ASSERT_OK(ge2d_device_->Ge2dProcessFrame(resize_task_id, 0, 0));
  zx_port_packet packet = {kPortKeyDebugFakeInterrupt, ZX_PKT_TYPE_USER, ZX_OK, {}};
  ASSERT_OK(port_.queue(&packet));
  WaitAndReset();
  EXPECT_EQ(1u, GetCallbackSize());
  EXPECT_FALSE(frame_status_error_);

  EXPECT_EQ(0x1fffffffu,
            HscStartPhaseStep::Get()
                .FromValue(static_cast<uint32_t>(GetMockReg<HscStartPhaseStep>(fake_regs).Read()))
                .phase_step());
  EXPECT_EQ(0x1fffffffu,
            VscStartPhaseStep::Get()
                .FromValue(static_cast<uint32_t>(GetMockReg<VscStartPhaseStep>(fake_regs).Read()))
                .phase_step());

  // 1x1 -> 1080x768 upscale exercises 13-bit hsc_dividing_length clamping (kMaxDimension).
  const rect_t tiny_crop = {.x = 0, .y = 0, .width = 1, .height = 1};
  ge2d_device_->Ge2dSetCropRect(resize_task_id, &tiny_crop);
  output_image_format_index_ = 0;
  ASSERT_OK(ge2d_device_->Ge2dSetOutputResolution(resize_task_id, 0));
  WaitAndReset();

  ASSERT_OK(ge2d_device_->Ge2dProcessFrame(resize_task_id, 1, 0));
  ASSERT_OK(port_.queue(&packet));
  WaitAndReset();
  EXPECT_EQ(2u, GetCallbackSize());
  EXPECT_FALSE(frame_status_error_);

  EXPECT_EQ(kMaxDimension,
            ScMiscCtrl::Get()
                .FromValue(static_cast<uint32_t>(GetMockReg<ScMiscCtrl>(fake_regs).Read()))
                .hsc_dividing_length());

  ASSERT_OK(ge2d_device_->StopThread());
}

}  // namespace
}  // namespace ge2d
