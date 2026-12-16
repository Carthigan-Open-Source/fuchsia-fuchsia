// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zxdump/task.h>

#include <algorithm>
#include <cstdio>
#include <iterator>
#include <limits>
#include <memory>
#include <new>
#include <vector>

#include "buffer-impl.h"
#include "dump-file.h"

namespace zxdump {
namespace {

class AlignedBufferImpl final : public internal::BufferImpl {
 public:
  AlignedBufferImpl(std::align_val_t alignment, size_t size)
      : alignment_{alignment},
        size_{size},
        ptr_(static_cast<std::byte*>(operator new[](size_, alignment_))) {}

  ~AlignedBufferImpl() override { operator delete[](ptr_, size_, alignment_); }

  std::byte* get() const { return ptr_; }

 private:
  std::align_val_t alignment_;
  std::size_t size_;
  std::byte* ptr_;
};

}  // namespace

fit::result<Error, Buffer<>> Process::ReadMemoryImpl(uint64_t vaddr, size_t size,
                                                     ReadMemorySize size_mode, size_t alignment) {
  if (size == 0) {
    return fit::ok(Buffer<>{});
  }

  auto read_dump_memory = [this, vaddr, size, size_mode]() -> fit::result<Error, Buffer<>> {
    auto possible = [vaddr](const auto& elt) -> bool {
      const auto& [segment_vaddr, segment] = elt;
      return segment_vaddr <= vaddr && vaddr - segment_vaddr >= segment.memsz;
    };

    auto found = std::ranges::partition_point(memory_, possible);
    if (found == memory_.end() || vaddr < found->first ||
        vaddr - found->first >= found->second.memsz) {
      return fit::error(Error{.op_ = "no such memory", .status_ = ZX_ERR_NO_MEMORY});
    }

    const auto& [segment_vaddr, segment] = *found;
    const uint64_t start_offset = vaddr - segment_vaddr;

    // Fast path: when starting bytes are present in the dump, try to satisfy
    // the read directly from a contiguous file region (coalescing adjacent
    // file-contiguous segments).
    if (dump_ && segment.filesz > start_offset) {
      internal::FileRange where = {
          .offset = segment.offset,
          .size = segment.filesz,
      };
      where %= start_offset;

      // Coalesce subsequent segments that are contiguous in both address and
      // file offset.
      auto next = std::next(found);
      while (next != memory_.end() && next->second.filesz > 0 && next->first >= vaddr &&
             next->first - vaddr == where.size &&
             next->second.offset == where.offset + where.size) {
        where.size += next->second.filesz;
        ++next;
      }

      if (where.size >= size || size_mode == ReadMemorySize::kLess) {
        if (size_mode != ReadMemorySize::kMore) {
          where.size = std::min<uint64_t>(where.size, size);
        }
        auto result = dump_->ReadMemory(where);
        if (result.is_error()) {
          return result.take_error();
        }
        Buffer<> buffer = *std::move(result);
        if (buffer->size_bytes() < where.size) {
          return internal::TruncatedDump();
        }
        if (size_mode == ReadMemorySize::kExact && buffer->size_bytes() > size) {
          buffer.data_ = buffer.data_.subspan(0, size);
        }
        return fit::ok(std::move(buffer));
      }
    } else if (size_mode == ReadMemorySize::kLess) {
      // Starting address is mapped but elided from the dump.
      return fit::ok(Buffer<>{});
    }

    // Slow path for kExact / kMore when the requested range is not covered by
    // a single contiguous file region: verify the entire range [vaddr, vaddr +
    // size) is mapped, return an empty buffer if any portion is elided, or
    // gather across multiple non-file-contiguous PT_LOAD segments.
    if (size > std::numeric_limits<uint64_t>::max() - vaddr) {
      return fit::error(Error{.op_ = "no such memory", .status_ = ZX_ERR_NO_MEMORY});
    }

    bool any_elided = !dump_;
    uint64_t cur = vaddr;
    size_t rem = size;
    std::vector<internal::FileRange> ranges;
    for (auto it = found; rem > 0; ++it) {
      if (it == memory_.end() || it->first > cur) {
        return fit::error(Error{.op_ = "no such memory", .status_ = ZX_ERR_NO_MEMORY});
      }
      const uint64_t seg_offset = cur - it->first;
      ZX_DEBUG_ASSERT(seg_offset < it->second.memsz);
      const size_t seg_mapped =
          static_cast<size_t>(std::min<uint64_t>(rem, it->second.memsz - seg_offset));
      if (it->second.filesz <= seg_offset || it->second.filesz - seg_offset < seg_mapped) {
        any_elided = true;
      } else if (!any_elided) {
        ranges.push_back({
            .offset = it->second.offset + seg_offset,
            .size = seg_mapped,
        });
      }
      cur += seg_mapped;
      rem -= seg_mapped;
    }

    if (any_elided) {
      return fit::ok(Buffer<>{});
    }

    auto copy = std::make_unique<internal::BufferImplVector>();
    constexpr size_t kMaxInitialReserve = 65536;
    copy->reserve(std::min(size, kMaxInitialReserve));
    for (const internal::FileRange& range : ranges) {
      auto part = dump_->ReadMemory(range);
      if (part.is_error()) {
        return part.take_error();
      }
      if (part->size_bytes() < range.size) {
        return internal::TruncatedDump();
      }
      auto bytes = part->subspan(0, range.size);
      copy->insert(copy->end(), bytes.begin(), bytes.end());
    }

    Buffer<> buffer;
    buffer.data_ = std::span(*copy);
    buffer.impl_ = std::move(copy);
    return fit::ok(std::move(buffer));
  };

  auto result = live() ? ReadLiveMemory(vaddr, size, size_mode) : read_dump_memory();

  // When reading a job archive, the segment.offset has been adjusted by
  // the process dump file's position in the archive, so file offsets may
  // no longer be aligned as they were in the ELF file.  So even a request
  // at a properly-aligned vaddr might yield a file buffer that's not
  // aligned.  It's also possible that the live memory cache's pages didn't
  // actually get allocated locally as page-aligned, and the requested
  // alignment exceeds the alignment of the page buffer.  In these cases,
  // just copy to an aligned buffer.
  if (alignment > 1 && result.is_ok() && !result->empty()) {
    // Keep the Buffer<> holder and just update what it holds (if necessary).
    Buffer<>& buffer = *result;

    // Only copy the requested data even in ReadMemorySize::kMore mode.
    const size_t result_size = std::min(size, buffer->size_bytes());
    ZX_DEBUG_ASSERT(result_size > 0);

    // Check if it's not already as aligned as it needs to be.
    void* align_ptr = const_cast<std::byte*>(buffer->data());
    size_t align_space = result_size;
    if (!std::align(alignment, result_size, align_ptr, align_space)) {
      // Copy the contents into a fresh, aligned buffer.
      auto impl = std::make_unique<AlignedBufferImpl>(std::align_val_t{alignment}, result_size);
      memcpy(impl->get(), buffer->data(), result_size);
      buffer.data_ = {impl->get(), result_size};
      // Note this may free the old buffer, so it must be after the copying.
      buffer.impl_ = std::move(impl);
    }
  }

  return result;
}

}  // namespace zxdump
