// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/buffers/util.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <lib/fpromise/bridge.h>
#include <lib/image-format/image_format.h>
#include <lib/zx/vmar.h>

#include <algorithm>
#include <string_view>

#include <safemath/safe_math.h>

namespace flatland {

namespace {

// Binds `token` to a new sysmem `BufferCollection` channel and returns its client end.
fidl::ClientEnd<fuchsia_sysmem2::BufferCollection> BindSharedCollection(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(token))
          .buffer_collection_request(std::move(server_end))
          .Build());
  FX_DCHECK(result.ok());
  return std::move(client_end);
}

fuchsia_sysmem2::NodeSetNameRequest MakeClientSetNameRequest() {
  // Use a name with a priority that's > the vulkan implementation, but < what any client would use.
  fuchsia_sysmem2::NodeSetNameRequest set_name_request;
  set_name_request.priority(10u);
  set_name_request.name("FlatlandImage");
  return set_name_request;
}

fuchsia_sysmem2::BufferCollectionSetConstraintsRequest MakeClientSetConstraintsRequest(
    uint32_t image_count, uint32_t width, uint32_t height, fuchsia_sysmem2::BufferUsage usage,
    const std::vector<fuchsia_images2::PixelFormatModifier>& additional_format_modifiers,
    std::optional<fuchsia_sysmem2::BufferMemoryConstraints> memory_constraints) {
  fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
  fuchsia_sysmem2::BufferCollectionConstraints constraints;

  if (memory_constraints) {
    constraints.buffer_memory_constraints(std::move(*memory_constraints));
  }
  constraints.usage(std::move(usage));
  constraints.min_buffer_count(image_count);

  size_t image_format_constraints_count =
      1 + static_cast<uint32_t>(additional_format_modifiers.size());
  std::vector<fuchsia_sysmem2::ImageFormatConstraints> image_format_constraints;
  image_format_constraints.reserve(image_format_constraints_count);
  for (size_t i = 0; i < image_format_constraints_count; i++) {
    fuchsia_sysmem2::ImageFormatConstraints ifc;
    ifc.color_spaces(std::vector{fuchsia_images2::ColorSpace::kSrgb});
    ifc.pixel_format(fuchsia_images2::PixelFormat::kR8G8B8A8);
    ifc.pixel_format_modifier(i == 0 ? fuchsia_images2::PixelFormatModifier::kLinear
                                     : additional_format_modifiers[i - 1]);
    ifc.required_min_size(fuchsia_math::SizeU(width, height));
    ifc.required_max_size(fuchsia_math::SizeU(width, height));
    image_format_constraints.push_back(std::move(ifc));
  }
  constraints.image_format_constraints(std::move(image_format_constraints));
  set_constraints_request.constraints(std::move(constraints));
  return set_constraints_request;
}

zx_vm_option_t HostPointerAccessModeToVmoOptions(HostPointerAccessMode host_pointer_access_mode) {
  switch (host_pointer_access_mode) {
    case HostPointerAccessMode::kReadOnly:
      return ZX_VM_PERM_READ;
    case HostPointerAccessMode::kWriteOnly:
    case HostPointerAccessMode::kReadWrite:
      return ZX_VM_PERM_READ | ZX_VM_PERM_WRITE;
    default:
      ZX_ASSERT_MSG(false, "Invalid HostPointerAccessMode %u",
                    static_cast<unsigned int>(host_pointer_access_mode));
  }
}

bool HasValidAllocatedSysmemSettings(const fuchsia_sysmem2::BufferCollectionInfo& sysmem_info) {
  if (!sysmem_info.buffers().has_value() || sysmem_info.buffers()->empty()) {
    FX_LOGS(ERROR) << "Allocated buffer collection has no buffers.";
    return false;
  }
  if (!sysmem_info.settings().has_value() ||
      !sysmem_info.settings()->buffer_settings().has_value() ||
      !sysmem_info.settings()->image_format_constraints().has_value()) {
    FX_LOGS(ERROR) << "Allocated buffer collection is missing buffer or image format settings.";
    return false;
  }
  const auto& buffer_settings = *sysmem_info.settings()->buffer_settings();
  if (!buffer_settings.size_bytes().has_value() || buffer_settings.size_bytes().value() == 0 ||
      !buffer_settings.raw_vmo_size().has_value() || buffer_settings.raw_vmo_size().value() == 0) {
    FX_LOGS(ERROR) << "Allocated buffer collection has invalid buffer size settings.";
    return false;
  }
  const auto& image_constraints = *sysmem_info.settings()->image_format_constraints();
  if (!image_constraints.pixel_format().has_value() || !image_constraints.min_size().has_value() ||
      !image_constraints.max_size().has_value() ||
      !image_constraints.size_alignment().has_value() ||
      image_constraints.size_alignment()->width() == 0 ||
      image_constraints.size_alignment()->height() == 0 ||
      !image_constraints.max_width_times_height().has_value() ||
      !image_constraints.min_bytes_per_row().has_value() ||
      !image_constraints.max_bytes_per_row().has_value() ||
      !image_constraints.bytes_per_row_divisor().has_value() ||
      image_constraints.bytes_per_row_divisor().value() == 0) {
    FX_LOGS(ERROR) << "Allocated buffer collection has incomplete image format constraints.";
    return false;
  }
  return true;
}

std::string_view ImageConstraintViolationReason(ImageConstraintViolation violation) {
  switch (violation) {
    case ImageConstraintViolation::kZeroDimensions:
      return "zero dimensions";
    case ImageConstraintViolation::kVmoIndexOutOfBounds:
      return "vmo_index out of bounds";
    case ImageConstraintViolation::kDimensionsOutOfRange:
      return "dimensions outside sysmem [min_size, max_size]";
    case ImageConstraintViolation::kDimensionsUnaligned:
      return "dimensions not aligned to sysmem size_alignment";
    case ImageConstraintViolation::kAreaExceedsMax:
      return "area exceeds sysmem max_width_times_height";
    case ImageConstraintViolation::kRowBytesOverflow:
      return "row byte size overflow";
    case ImageConstraintViolation::kRowAlignmentOverflow:
      return "row alignment overflow";
    case ImageConstraintViolation::kRowBytesExceedsMax:
      return "row bytes exceed sysmem max_bytes_per_row";
    case ImageConstraintViolation::kImageSizeExceedsBufferSize:
      return "image byte size exceeds sysmem size_bytes";
  }
}

}  // namespace

fuchsia_sysmem2::BufferUsage get_none_usage() {
  fuchsia_sysmem2::BufferUsage result;
  result.none(fuchsia_sysmem2::kNoneUsage);
  return result;
}

const std::pair<fuchsia_sysmem2::BufferUsage, fuchsia_sysmem2::BufferMemoryConstraints>
GetUsageAndMemoryConstraintsForCpuWriteOften() {
  static const fuchsia_sysmem2::BufferMemoryConstraints kCpuConstraints = [] {
    fuchsia_sysmem2::BufferMemoryConstraints bmc;
    bmc.ram_domain_supported(true);
    bmc.cpu_domain_supported(true);
    return bmc;
  }();
  static const fuchsia_sysmem2::BufferUsage kCpuWriteUsage = [] {
    fuchsia_sysmem2::BufferUsage usage;
    usage.cpu(fuchsia_sysmem2::kCpuUsageWriteOften);
    return usage;
  }();
  return std::make_pair(kCpuWriteUsage, kCpuConstraints);
}

void SetClientConstraintsAndWaitForAllocated(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token, uint32_t image_count,
    uint32_t width, uint32_t height, fuchsia_sysmem2::BufferUsage usage,
    const std::vector<fuchsia_images2::PixelFormatModifier>& additional_format_modifiers,
    std::optional<fuchsia_sysmem2::BufferMemoryConstraints> memory_constraints) {
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> buffer_collection(
      BindSharedCollection(sysmem_allocator, std::move(token)));

  auto set_name_result = buffer_collection->SetName(MakeClientSetNameRequest());
  FX_DCHECK(set_name_result.is_ok());

  auto status = buffer_collection->SetConstraints(
      MakeClientSetConstraintsRequest(image_count, width, height, std::move(usage),
                                      additional_format_modifiers, std::move(memory_constraints)));
  FX_DCHECK(status.is_ok());

  // Have the client wait for allocation.
  auto wait_result = buffer_collection->WaitForAllBuffersAllocated();
  FX_DCHECK(wait_result.is_ok());

  auto release_status = buffer_collection->Release();
  FX_DCHECK(release_status.is_ok());
}

fpromise::promise<> SetClientConstraintsAndWaitForAllocatedAsync(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token, async_dispatcher_t* dispatcher,
    uint32_t image_count, uint32_t width, uint32_t height, fuchsia_sysmem2::BufferUsage usage,
    const std::vector<fuchsia_images2::PixelFormatModifier>& additional_format_modifiers,
    std::optional<fuchsia_sysmem2::BufferMemoryConstraints> memory_constraints) {
  fidl::Client<fuchsia_sysmem2::BufferCollection> buffer_collection(
      BindSharedCollection(sysmem_allocator, std::move(token)), dispatcher);

  auto set_name_result = buffer_collection->SetName(MakeClientSetNameRequest());
  FX_DCHECK(set_name_result.is_ok());

  auto status = buffer_collection->SetConstraints(
      MakeClientSetConstraintsRequest(image_count, width, height, std::move(usage),
                                      additional_format_modifiers, std::move(memory_constraints)));
  FX_DCHECK(status.is_ok());

  // `Then()` discards its callback if `buffer_collection` is destroyed first, which happens when
  // the caller drops the returned promise before allocation completes.
  fpromise::bridge<> bridge;
  buffer_collection->WaitForAllBuffersAllocated().Then(
      [completer = std::move(bridge.completer)](
          fidl::Result<fuchsia_sysmem2::BufferCollection::WaitForAllBuffersAllocated>&
              result) mutable {
        if (result.is_error()) {
          FX_LOGS(WARNING) << "WaitForAllBuffersAllocated failed: "
                           << result.error_value().FormatDescription();
          completer.complete_error();
          return;
        }
        completer.complete_ok();
      });

  // The continuation owns `buffer_collection` so the channel stays open until allocation completes.
  return bridge.consumer.promise().then(
      [buffer_collection =
           std::move(buffer_collection)](fpromise::result<>& result) mutable -> fpromise::result<> {
        if (result.is_ok()) {
          auto release_status = buffer_collection->Release();
          FX_DCHECK(release_status.is_ok());
        }
        return result;
      });
}

fidl::SyncClient<fuchsia_sysmem2::BufferCollection> CreateBufferCollectionSyncPtrAndSetConstraints(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token, uint32_t image_count,
    uint32_t width, uint32_t height, fuchsia_sysmem2::BufferUsage usage,
    fuchsia_images2::PixelFormat pixel_format,
    std::optional<fuchsia_sysmem2::BufferMemoryConstraints> memory_constraints,
    std::optional<fuchsia_images2::PixelFormatModifier> pixel_format_modifier) {
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> buffer_collection;
  {
    auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
    fidl::Arena arena;
    fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
        fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
            .token(std::move(token))
            .buffer_collection_request(std::move(server_end))
            .Build());
    FX_DCHECK(result.ok());
    buffer_collection.Bind(std::move(client_end));
  }
  // Use a name with a priority thats > the vulkan implementation, but < what any client would use.
  fuchsia_sysmem2::NodeSetNameRequest set_name_request;
  set_name_request.priority(10u);
  set_name_request.name("FlatlandClientPointer");
  auto set_name_result = buffer_collection->SetName(std::move(set_name_request));
  FX_DCHECK(set_name_result.is_ok());

  fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
  fuchsia_sysmem2::BufferCollectionConstraints constraints;
  if (memory_constraints) {
    constraints.buffer_memory_constraints(std::move(*memory_constraints));
  }

  constraints.usage(std::move(usage));
  constraints.min_buffer_count(image_count);

  fuchsia_sysmem2::ImageFormatConstraints image_constraints;

  if (pixel_format_modifier.has_value()) {
    image_constraints.pixel_format_modifier(*pixel_format_modifier);
  }

  switch (pixel_format) {
    case fuchsia_images2::PixelFormat::kB8G8R8A8:
      image_constraints.pixel_format(fuchsia_images2::PixelFormat::kB8G8R8A8);
      image_constraints.color_spaces(std::vector{fuchsia_images2::ColorSpace::kSrgb});
      break;
    case fuchsia_images2::PixelFormat::kR8G8B8A8:
      image_constraints.pixel_format(fuchsia_images2::PixelFormat::kR8G8B8A8);
      image_constraints.color_spaces(std::vector{fuchsia_images2::ColorSpace::kSrgb});
      break;
    case fuchsia_images2::PixelFormat::kI420:
      image_constraints.pixel_format(fuchsia_images2::PixelFormat::kI420);
      image_constraints.color_spaces(std::vector{fuchsia_images2::ColorSpace::kRec709});
      break;
    case fuchsia_images2::PixelFormat::kYv12:
      image_constraints.pixel_format(fuchsia_images2::PixelFormat::kYv12);
      image_constraints.color_spaces(std::vector{fuchsia_images2::ColorSpace::kRec709});
      break;
    case fuchsia_images2::PixelFormat::kNv12:
      image_constraints.pixel_format(fuchsia_images2::PixelFormat::kNv12);
      image_constraints.color_spaces(std::vector{fuchsia_images2::ColorSpace::kRec709});
      break;
    default:
      FX_NOTREACHED();
  }

  image_constraints.required_min_size(fuchsia_math::SizeU(width, height));
  image_constraints.required_max_size(fuchsia_math::SizeU(width, height));

  constraints.image_format_constraints(std::vector{std::move(image_constraints)});
  set_constraints_request.constraints(std::move(constraints));

  auto status = buffer_collection->SetConstraints(std::move(set_constraints_request));
  FX_DCHECK(status.is_ok());

  return buffer_collection;
}

void MapHostPointer(const fuchsia_sysmem2::BufferCollectionInfo& collection_info, uint32_t vmo_idx,
                    HostPointerAccessMode host_pointer_access_mode,
                    std::function<void(uint8_t*, uint32_t)> callback) {
  if (vmo_idx >= collection_info.buffers().value().size()) {
    callback(nullptr, 0);
    return;
  }

  auto vmo_bytes =
      collection_info.settings().value().buffer_settings().value().size_bytes().value();
  FX_DCHECK(vmo_bytes > 0);

  MapHostPointer(*collection_info.buffers().value()[vmo_idx].vmo(), host_pointer_access_mode,
                 callback, vmo_bytes);
}

void MapHostPointer(const zx::vmo& vmo, HostPointerAccessMode host_pointer_access_mode,
                    std::function<void(uint8_t* mapped_ptr, uint32_t num_bytes)> callback,
                    uint64_t vmo_bytes) {
  if (vmo_bytes == 0) {
    auto status = vmo.get_prop_content_size(&vmo_bytes);
    // The content size is not always set, so when it's not available,
    // use the full VMO size.
    if (status != ZX_OK || vmo_bytes == 0) {
      vmo.get_size(&vmo_bytes);
    }
    FX_DCHECK(vmo_bytes > 0);
  }

  uint8_t* vmo_host = nullptr;
  const uint32_t vmo_options = HostPointerAccessModeToVmoOptions(host_pointer_access_mode);
  auto status = zx::vmar::root_self()->map(vmo_options, /*vmar_offset*/ 0, vmo, /*vmo_offset*/ 0,
                                           vmo_bytes, reinterpret_cast<uintptr_t*>(&vmo_host));
  FX_DCHECK(status == ZX_OK);

  if (host_pointer_access_mode == HostPointerAccessMode::kReadOnly ||
      host_pointer_access_mode == HostPointerAccessMode::kReadWrite) {
    // Flush the cache before reading back from the host VMO.
    status = zx_cache_flush(vmo_host, vmo_bytes, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    FX_DCHECK(status == ZX_OK);
  }

  callback(vmo_host, static_cast<uint32_t>(vmo_bytes));

  if (host_pointer_access_mode == HostPointerAccessMode::kWriteOnly ||
      host_pointer_access_mode == HostPointerAccessMode::kReadWrite) {
    // Flush the cache after writing to the host VMO.
    status = zx_cache_flush(vmo_host, vmo_bytes, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    FX_DCHECK(status == ZX_OK);
  }

  // Unmap the pointer.
  uintptr_t address = reinterpret_cast<uintptr_t>(vmo_host);
  status = zx::vmar::root_self()->unmap(address, vmo_bytes);
  FX_DCHECK(status == ZX_OK);
}

std::optional<ValidatedSysmemImageConstraints> ExtractValidatedSysmemImageConstraints(
    const fuchsia_sysmem2::BufferCollectionInfo& sysmem_info) {
  if (!HasValidAllocatedSysmemSettings(sysmem_info)) {
    return std::nullopt;
  }
  const auto& buffer_settings = *sysmem_info.settings()->buffer_settings();
  const auto& image_constraints = *sysmem_info.settings()->image_format_constraints();
  const PixelFormatAndModifier pixel_format_and_modifier =
      PixelFormatAndModifierFromConstraints(image_constraints);
  if (!ImageFormatIsSupported(pixel_format_and_modifier)) {
    FX_LOGS(ERROR) << "Allocated buffer collection has unsupported pixel format ("
                   << static_cast<uint32_t>(pixel_format_and_modifier.pixel_format) << ", modifier="
                   << static_cast<uint64_t>(pixel_format_and_modifier.pixel_format_modifier)
                   << ").";
    return std::nullopt;
  }
  const uint32_t stride_bytes_per_width_pixel =
      ImageFormatStrideBytesPerWidthPixel(pixel_format_and_modifier);

  return ValidatedSysmemImageConstraints(ValidatedSysmemImageConstraints::Fields{
      .buffer_count = static_cast<uint32_t>(sysmem_info.buffers()->size()),
      .size_bytes = buffer_settings.size_bytes().value(),
      .raw_vmo_size = buffer_settings.raw_vmo_size().value(),
      .pixel_format = pixel_format_and_modifier.pixel_format,
      .pixel_format_modifier = pixel_format_and_modifier.pixel_format_modifier,
      .stride_bytes_per_width_pixel = stride_bytes_per_width_pixel,
      .min_width = image_constraints.min_size()->width(),
      .min_height = image_constraints.min_size()->height(),
      .max_width = image_constraints.max_size()->width(),
      .max_height = image_constraints.max_size()->height(),
      .size_alignment_width = image_constraints.size_alignment()->width(),
      .size_alignment_height = image_constraints.size_alignment()->height(),
      .max_width_times_height = image_constraints.max_width_times_height().value(),
      .min_bytes_per_row = image_constraints.min_bytes_per_row().value(),
      .max_bytes_per_row = image_constraints.max_bytes_per_row().value(),
      .bytes_per_row_divisor = image_constraints.bytes_per_row_divisor().value(),
  });
}

std::optional<ImageConstraintViolation> ValidateImageMetadataAgainstConstraints(
    const allocation::ImageMetadata& metadata, const ValidatedSysmemImageConstraints& constraints) {
  FX_DCHECK(constraints.size_alignment_width() > 0);
  FX_DCHECK(constraints.size_alignment_height() > 0);
  FX_DCHECK(constraints.bytes_per_row_divisor() > 0);
  FX_DCHECK(ImageFormatIsSupported(
      PixelFormatAndModifier{constraints.pixel_format(), constraints.pixel_format_modifier()}));

  if (metadata.width == 0 || metadata.height == 0) {
    return ImageConstraintViolation::kZeroDimensions;
  }
  if (metadata.vmo_index >= constraints.buffer_count()) {
    return ImageConstraintViolation::kVmoIndexOutOfBounds;
  }
  if (metadata.width < constraints.min_width() || metadata.width > constraints.max_width() ||
      metadata.height < constraints.min_height() || metadata.height > constraints.max_height()) {
    return ImageConstraintViolation::kDimensionsOutOfRange;
  }
  if ((metadata.width % constraints.size_alignment_width()) != 0 ||
      (metadata.height % constraints.size_alignment_height()) != 0) {
    return ImageConstraintViolation::kDimensionsUnaligned;
  }
  if (uint64_t{metadata.width} * uint64_t{metadata.height} > constraints.max_width_times_height()) {
    return ImageConstraintViolation::kAreaExceedsMax;
  }

  // Compute `bytes_per_row` directly instead of calling `ImageFormatMinimumRowBytesChecked()` to
  // avoid rebuilding a `fuchsia_sysmem2::ImageFormatConstraints` table on each call. This relies
  // on Sysmem2's constraint sanitizer having already folded `ImageFormatRowBytesMinDivisor()` into
  // `bytes_per_row_divisor`.
  uint32_t one_row_non_padding_bytes = 0;
  if (!safemath::CheckMul(constraints.stride_bytes_per_width_pixel(), metadata.width)
           .AssignIfValid(&one_row_non_padding_bytes)) {
    return ImageConstraintViolation::kRowBytesOverflow;
  }
  const uint32_t min_unaligned_row_bytes =
      std::max(one_row_non_padding_bytes, constraints.min_bytes_per_row());
  const uint32_t row_divisor = constraints.bytes_per_row_divisor();
  const uint32_t row_remainder = min_unaligned_row_bytes % row_divisor;
  uint32_t bytes_per_row = 0;
  if (!(row_remainder == 0
            ? safemath::CheckedNumeric<uint32_t>(min_unaligned_row_bytes)
            : safemath::CheckAdd(min_unaligned_row_bytes, row_divisor - row_remainder))
           .AssignIfValid(&bytes_per_row)) {
    return ImageConstraintViolation::kRowAlignmentOverflow;
  }
  if (bytes_per_row > constraints.max_bytes_per_row()) {
    return ImageConstraintViolation::kRowBytesExceedsMax;
  }

  fuchsia_images2::ImageFormat image_format;
  image_format.pixel_format() = constraints.pixel_format();
  image_format.pixel_format_modifier() = constraints.pixel_format_modifier();
  image_format.size() = fuchsia_math::SizeU(metadata.width, metadata.height);
  image_format.bytes_per_row() = bytes_per_row;
  const safemath::CheckedNumeric<uint64_t> image_size_bytes =
      ImageFormatImageSizeChecked(image_format);
  if (!image_size_bytes.IsValid() || image_size_bytes.ValueOrDie() > constraints.size_bytes()) {
    return ImageConstraintViolation::kImageSizeExceedsBufferSize;
  }

  return std::nullopt;
}

void LogImageConstraintViolation(ImageConstraintViolation violation,
                                 const allocation::ImageMetadata& metadata,
                                 const ValidatedSysmemImageConstraints& constraints) {
  FX_LOGS(WARNING) << "Image (" << metadata.width << "x" << metadata.height
                   << ", vmo_index=" << metadata.vmo_index << ") violates sysmem constraints ("
                   << ImageConstraintViolationReason(violation)
                   << "; buffer_count=" << constraints.buffer_count()
                   << ", size_bytes=" << constraints.size_bytes() << ").";
}

}  // namespace flatland
