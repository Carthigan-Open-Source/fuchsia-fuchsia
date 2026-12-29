// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_BUFFERS_UTIL_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_BUFFERS_UTIL_H_

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>

#include <cstdint>
#include <optional>

#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/buffers/buffer_collection.h"

namespace flatland {

fuchsia_sysmem2::BufferUsage get_none_usage();

struct SysmemTokens {
  // Token for setting client side constraints.
  fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> local_token;

  // Token for setting server side constraints.
  fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> dup_token;

  static SysmemTokens Create(fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator) {
    auto [local_token_client, local_token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    fidl::Arena arena;
    fidl::OneWayStatus result = sysmem_allocator->AllocateSharedCollection(
        fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
            .token_request(std::move(local_token_server))
            .Build());
    FX_DCHECK(result.ok());

    auto [dup_token_client, dup_token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    result =
        fidl::WireCall(local_token_client)
            ->Duplicate(fuchsia_sysmem2::wire::BufferCollectionTokenDuplicateRequest::Builder(arena)
                            .rights_attenuation_mask(ZX_RIGHT_SAME_RIGHTS)
                            .token_request(std::move(dup_token_server))
                            .Build());
    FX_DCHECK(result.ok());

    auto sync_result = fidl::WireCall(local_token_client)->Sync();
    FX_DCHECK(sync_result.ok());

    return {
        .local_token = std::move(local_token_client),
        .dup_token = std::move(dup_token_client),
    };
  }
};

// TODO(https://fxbug.dev/42132796): The default memory constraints set by Sysmem only allows using
// CPU domain for buffers with CPU usage, while Mali driver asks for only
// RAM and Inaccessible domains for buffer allocation, which caused failure in
// sysmem allocation. So here we add RAM domain support to clients in order
// to get buffer allocated correctly.
const std::pair<fuchsia_sysmem2::BufferUsage, fuchsia_sysmem2::BufferMemoryConstraints>
GetUsageAndMemoryConstraintsForCpuWriteOften();

// Sets the client constraints on a sysmem buffer collection, including the number of images,
// the dimensionality (width, height) of those images, the usage and memory constraints. This
// is a blocking function that will wait until the constraints have been fully set.
void SetClientConstraintsAndWaitForAllocated(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token, uint32_t image_count = 1,
    uint32_t width = 64, uint32_t height = 32,
    fuchsia_sysmem2::BufferUsage usage = get_none_usage(),
    const std::vector<fuchsia_images2::PixelFormatModifier>& additional_format_modifiers = {},
    std::optional<fuchsia_sysmem2::BufferMemoryConstraints> memory_constraints = std::nullopt);

// Asynchronous variant of `SetClientConstraintsAndWaitForAllocated()`. Sets the same client
// constraints and returns a promise that completes with `ok()` once sysmem has allocated the
// buffers, or with `error()` if allocation fails. The wait is serviced by `dispatcher`, so the
// caller keeps running `dispatcher` instead of blocking its thread. Use this variant when
// allocation depends on another participant of the collection that is also serviced by
// `dispatcher` (for example, one that still has to release a token there), since blocking that
// thread would deadlock.
//
// Must be called on the `dispatcher` thread, and the returned promise must be run and destroyed on
// that thread. Destroying the promise before it completes closes the collection channel without
// `Release()`, which fails the sysmem collection.
fpromise::promise<> SetClientConstraintsAndWaitForAllocatedAsync(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token, async_dispatcher_t* dispatcher,
    uint32_t image_count = 1, uint32_t width = 64, uint32_t height = 32,
    fuchsia_sysmem2::BufferUsage usage = get_none_usage(),
    const std::vector<fuchsia_images2::PixelFormatModifier>& additional_format_modifiers = {},
    std::optional<fuchsia_sysmem2::BufferMemoryConstraints> memory_constraints = std::nullopt);

// Sets the constraints on a client buffer collection pointer and returns that pointer back to
// the caller, *without* waiting for the constraint setting to finish. It is up to the caller
// to wait until constraints are set.
fidl::SyncClient<fuchsia_sysmem2::BufferCollection> CreateBufferCollectionSyncPtrAndSetConstraints(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token, uint32_t image_count = 1,
    uint32_t width = 64, uint32_t height = 32,
    fuchsia_sysmem2::BufferUsage usage = get_none_usage(),
    fuchsia_images2::PixelFormat pixel_format = fuchsia_images2::PixelFormat::kB8G8R8A8,
    std::optional<fuchsia_sysmem2::BufferMemoryConstraints> memory_constraints = std::nullopt,
    std::optional<fuchsia_images2::PixelFormatModifier> pixel_format_modifier = std::nullopt);

enum class HostPointerAccessMode : uint32_t {
  kReadOnly = 0b01,
  kWriteOnly = 0b10,
  kReadWrite = 0b11,
};

// Maps a sysmem vmo's bytes into host memory that can be accessed via a callback function. The
// callback provides the caller with a raw pointer to the vmo memory as well as an int for the
// number of bytes. If an out of bounds vmo_idx is provided, the callback function will call the
// user callback with mapped_ptr equal to nullptr. Once the callback function returns, the host
// pointer is unmapped and so cannot continue to be used outside of the scope of the callback.
void MapHostPointer(const fuchsia_sysmem2::BufferCollectionInfo& collection_info, uint32_t vmo_idx,
                    HostPointerAccessMode host_pointer_access_mode,
                    std::function<void(uint8_t* mapped_ptr, uint32_t num_bytes)> callback);

// Maps a given vmo's bytes into host memory that can be accessed via a callback function. The
// callback provides the caller with a raw pointer to the vmo memory as well as an int for the
// number of bytes. Once the callback function returns, the host
// pointer is unmapped and so cannot continue to be used outside of the scope of the callback.
void MapHostPointer(const zx::vmo& vmo, HostPointerAccessMode host_pointer_access_mode,
                    std::function<void(uint8_t* mapped_ptr, uint32_t num_bytes)> callback,
                    uint64_t vmo_bytes = 0);

// Compact plain-data snapshot of the validated buffer and image format constraints from an
// allocated `fuchsia_sysmem2::BufferCollectionInfo`. Holds zero handles and precomputes row stride
// bytes per pixel once at allocation time so per-image validation performs pure in-memory
// arithmetic. Only constructible via `ExtractValidatedSysmemImageConstraints()`, which enforces
// all invariants (non-zero divisors, positive buffer sizes, and supported pixel format/modifier).
class ValidatedSysmemImageConstraints {
 public:
  uint32_t buffer_count() const { return fields_.buffer_count; }
  uint64_t size_bytes() const { return fields_.size_bytes; }
  uint64_t raw_vmo_size() const { return fields_.raw_vmo_size; }
  fuchsia_images2::PixelFormat pixel_format() const { return fields_.pixel_format; }
  fuchsia_images2::PixelFormatModifier pixel_format_modifier() const {
    return fields_.pixel_format_modifier;
  }
  uint32_t stride_bytes_per_width_pixel() const { return fields_.stride_bytes_per_width_pixel; }
  uint32_t min_width() const { return fields_.min_width; }
  uint32_t min_height() const { return fields_.min_height; }
  uint32_t max_width() const { return fields_.max_width; }
  uint32_t max_height() const { return fields_.max_height; }
  uint32_t size_alignment_width() const { return fields_.size_alignment_width; }
  uint32_t size_alignment_height() const { return fields_.size_alignment_height; }
  uint64_t max_width_times_height() const { return fields_.max_width_times_height; }
  uint32_t min_bytes_per_row() const { return fields_.min_bytes_per_row; }
  uint32_t max_bytes_per_row() const { return fields_.max_bytes_per_row; }
  uint32_t bytes_per_row_divisor() const { return fields_.bytes_per_row_divisor; }

 private:
  struct Fields {
    uint32_t buffer_count = 0;
    uint64_t size_bytes = 0;
    uint64_t raw_vmo_size = 0;
    fuchsia_images2::PixelFormat pixel_format = fuchsia_images2::PixelFormat::kInvalid;
    fuchsia_images2::PixelFormatModifier pixel_format_modifier =
        fuchsia_images2::PixelFormatModifier::kLinear;
    uint32_t stride_bytes_per_width_pixel = 0;
    uint32_t min_width = 0;
    uint32_t min_height = 0;
    uint32_t max_width = 0;
    uint32_t max_height = 0;
    uint32_t size_alignment_width = 1;
    uint32_t size_alignment_height = 1;
    uint64_t max_width_times_height = 0;
    uint32_t min_bytes_per_row = 0;
    uint32_t max_bytes_per_row = 0;
    uint32_t bytes_per_row_divisor = 1;
  };

  explicit ValidatedSysmemImageConstraints(Fields fields) : fields_(fields) {}

  friend std::optional<ValidatedSysmemImageConstraints> ExtractValidatedSysmemImageConstraints(
      const fuchsia_sysmem2::BufferCollectionInfo& sysmem_info);

  Fields fields_;
};

enum class ImageConstraintViolation : uint8_t {
  kZeroDimensions,
  kVmoIndexOutOfBounds,
  kDimensionsOutOfRange,
  kDimensionsUnaligned,
  kAreaExceedsMax,
  kRowBytesOverflow,
  kRowAlignmentOverflow,
  kRowBytesExceedsMax,
  kImageSizeExceedsBufferSize,
};

// Validates that `sysmem_info` has non-empty buffers, all required buffer/image format constraint
// fields, and a supported pixel format/modifier, and extracts a compact
// `ValidatedSysmemImageConstraints` snapshot. `sysmem_info` must come from Sysmem2, whose
// constraint sanitizer folds `ImageFormatRowBytesMinDivisor()` into `bytes_per_row_divisor`.
// Logs an `FX_LOGS(ERROR)` and returns `std::nullopt` if `sysmem_info` is invalid or its pixel
// format/modifier is unsupported.
std::optional<ValidatedSysmemImageConstraints> ExtractValidatedSysmemImageConstraints(
    const fuchsia_sysmem2::BufferCollectionInfo& sysmem_info);

// Validates `metadata` (`vmo_index`, `width`, and `height`) against `constraints` using pure
// non-logging arithmetic (safe to call while holding locks). Returns `std::nullopt` if compatible,
// or the first violated constraint.
std::optional<ImageConstraintViolation> ValidateImageMetadataAgainstConstraints(
    const allocation::ImageMetadata& metadata, const ValidatedSysmemImageConstraints& constraints);

// Logs an `FX_LOGS(WARNING)` message describing `violation` for `metadata` and `constraints`.
// Intended to be called outside any mutex after `ValidateImageMetadataAgainstConstraints()` fails.
void LogImageConstraintViolation(ImageConstraintViolation violation,
                                 const allocation::ImageMetadata& metadata,
                                 const ValidatedSysmemImageConstraints& constraints);

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_BUFFERS_UTIL_H_
