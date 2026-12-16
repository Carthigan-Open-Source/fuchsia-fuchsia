// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_FIRMWARE_LIB_FASTBOOT_SPARSE_FORMAT_H_
#define SRC_FIRMWARE_LIB_FASTBOOT_SPARSE_FORMAT_H_

#include <fidl/fuchsia.paver/cpp/wire.h>
#include <lib/fzl/owned-vmo-mapper.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>

#include <optional>
#include <string_view>

namespace fastboot {

/// Returns the unsparsed size of `buffer` if this is an Android sparse image, otherwise returns
/// std::nullopt. `buffer` must have the correct alignment.
std::optional<uint64_t> GetUnsparsedSize(const void* buffer, size_t size);

/// Returns the unsparsed size of `buffer` if this is an Android sparse image, otherwise returns
/// std::nullopt. `buffer` must have the correct alignment.
std::optional<uint64_t> GetUnsparsedSize(const fzl::OwnedVmoMapper& buffer);

/// Returns true if `buffer` is in the Android sparse format, false otherwise.
bool IsSparseFormat(const fzl::OwnedVmoMapper& buffer);

/// Type of callback used to log errors when unsparsing fails.
using UnsparseErrorLogger = int(const char*, ...);

/// Unsparses the sparse file from `src` directly into `dst`. `dst` must be large enough to
/// accommodate the unsparsed payload (see `GetUnsparsedSize`). `fill_buffer` is used to optimize
/// fill chunks and must have a size which is a multiple of 4 bytes.
zx::result<> Unsparse(fzl::OwnedVmoMapper& src, zx::vmo& dst, fzl::OwnedVmoMapper& fill_buffer,
                      UnsparseErrorLogger logger);

/// Unsparses the sparse file from `src` into `partition` via `partition_io`.
///
/// Each `RAW` and `FILL` chunk is written at its byte offset using
/// `fuchsia.paver.TrailingBehavior::RETAIN`, while `DONT_CARE` chunks are skipped so existing
/// partition data is preserved. Callers should verify that `partition` is large enough for
/// `GetUnsparsedSize(src)` when needed, and must invoke `PartitionIo::Flush` afterward to ensure
/// buffered writes are persisted. `fill_buffer` is used to optimize fill chunks and must have a
/// size which is a multiple of 4 bytes; because each `FILL` chunk issues one
/// `PartitionIo::WritePartition` FIDL call per `fill_buffer.size()` bytes, callers should size
/// `fill_buffer` generously (e.g., >= 1 MiB, up to the paver's transfer size) to avoid excessive
/// round trips on large fills. Both `src` and `fill_buffer` must be mapped starting at VMO offset 0
/// and hold `ZX_RIGHTS_BASIC | ZX_RIGHT_READ` rights; `src` must be mapped readable
/// (`ZX_VM_PERM_READ`), and `fill_buffer` must be mapped readable and writable
/// (`ZX_VM_PERM_READ | ZX_VM_PERM_WRITE`).
zx::result<> Unsparse(fzl::OwnedVmoMapper& src,
                      fidl::WireSyncClient<fuchsia_paver::PartitionIo>& partition_io,
                      std::string_view partition, fzl::OwnedVmoMapper& fill_buffer,
                      UnsparseErrorLogger logger);

}  // namespace fastboot

#endif  // SRC_FIRMWARE_LIB_FASTBOOT_SPARSE_FORMAT_H_
