// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ge2d_task.h"

#include <fidl/fuchsia.sysmem/cpp/wire.h>
#include <lib/ddk/debug.h>
#include <stdint.h>
#include <zircon/types.h>

#include <algorithm>
#include <limits>
#include <memory>

#include <fbl/algorithm.h>

namespace ge2d {

namespace {

zx_status_t ValidateFrameFormat(const image_format_2_t& format,
                                uint64_t* required_bytes_out = nullptr) {
  const bool is_nv12 =
      format.pixel_format.type == static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12);
  const bool is_rgba =
      format.pixel_format.type == static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kR8G8B8A8);
  if (!is_nv12 && !is_rgba) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  if (!Ge2dTask::IsImageFormatDimensionsValid(format) || (format.display_height % 2) != 0) {
    return ZX_ERR_INVALID_ARGS;
  }
  const uint64_t min_bytes_per_row =
      is_rgba ? static_cast<uint64_t>(format.coded_width) * 4 : format.coded_width;
  if (format.bytes_per_row < min_bytes_per_row ||
      (format.bytes_per_row % kCanvasStrideAlignment) != 0 ||
      format.bytes_per_row > kMaxCanvasStride) {
    return ZX_ERR_INVALID_ARGS;
  }

  const uint32_t page_size = zx_system_get_page_size();
  const uint64_t max_canvas_bytes =
      static_cast<uint64_t>(std::numeric_limits<uint32_t>::max()) - (page_size - 1);
  const uint64_t plane0_bytes = static_cast<uint64_t>(format.display_height) * format.bytes_per_row;
  if (plane0_bytes > max_canvas_bytes) {
    return ZX_ERR_INVALID_ARGS;
  }
  uint64_t required_bytes = plane0_bytes;
  if (is_nv12) {
    const uint64_t uv_bytes =
        static_cast<uint64_t>(format.display_height / 2) * format.bytes_per_row;
    if (uv_bytes + (plane0_bytes % page_size) > max_canvas_bytes ||
        plane0_bytes + uv_bytes > std::numeric_limits<uint32_t>::max()) {
      return ZX_ERR_INVALID_ARGS;
    }
    required_bytes = plane0_bytes + uv_bytes;
  }
  if (required_bytes_out != nullptr) {
    *required_bytes_out = required_bytes;
  }
  return ZX_OK;
}

}  // namespace

bool Ge2dTask::IsImageFormatDimensionsValid(const image_format_2_t& format) {
  return format.coded_width > 0 && format.coded_width <= kMaxDimension && format.coded_height > 0 &&
         format.coded_height <= kMaxCanvasHeight && format.display_width > 0 &&
         format.display_width == format.coded_width && format.display_height > 0 &&
         format.display_height == format.coded_height && format.bytes_per_row > 0;
}

bool Ge2dTask::IsCropRectValid(const rect_t& crop, const image_format_2_t& input_format) {
  return crop.width > 0 && crop.height > 0 &&
         static_cast<uint64_t>(crop.x) + crop.width <= input_format.coded_width &&
         static_cast<uint64_t>(crop.y) + crop.height <= input_format.coded_height;
}

ScopedCanvasId::ScopedCanvasId(ScopedCanvasId&& other) {
  canvas_ = other.canvas_;
  id_ = other.id_;
  other.canvas_ = std::nullopt;
}
ScopedCanvasId& ScopedCanvasId::operator=(ScopedCanvasId&& other) {
  Reset();
  canvas_ = other.canvas_;
  id_ = other.id_;
  other.canvas_ = std::nullopt;
  return *this;
}

void ScopedCanvasId::Reset() {
  if (canvas_.has_value()) {
    fidl::WireResult result = fidl::WireCall(canvas_.value())->Free(id_);
    if (!result.ok()) {
      zxlogf(WARNING, "Failed to call Canvas Free: %s", result.error().FormatDescription().c_str());
    } else if (result->is_error()) {
      zxlogf(WARNING, "Canvas Free failed: %s", zx_status_get_string(result->error_value()));
    }
  }
  canvas_ = std::nullopt;
  id_ = 0;
}

zx_status_t CanvasConfig(fidl::UnownedClientEnd<fuchsia_hardware_amlogiccanvas::Device> canvas,
                         zx_handle_t vmo, uint32_t offset,
                         fuchsia_hardware_amlogiccanvas::wire::CanvasInfo info,
                         ScopedCanvasId* canvas_id_out) {
  zx_handle_t vmo_dup;
  zx_status_t status = zx_handle_duplicate(vmo, ZX_RIGHT_SAME_RIGHTS, &vmo_dup);
  if (status != ZX_OK) {
    return status;
  }

  fidl::WireResult result = fidl::WireCall(canvas)->Config(zx::vmo(vmo_dup), offset, info);
  if (!result.ok()) {
    zxlogf(WARNING, "Failed to call Canvas Config: %s", result.error().FormatDescription().c_str());
    return result.error().status();
  }

  if (result->is_error()) {
    zxlogf(WARNING, "Canvas Config failed: %s", zx_status_get_string(result->error_value()));
    return result->error_value();
  }

  *canvas_id_out = ScopedCanvasId(canvas, result->value()->canvas_idx);
  return ZX_OK;
}

zx_status_t Ge2dTask::AllocCanvasId(const image_format_2_t* image_format, zx_handle_t vmo_in,
                                    image_canvas_id_t& canvas_ids,
                                    fuchsia_hardware_amlogiccanvas::CanvasFlags alloc_flag) {
  fuchsia_hardware_amlogiccanvas::wire::CanvasInfo info;
  info.height = image_format->display_height;
  info.stride_bytes = image_format->bytes_per_row;
  info.blkmode = fuchsia_hardware_amlogiccanvas::CanvasBlockMode::kLinear;
  // 64-bit big-endian to little-endian conversion.
  constexpr fuchsia_hardware_amlogiccanvas::CanvasEndianness kEndianness =
      fuchsia_hardware_amlogiccanvas::CanvasEndianness::kSwap8BitPairs |
      fuchsia_hardware_amlogiccanvas::CanvasEndianness::kSwap16BitPairs |
      fuchsia_hardware_amlogiccanvas::CanvasEndianness::kSwap32BitPairs;
  info.endianness = fuchsia_hardware_amlogiccanvas::CanvasEndianness(kEndianness);
  info.flags = alloc_flag;
  zx_status_t status;

  status = CanvasConfig(canvas_.value(), vmo_in, 0,  // offset of plane 0 is at 0.
                        info, &canvas_ids.canvas_idx[kYComponent]);
  if (status != ZX_OK) {
    return status;
  }

  if (image_format->pixel_format.type !=
      static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kNv12)) {
    canvas_ids.canvas_idx[kUVComponent] = ScopedCanvasId();
    return ZX_OK;
  }

  info.height /= 2;  // For NV12, second plane height is 1/2 first.
  status = CanvasConfig(canvas_.value(), vmo_in,
                        image_format->display_height * image_format->bytes_per_row, info,
                        &canvas_ids.canvas_idx[kUVComponent]);
  if (status != ZX_OK) {
    return ZX_ERR_NO_RESOURCES;
  }
  return ZX_OK;
}

zx_status_t Ge2dTask::AllocInputCanvasIds(const buffer_collection_info_2_t* input_buffer_collection,
                                          const image_format_2_t* input_image_format,
                                          bool enable_write) {
  if (zx_status_t status = ValidateFrameFormat(*input_image_format); status != ZX_OK) {
    return status;
  }
  num_input_canvas_ids_ = 0;

  auto input_image_canvas_ids =
      std::make_unique<input_image_canvas_id_t[]>(input_buffer_collection->buffer_count);
  for (uint32_t i = 0; i < input_buffer_collection->buffer_count; i++) {
    fuchsia_hardware_amlogiccanvas::CanvasFlags flags =
        fuchsia_hardware_amlogiccanvas::CanvasFlags::kRead;
    if (enable_write)
      flags |= fuchsia_hardware_amlogiccanvas::CanvasFlags::kWrite;
    zx_status_t status = AllocCanvasId(input_image_format, input_buffer_collection->buffers[i].vmo,
                                       input_image_canvas_ids[i].canvas_ids, flags);
    if (status != ZX_OK) {
      return status;
    }
    // Canvas id allocation was successful. Dup the vmo handle and save it along with
    // the canvas ids. We need the vmo handle when we change the input resolution.
    zx_handle_t vmo_dup;
    status = zx_handle_duplicate(input_buffer_collection->buffers[i].vmo, ZX_RIGHT_SAME_RIGHTS,
                                 &vmo_dup);
    if (status != ZX_OK) {
      return status;
    }
    input_image_canvas_ids[i].vmo = zx::vmo(vmo_dup);
  }
  num_input_canvas_ids_ = input_buffer_collection->buffer_count;
  input_image_canvas_ids_ = std::move(input_image_canvas_ids);
  return ZX_OK;
}

// Allocation of output buffer canvas ids is a bit more involved. We need to
// allocate the canvas ids and then insert them in a hashmap, where we can look
// up by the vmo (handle) the underlying buffer.
zx_status_t Ge2dTask::AllocOutputCanvasIds(
    const buffer_collection_info_2_t* output_buffer_collection,
    const image_format_2_t* output_image_format) {
  if (zx_status_t status = ValidateFrameFormat(*output_image_format); status != ZX_OK) {
    return status;
  }
  // Create a map from <vmo handle> -> <canvas id pair> for every output
  // buffer. We do this by allocating each output buffer, allocating a
  // canvas id pair for it, adding that to the hashmap and then freeing
  // the buffers when done.
  typedef struct buf_canvasids {
    fzl::VmoPool::Buffer output_buffer;
    image_canvas_id_t canvas_ids;
  } buf_canvas_ids_t;

  auto buf_canvas_ids =
      std::make_unique<buf_canvas_ids_t[]>(output_buffer_collection->buffer_count);
  for (uint32_t i = 0; i < output_buffer_collection->buffer_count; i++) {
    buf_canvas_ids[i].output_buffer = *WriteLockOutputBuffer();
    zx_handle_t vmo_handle = buf_canvas_ids[i].output_buffer.vmo_handle();
    zx_status_t status =
        AllocCanvasId(output_image_format, vmo_handle, buf_canvas_ids[i].canvas_ids,
                      fuchsia_hardware_amlogiccanvas::CanvasFlags::kRead |
                          fuchsia_hardware_amlogiccanvas::CanvasFlags::kWrite);
    if (status != ZX_OK) {
      for (uint32_t j = 0; j < i; j++) {
        ReleaseOutputBuffer(std::move(buf_canvas_ids[j].output_buffer));
      }
      return status;
    }
  }
  for (uint32_t i = 0; i < output_buffer_collection->buffer_count; i++) {
    buffer_map_[buf_canvas_ids[i].output_buffer.vmo_handle()] =
        std::move(buf_canvas_ids[i].canvas_ids);
    ReleaseOutputBuffer(std::move(buf_canvas_ids[i].output_buffer));
  }
  return ZX_OK;
}

zx_status_t Ge2dTask::AllocCanvasIds(const buffer_collection_info_2_t* input_buffer_collection,
                                     const buffer_collection_info_2_t* output_buffer_collection,
                                     const image_format_2_t* input_image_format,
                                     const image_format_2_t* output_image_format) {
  zx_status_t status = AllocInputCanvasIds(input_buffer_collection, input_image_format,
                                           /*enable_write=*/!output_buffer_collection);
  if (status != ZX_OK) {
    return status;
  }
  if (output_buffer_collection) {
    status = AllocOutputCanvasIds(output_buffer_collection, output_image_format);
  }
  return status;
}

void Ge2dTask::FreeCanvasIds() {
  for (uint32_t j = 0; j < num_input_canvas_ids_; j++) {
    input_image_canvas_ids_[j].canvas_ids.canvas_idx[kYComponent] = ScopedCanvasId();
    input_image_canvas_ids_[j].canvas_ids.canvas_idx[kUVComponent] = ScopedCanvasId();
    input_image_canvas_ids_[j].vmo.reset();
  }
  num_input_canvas_ids_ = 0;
  for (auto it = buffer_map_.begin(); it != buffer_map_.end(); ++it) {
    it->second.canvas_idx[kYComponent] = ScopedCanvasId();
    it->second.canvas_idx[kUVComponent] = ScopedCanvasId();
  }
  for (auto& watermark : wm_) {
    watermark.input_canvas_id.canvas_idx[0] = ScopedCanvasId();
  }
  wm_blended_canvas_id_.canvas_idx[0] = ScopedCanvasId();
}

void Ge2dTask::Ge2dChangeOutputRes(uint32_t new_output_buffer_index) {
  set_output_format_index(new_output_buffer_index);
  // Re-allocate the Output canvas IDs.
  image_format_2_t format = output_format();
  for (auto& it : buffer_map_) {
    image_canvas_id_t canvas_ids;
    zx_status_t status = AllocCanvasId(&format, it.first, canvas_ids,
                                       fuchsia_hardware_amlogiccanvas::CanvasFlags::kRead |
                                           fuchsia_hardware_amlogiccanvas::CanvasFlags::kWrite);
    ZX_ASSERT(status == ZX_OK);
    it.second = std::move(canvas_ids);
  }
}

void Ge2dTask::AllocateWatermarkCanvasIds() {
  for (auto& wm : wm_) {
    wm.input_canvas_id = image_canvas_id{};
  }
  if (input_format_index() < wm_.size()) {
    auto& wm = wm_[input_format_index()];
    image_canvas_id_t canvas_ids;
    zx_status_t status = AllocCanvasId(&wm.image_format, wm.watermark_input_vmo.get(), canvas_ids,
                                       fuchsia_hardware_amlogiccanvas::CanvasFlags::kRead);
    ZX_ASSERT(status == ZX_OK);
    wm.input_canvas_id = std::move(canvas_ids);

    status = AllocCanvasId(&wm.image_format, watermark_blended_vmo_.get(), canvas_ids,
                           fuchsia_hardware_amlogiccanvas::CanvasFlags::kRead |
                               fuchsia_hardware_amlogiccanvas::CanvasFlags::kWrite);
    ZX_ASSERT(status == ZX_OK);
    wm_blended_canvas_id_ = std::move(canvas_ids);
  }
}

void Ge2dTask::Ge2dChangeInputRes(uint32_t new_input_buffer_index) {
  set_input_format_index(new_input_buffer_index);
  // Re-allocate the Input canvas IDs.
  image_format_2_t format = input_format();
  for (uint32_t j = 0; j < num_input_canvas_ids_; j++) {
    image_canvas_id_t canvas_ids;
    zx_status_t status = AllocCanvasId(&format, input_image_canvas_ids_[j].vmo.get(), canvas_ids,
                                       fuchsia_hardware_amlogiccanvas::CanvasFlags::kRead |
                                           fuchsia_hardware_amlogiccanvas::CanvasFlags::kWrite);
    ZX_ASSERT(status == ZX_OK);
    input_image_canvas_ids_[j].canvas_ids = std::move(canvas_ids);
  }
  AllocateWatermarkCanvasIds();
}

zx_status_t Ge2dTask::Init(const buffer_collection_info_2_t* input_buffer_collection,
                           const buffer_collection_info_2_t* output_buffer_collection,
                           const image_format_2_t* input_image_format_table_list,
                           size_t input_image_format_table_count, uint32_t input_image_format_index,
                           const image_format_2_t* output_image_format_table_list,
                           size_t output_image_format_table_count,
                           uint32_t output_image_format_index,
                           const hw_accel_frame_callback_t* frame_callback,
                           const hw_accel_res_change_callback_t* res_callback,
                           const hw_accel_remove_task_callback_t* remove_task_callback,
                           const zx::bti& bti) {
  if ((input_image_format_table_list == nullptr) || (output_image_format_table_list == nullptr) ||
      (output_image_format_table_count < 1) ||
      (output_image_format_index >= output_image_format_table_count) ||
      (input_image_format_table_count < 1) ||
      (input_image_format_index >= input_image_format_table_count) || (frame_callback == nullptr) ||
      (res_callback == nullptr) || remove_task_callback == nullptr) {
    return ZX_ERR_INVALID_ARGS;
  }

  zx_status_t status;
  if (output_buffer_collection) {
    status = InitBuffers(input_buffer_collection, output_buffer_collection, "GE2D",
                         input_image_format_table_list, input_image_format_table_count,
                         input_image_format_index, output_image_format_table_list,
                         output_image_format_table_count, output_image_format_index, bti,
                         frame_callback, res_callback, remove_task_callback);
  } else {
    status = InitInputBuffers(input_buffer_collection, input_image_format_table_list,
                              input_image_format_table_count, input_image_format_index, bti,
                              frame_callback, res_callback, remove_task_callback);
  }
  if (status != ZX_OK) {
    zxlogf(ERROR, "InitBuffers Failed");
    return status;
  }

  status = AllocCanvasIds(input_buffer_collection, output_buffer_collection,
                          &input_image_format_table_list[input_image_format_index],
                          &output_image_format_table_list[output_image_format_index]);
  if (status != ZX_OK) {
    return status;
  }

  uint64_t min_input_vmo_size =
      num_input_canvas_ids_ == 0 ? 0 : std::numeric_limits<uint64_t>::max();
  for (uint32_t i = 0; i < num_input_canvas_ids_; i++) {
    uint64_t vmo_size = 0;
    status = input_image_canvas_ids_[i].vmo.get_size(&vmo_size);
    if (status != ZX_OK) {
      return status;
    }
    min_input_vmo_size = std::min(min_input_vmo_size, vmo_size);
  }

  uint64_t min_output_vmo_size = min_input_vmo_size;
  if (output_buffer_collection != nullptr) {
    min_output_vmo_size = buffer_map_.empty() ? 0 : std::numeric_limits<uint64_t>::max();
    for (const auto& entry : buffer_map_) {
      uint64_t vmo_size = 0;
      status = zx_vmo_get_size(entry.first, &vmo_size);
      if (status != ZX_OK) {
        return status;
      }
      min_output_vmo_size = std::min(min_output_vmo_size, vmo_size);
    }
  }

  valid_input_formats_.assign(input_image_format_table_count, false);
  for (size_t i = 0; i < input_image_format_table_count; i++) {
    uint64_t required_bytes = 0;
    valid_input_formats_[i] =
        (ValidateFrameFormat(input_image_format_table_list[i], &required_bytes) == ZX_OK) &&
        required_bytes <= min_input_vmo_size;
  }
  valid_output_formats_.assign(output_image_format_table_count, false);
  for (size_t i = 0; i < output_image_format_table_count; i++) {
    uint64_t required_bytes = 0;
    valid_output_formats_[i] =
        (ValidateFrameFormat(output_image_format_table_list[i], &required_bytes) == ZX_OK) &&
        required_bytes <= min_output_vmo_size;
  }

  if (!valid_input_formats_[input_image_format_index] ||
      (output_buffer_collection != nullptr && !valid_output_formats_[output_image_format_index])) {
    return ZX_ERR_INVALID_ARGS;
  }

  return ZX_OK;
}

zx_status_t Ge2dTask::InitResize(
    const buffer_collection_info_2_t* input_buffer_collection,
    const buffer_collection_info_2_t* output_buffer_collection, const resize_info_t* info,
    const image_format_2_t* input_image_format,
    const image_format_2_t* output_image_format_table_list, size_t output_image_format_table_count,
    uint32_t output_image_format_index, const hw_accel_frame_callback_t* frame_callback,
    const hw_accel_res_change_callback_t* res_callback,
    const hw_accel_remove_task_callback_t* remove_task_callback, const zx::bti& bti,
    fidl::UnownedClientEnd<fuchsia_hardware_amlogiccanvas::Device> canvas) {
  if (info == nullptr || input_image_format == nullptr ||
      !IsImageFormatDimensionsValid(*input_image_format) ||
      !IsCropRectValid(info->crop, *input_image_format)) {
    return ZX_ERR_INVALID_ARGS;
  }
  canvas_ = canvas;

  zx_status_t status =
      Init(input_buffer_collection, output_buffer_collection, input_image_format, 1, 0,
           output_image_format_table_list, output_image_format_table_count,
           output_image_format_index, frame_callback, res_callback, remove_task_callback, bti);
  if (status != ZX_OK) {
    zxlogf(ERROR, "Init Failed");
    return status;
  }

  // Make a copy of the resize info
  res_info_ = *info;

  task_type_ = GE2D_RESIZE;

  return status;
}

zx_status_t Ge2dTask::InitializeWatermarkImages(
    const water_mark_info_t* wm_info, const image_format_2_t* image_format_table_list,
    size_t image_format_table_count, uint32_t image_format_index, const zx::bti& bti,
    std::vector<zx::vmo>& watermark_input_contiguous_vmos,
    zx::vmo& watermark_blended_contiguous_vmo,
    fidl::UnownedClientEnd<fuchsia_hardware_amlogiccanvas::Device> canvas) {
  if (wm_info == nullptr) {
    return ZX_ERR_INVALID_ARGS;
  }
  size_t max_size = 0;
  zx_status_t status;
  const uint32_t page_size = zx_system_get_page_size();
  const uint64_t max_canvas_bytes =
      static_cast<uint64_t>(std::numeric_limits<uint32_t>::max()) - (page_size - 1);

  if (image_format_table_count > watermark_input_contiguous_vmos.size()) {
    watermark_input_contiguous_vmos.resize(image_format_table_count);
  }

  for (size_t i = 0; i < image_format_table_count; i++) {
    wm_.push_back({});
    auto& wm = wm_.back();
    if (wm_info[i].wm_image_format.pixel_format.type !=
        static_cast<uint32_t>(fuchsia_sysmem::PixelFormatType::kR8G8B8A8)) {
      zxlogf(ERROR, "Image format type not supported");
      return ZX_ERR_NOT_SUPPORTED;
    }
    constexpr uint32_t kCanvasMinAlignment = 32;
    constexpr uint32_t kMaxWatermarkInputStride =
        fbl::round_down(kMaxCanvasStride, kCanvasMinAlignment);
    static_assert(kMaxWatermarkInputStride <=
                  std::numeric_limits<uint32_t>::max() - (kCanvasMinAlignment - 1));
    if (!IsImageFormatDimensionsValid(wm_info[i].wm_image_format) ||
        static_cast<uint64_t>(wm_info[i].wm_image_format.coded_width) * 4 >
            wm_info[i].wm_image_format.bytes_per_row ||
        wm_info[i].wm_image_format.bytes_per_row > kMaxWatermarkInputStride) {
      return ZX_ERR_INVALID_ARGS;
    }

    // Make copy of watermark info, pin watermark vmo.
    wm.loc_x = wm_info[i].loc_x;
    wm.loc_y = wm_info[i].loc_y;
    wm.image_format = wm_info[i].wm_image_format;
    wm.image_format.bytes_per_row =
        fbl::round_up(wm.image_format.bytes_per_row, kCanvasMinAlignment);

    uint64_t input_vmo_size = static_cast<uint64_t>(wm.image_format.display_height) *
                              wm_info[i].wm_image_format.bytes_per_row;
    uint64_t output_vmo_size =
        static_cast<uint64_t>(wm.image_format.display_height) * wm.image_format.bytes_per_row;
    if (input_vmo_size > max_canvas_bytes || output_vmo_size > max_canvas_bytes) {
      return ZX_ERR_INVALID_ARGS;
    }
    uint64_t rounded_input_vmo_size = fbl::round_up(input_vmo_size, page_size);

    // Round the width up to be a multiple of 2, or otherwise the final RGBA to NV12
    // blit hangs.
    if ((wm.image_format.display_width % 2) != 0) {
      wm.image_format.display_width++;
      wm.image_format.coded_width++;
    }
    if (wm.image_format.coded_width > kMaxDimension ||
        static_cast<uint64_t>(wm.image_format.coded_width) * 4 > wm.image_format.bytes_per_row ||
        static_cast<uint64_t>(wm.loc_x) + wm.image_format.coded_width - 1 > kMaxDimension ||
        static_cast<uint64_t>(wm.loc_y) + wm.image_format.coded_height - 1 > kMaxDimension) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (!IsInputFormatValid(static_cast<uint32_t>(i))) {
      continue;
    }
    const image_format_2_t& frame_format = image_format_table_list[i];
    const bool fits_in_frame =
        static_cast<uint64_t>(wm.loc_x) + wm.image_format.coded_width <= frame_format.coded_width &&
        static_cast<uint64_t>(wm.loc_y) + wm.image_format.coded_height <= frame_format.coded_height;
    if (!fits_in_frame) {
      if (i == image_format_index) {
        return ZX_ERR_INVALID_ARGS;
      }
      valid_input_formats_[i] = false;
      if (i < valid_output_formats_.size()) {
        valid_output_formats_[i] = false;
      }
      continue;
    }
    max_size = std::max(output_vmo_size, max_size);

    // The watermark vmo may not necessarily be contig. Attempt to reuse a contiguous VMO passed
    // into this method. If one isn't available or isn't the right size, allocate a new contig vmo.
    // Then, copy the contents of the watermark image into it and use that.
    status = InitContiguousWatermarkVmo(watermark_input_contiguous_vmos[i], output_vmo_size,
                                        "input", bti, wm.watermark_input_vmo);
    if (status != ZX_OK) {
      return status;
    }

    // Copy the watermark image over.
    fzl::VmoMapper mapped_watermark_input_vmo;
    status = mapped_watermark_input_vmo.Map(*zx::unowned_vmo(wm_info[i].watermark_vmo), 0,
                                            rounded_input_vmo_size, ZX_VM_PERM_READ);
    if (status != ZX_OK) {
      zxlogf(ERROR, "Unable to get map for watermark input VMO");
      return status;
    }
    fzl::VmoMapper mapped_contig_vmo;
    status =
        mapped_contig_vmo.Map(wm.watermark_input_vmo, 0, 0, ZX_VM_PERM_READ | ZX_VM_PERM_WRITE);
    if (status != ZX_OK) {
      zxlogf(ERROR, "Unable to get map contig watermark VMO");
      return status;
    }

    // Expand out to ensure bytes_per_row is a multiple of 32, as that's what the canvas requires.
    for (uint32_t y = 0; y < wm.image_format.display_height; ++y) {
      auto output_row = static_cast<uint8_t*>(mapped_contig_vmo.start()) +
                        static_cast<size_t>(wm.image_format.bytes_per_row) * y;
      memcpy(output_row,
             static_cast<uint8_t*>(mapped_watermark_input_vmo.start()) +
                 static_cast<size_t>(wm_info[i].wm_image_format.bytes_per_row) * y,
             wm_info[i].wm_image_format.bytes_per_row);
      // Implement global alpha on the CPU.
      if (wm_info[i].global_alpha != 1.0f) {
        for (uint32_t x = 0; x < wm.image_format.coded_width; ++x) {
          uint8_t* alpha = &output_row[4 * x + 3];
          *alpha = static_cast<uint8_t>(static_cast<float>(*alpha) * wm_info[i].global_alpha);
        }
      }
    }
    zx_cache_flush(mapped_contig_vmo.start(), output_vmo_size, ZX_CACHE_FLUSH_DATA);
  }

  // Allocate a vmo to hold the blended watermark id, then allocate a canvas id for the same.
  status = InitContiguousWatermarkVmo(watermark_blended_contiguous_vmo, max_size, "blended", bti,
                                      watermark_blended_vmo_);
  if (status != ZX_OK) {
    return status;
  }

  watermark_blended_vmo_.op_range(ZX_VMO_OP_CACHE_CLEAN, 0, max_size, nullptr, 0);
  AllocateWatermarkCanvasIds();
  return ZX_OK;
}

// static
zx_status_t Ge2dTask::InitContiguousWatermarkVmo(zx::vmo& contiguous_watermark_vmo, size_t size,
                                                 const std::string& vmo_name, const zx::bti& bti,
                                                 zx::vmo& result) {
  // Check that the passed-in contiguous watermark VMO exists and is the expected size. If it is,
  // use it.
  zx_status_t status = ZX_OK;
  if (contiguous_watermark_vmo.is_valid()) {
    uint64_t contiguous_watermark_vmo_size;
    contiguous_watermark_vmo.get_size(&contiguous_watermark_vmo_size);
    if (contiguous_watermark_vmo_size >= size) {
      status = contiguous_watermark_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &result);
      if (status == ZX_OK) {
        zxlogf(DEBUG, "Reusing contiguous %s watermark VMO", vmo_name.c_str());
        return ZX_OK;
      }
    }
  }

  // Fallback: the passed-in VMO was either invalid or not large enough, so create a new contiguous
  // memory VMO for the result.
  zxlogf(WARNING, "Fallback: creating contiguous %s watermark VMO", vmo_name.c_str());
  status = zx::vmo::create_contiguous(bti, size, 0, &result);
  if (status != ZX_OK) {
    return status;
  }

  // After creating the fallback contiguous memory VMO, update the passed-in VMO to point to it
  // so that it can be reused the next time watermarks are initialized.
  status = result.duplicate(ZX_RIGHT_SAME_RIGHTS, &contiguous_watermark_vmo);
  if (status != ZX_OK) {
    zxlogf(WARNING, "Unable to duplicate newly created contiguous %s watermark VMO for reuse",
           vmo_name.c_str());
  }

  return ZX_OK;
}

zx_status_t Ge2dTask::InitWatermark(
    const buffer_collection_info_2_t* input_buffer_collection,
    const buffer_collection_info_2_t* output_buffer_collection, const water_mark_info_t* wm_info,
    const image_format_2_t* image_format_table_list, size_t image_format_table_count,
    uint32_t image_format_index, std::vector<zx::vmo>& watermark_input_contiguous_vmos,
    zx::vmo& watermark_blended_contiguous_vmo, const hw_accel_frame_callback_t* frame_callback,
    const hw_accel_res_change_callback_t* res_callback,
    const hw_accel_remove_task_callback_t* remove_task_callback, const zx::bti& bti,
    fidl::UnownedClientEnd<fuchsia_hardware_amlogiccanvas::Device> canvas) {
  canvas_ = canvas;

  zx_status_t status = Init(input_buffer_collection, output_buffer_collection,
                            image_format_table_list, image_format_table_count, image_format_index,
                            image_format_table_list, image_format_table_count, image_format_index,
                            frame_callback, res_callback, remove_task_callback, bti);
  if (status != ZX_OK) {
    zxlogf(ERROR, "Init Failed");
    return status;
  }
  task_type_ = GE2D_WATERMARK;

  return InitializeWatermarkImages(wm_info, image_format_table_list, image_format_table_count,
                                   image_format_index, bti, watermark_input_contiguous_vmos,
                                   watermark_blended_contiguous_vmo, canvas);
}

zx_status_t Ge2dTask::InitInPlaceWatermark(
    const buffer_collection_info_2_t* buffer_collection, const water_mark_info_t* wm_info,
    const image_format_2_t* image_format_table_list, size_t image_format_table_count,
    uint32_t image_format_index, std::vector<zx::vmo>& watermark_input_contiguous_vmos,
    zx::vmo& watermark_blended_contiguous_vmo, const hw_accel_frame_callback_t* frame_callback,
    const hw_accel_res_change_callback_t* res_callback,
    const hw_accel_remove_task_callback_t* remove_task_callback, const zx::bti& bti,
    fidl::UnownedClientEnd<fuchsia_hardware_amlogiccanvas::Device> canvas) {
  canvas_ = canvas;

  zx_status_t status =
      Init(buffer_collection, nullptr, image_format_table_list, image_format_table_count,
           image_format_index, image_format_table_list, image_format_table_count,
           image_format_index, frame_callback, res_callback, remove_task_callback, bti);
  if (status != ZX_OK) {
    zxlogf(ERROR, "Init Failed");
    return status;
  }
  task_type_ = GE2D_IN_PLACE_WATERMARK;

  return InitializeWatermarkImages(wm_info, image_format_table_list, image_format_table_count,
                                   image_format_index, bti, watermark_input_contiguous_vmos,
                                   watermark_blended_contiguous_vmo, canvas);
}

}  // namespace ge2d
