// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "src/firmware/lib/fastboot/sparse_format.h"

#include <zircon/rights.h>

#include <algorithm>
#include <cstring>

#include "src/storage/lib/sparse/c/sparse.h"
#include "third_party/android/platform/system/core/libsparse/sparse_format.h"
// The above header includes the
// third_party/android/platform/system/core/libsparse/sparse_defs.h which defines a `error()`
// macro. It confuses the compiler when we try to create a zx::result with zx::error(). Thus,
// we need to undefine the macro.
#ifdef error
#undef error
#endif

namespace fastboot {

namespace {

bool VmoWrite(void* dst_handle, uint64_t dst_offset, SparseIoBufferHandle src_handle,
              uint64_t src_offset, size_t size) {
  const auto& src_buffer = *reinterpret_cast<fzl::OwnedVmoMapper*>(src_handle);
  if (size > src_buffer.size() || src_offset > src_buffer.size() - size) {
    return false;
  }
  if (size == 0) {
    return true;
  }
  if (src_buffer.start() == nullptr) {
    return false;
  }
  const uint8_t* src = reinterpret_cast<const uint8_t*>(src_buffer.start());
  const auto& dst_buffer = *reinterpret_cast<zx::vmo*>(dst_handle);
  return dst_buffer.write(src + src_offset, dst_offset, size) == ZX_OK;
}

bool IsValidFillBuffer(const fzl::OwnedVmoMapper& fill_buffer) {
  return fill_buffer.size() % sizeof(uint32_t) == 0 &&
         (fill_buffer.size() == 0 || fill_buffer.start() != nullptr);
}

SparseIoBufferOps MappedVmoOps() {
  struct OwnedVmoMapperOps {
    static size_t Size(SparseIoBufferHandle handle) {
      const auto& buffer = *reinterpret_cast<fzl::OwnedVmoMapper*>(handle);
      return buffer.size();
    }

    static bool Read(SparseIoBufferHandle handle, uint64_t offset, uint8_t* dst, size_t size) {
      const auto& buffer = *reinterpret_cast<fzl::OwnedVmoMapper*>(handle);
      if (size > buffer.size() || offset > buffer.size() - size) {
        return false;
      }
      if (size == 0) {
        return true;
      }
      if (buffer.start() == nullptr) {
        return false;
      }
      const uint8_t* src = reinterpret_cast<const uint8_t*>(buffer.start());
      std::memcpy(dst, src + offset, size);
      return true;
    }

    static bool Fill(SparseIoBufferHandle handle, uint32_t payload) {
      const auto& fill_buffer = *reinterpret_cast<fzl::OwnedVmoMapper*>(handle);
      if (!IsValidFillBuffer(fill_buffer)) {
        return false;
      }
      const size_t fill_amount = fill_buffer.size() / sizeof payload;
      uint32_t* dst = reinterpret_cast<uint32_t*>(fill_buffer.start());
      std::fill(dst, dst + fill_amount, payload);
      return true;
    }
  };

  return {
      .size = &OwnedVmoMapperOps::Size,
      .read = &OwnedVmoMapperOps::Read,
      .fill = &OwnedVmoMapperOps::Fill,
  };
}

struct PartitionIoUnsparseContext {
  fidl::WireSyncClient<fuchsia_paver::PartitionIo>& partition_io;
  std::string_view partition;
  zx_status_t last_error = ZX_OK;
};

bool PartitionIoWrite(void* ctx, uint64_t partition_offset, SparseIoBufferHandle src,
                      uint64_t src_offset, size_t size) {
  auto& context = *reinterpret_cast<PartitionIoUnsparseContext*>(ctx);
  const auto& src_buffer = *reinterpret_cast<fzl::OwnedVmoMapper*>(src);
  if (size > src_buffer.size() || src_offset > src_buffer.size() - size) {
    context.last_error = ZX_ERR_OUT_OF_RANGE;
    return false;
  }
  if (size == 0) {
    return true;
  }

  zx::vmo payload_vmo;
  if (zx_status_t status =
          src_buffer.vmo().duplicate(ZX_RIGHTS_BASIC | ZX_RIGHT_READ, &payload_vmo);
      status != ZX_OK) {
    context.last_error = status;
    return false;
  }

  auto response = context.partition_io->WritePartition(
      fidl::StringView::FromExternal(context.partition), partition_offset, std::move(payload_vmo),
      src_offset, size, fuchsia_paver::wire::TrailingBehavior::kRetain);
  if (!response.ok()) {
    context.last_error = response.status();
    return false;
  }
  if (response->is_error()) {
    context.last_error = response->error_value();
    return false;
  }
  return true;
}

}  // namespace

std::optional<uint64_t> GetUnsparsedSize(const void* buffer, uint64_t size) {
  if (size < sizeof(sparse_header_t)) {
    return std::nullopt;
  }
  const sparse_header_t* header = reinterpret_cast<const sparse_header_t*>(buffer);
  if (header->magic != SPARSE_HEADER_MAGIC) {
    return std::nullopt;
  }
  return uint64_t{header->blk_sz} * uint64_t{header->total_blks};
}

std::optional<uint64_t> GetUnsparsedSize(const fzl::OwnedVmoMapper& buffer) {
  return GetUnsparsedSize(buffer.start(), buffer.size());
}

bool IsSparseFormat(const fzl::OwnedVmoMapper& buffer) {
  return GetUnsparsedSize(buffer).has_value();
}

zx::result<> Unsparse(fzl::OwnedVmoMapper& src, zx::vmo& dst, fzl::OwnedVmoMapper& fill_buffer,
                      UnsparseErrorLogger logger) {
  if (!IsValidFillBuffer(fill_buffer)) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (!logger) {
    logger = &sparse_nop_logger;
  }
  SparseIoInterface io = {
      .ctx = &dst,
      .fill_handle = &fill_buffer,
      .handle_ops = MappedVmoOps(),
      .write = &VmoWrite,
  };

  if (!sparse_unpack_image(&io, logger, &src)) {
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }
  return zx::ok();
}

zx::result<> Unsparse(fzl::OwnedVmoMapper& src,
                      fidl::WireSyncClient<fuchsia_paver::PartitionIo>& partition_io,
                      std::string_view partition, fzl::OwnedVmoMapper& fill_buffer,
                      UnsparseErrorLogger logger) {
  if (!partition_io.is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }
  if (!IsValidFillBuffer(fill_buffer)) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (!logger) {
    logger = &sparse_nop_logger;
  }
  PartitionIoUnsparseContext ctx{
      .partition_io = partition_io,
      .partition = partition,
  };
  SparseIoInterface io = {
      .ctx = &ctx,
      .fill_handle = &fill_buffer,
      .handle_ops = MappedVmoOps(),
      .write = &PartitionIoWrite,
  };

  if (!sparse_unpack_image(&io, logger, &src)) {
    return zx::error(ctx.last_error != ZX_OK ? ctx.last_error : ZX_ERR_IO_DATA_INTEGRITY);
  }
  return zx::ok();
}

}  // namespace fastboot
