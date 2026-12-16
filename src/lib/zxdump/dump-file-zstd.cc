// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "dump-file-zstd.h"

#include <algorithm>
#include <cstring>
#include <limits>
#include <utility>

#include "buffer-impl.h"

namespace zxdump::internal {

bool DumpFile::IsCompressed(ByteView header) { return ZSTD_isFrame(header.data(), header.size()); }

fit::result<Error, std::unique_ptr<DumpFile>> DumpFile::Decompress(FileRange where,
                                                                   ByteView header) {
  auto decompressor = std::make_unique<Zstd>(*this, where);
  header = header.subspan(0, std::min<uint64_t>(header.size(), where.size));
  auto result = decompressor->Pump(header, 0);
  if (result.is_error()) {
    return result.take_error();
  }
  return fit::ok(std::move(decompressor));
}

// This just has to return nonzero while the stream is still active or holds
// permanent buffers backing ReadPermanent views.
size_t DumpFile::Zstd::size() const {
  if (file_pos_.size > 0) {
    return file_pos_.size;
  }
  if (!buffer_.empty()) {
    return buffer_.size();
  }
  return keepalive_.empty() ? 0 : 1;
}

fit::result<Error, ByteView> DumpFile::Zstd::ReadProbe(FileRange where) {
  return Read(where, false, true);
}

fit::result<Error, ByteView> DumpFile::Zstd::ReadEphemeral(FileRange where) {
  return Read(where, false, false);
}

fit::result<Error, ByteView> DumpFile::Zstd::ReadPermanent(FileRange where) {
  return Read(where, true, false);
}

void DumpFile::Zstd::shrink_to_fit() {
  if (DumpFile* file = std::exchange(file_, nullptr)) {
    file->shrink_to_fit();
  }
  ctx_.reset();
  file_pos_.size = 0;
  buffer_.clear();
  buffer_.shrink_to_fit();
  buffer_range_ = {};
  ephemeral_.clear();
}

// Put some data through the decompressor.
fit::result<Error, DumpFile::Zstd::PumpResult> DumpFile::Zstd::Pump(ByteView compressed,
                                                                    size_t skip) {
  if (error_) {
    return fit::error(*error_);
  }
  if (!ctx_) {
    return fit::error(Error{.op_ = "ZSTD_createDCtx", .status_ = ZX_ERR_NO_MEMORY});
  }
  if (buffer_.empty()) {
    buffer_ = ByteVector(ZSTD_DStreamOutSize());
  }
  ZX_DEBUG_ASSERT(skip <= buffer_range_.size);
  ZX_DEBUG_ASSERT(skip <= buffer_.size());
  ZSTD_inBuffer in = {.src = compressed.data(), .size = compressed.size(), .pos = 0};
  ZSTD_outBuffer out = {.dst = buffer_.data(), .size = buffer_.size(), .pos = skip};
  size_t result = ZSTD_decompressStream(ctx_.get(), &out, &in);
  if (ZSTD_isError(result)) {
    error_ = Error{
        .op_ = ZSTD_getErrorName(result),
        .status_ = ZX_ERR_IO_DATA_INTEGRITY,
    };
    ctx_.reset();
    file_pos_.size = 0;
    return fit::error(*error_);
  }

  // We've advanced in the uncompressed file image past the old buffer.
  // The new buffer now represents the next chunk just decompressed.
  buffer_range_.offset += buffer_range_.size - skip;
  buffer_range_.size = out.pos;

  // We've advanced in the compressed file image only however much the
  // decompressor consumed.
  file_pos_.offset += in.pos;

  // Store the decompressor's hint about how much to read next time.
  // This is zero when the stream is complete.
  file_pos_.size = result;
  return fit::ok(PumpResult{.consumed = in.pos, .produced = out.pos - skip});
}

fit::result<Error, Buffer<>> DumpFile::Zstd::ReadMemory(FileRange where) {
  // Read into a fresh buffer, which will be saved on keepalive_.
  auto result = ReadPermanent(where);
  if (result.is_error()) {
    return result.take_error();
  }
  // Pop the buffer off keepalive_ to transfer its ownership.
  ZX_ASSERT(keepalive_.front().data() == result->data());
  Buffer<> buffer;
  auto copy = std::make_unique<BufferImplVector>(std::move(keepalive_.front()));
  keepalive_.pop_front();
  buffer.data_ = std::span<std::byte>(*copy);
  buffer.impl_ = std::move(copy);
  return fit::ok(std::move(buffer));
}

fit::result<Error, ByteView> DumpFile::Zstd::Read(FileRange where, bool permanent, bool probe) {
  if (error_) {
    return fit::error(*error_);
  }
  if (!ctx_) {
    return fit::error(Error{.op_ = "read_memory disabled", .status_ = ZX_ERR_NOT_SUPPORTED});
  }

  if (where.offset < buffer_range_.offset) {
    return fit::error(Error{
        .op_ = "random access not available",
        .status_ = ZX_ERR_IO_REFUSED,
    });
  }

  if (!permanent) {
    // Any buffers saved just for dangling ephemeral results are dead now.
    ephemeral_.clear();
  }

  ByteView buffered{buffer_.data(), buffer_range_.size};
  const size_t stream_out_size = ZSTD_DStreamOutSize();

  // For a permanent read, any existing buffer_ contents may still be referenced
  // by an earlier ReadEphemeral/ReadProbe view, so preserve it on ephemeral_
  // before mutating or stealing buffer_.
  bool save_old_buffer = permanent && !buffer_.empty();

  auto save_ephemeral_buffer = [&] {
    if (std::exchange(save_old_buffer, false)) {
      ephemeral_.push_front(std::move(buffer_));
    }
  };

  auto replace_buffer = [&](bool grow = false) {
    const uint64_t cap = permanent ? where.size : std::max<uint64_t>(where.size, stream_out_size);
    size_t new_size;
    if (cap <= stream_out_size) {
      new_size = static_cast<size_t>(cap);
    } else if (!grow) {
      new_size = static_cast<size_t>(
          std::min<uint64_t>(cap, std::max(buffer_.size(), buffered.size() + stream_out_size)));
    } else {
      const size_t doubled = buffer_.size() <= std::numeric_limits<size_t>::max() / 2
                                 ? buffer_.size() * 2
                                 : std::numeric_limits<size_t>::max();
      new_size = static_cast<size_t>(std::min<uint64_t>(
          cap, std::max({doubled, buffered.size() + stream_out_size, stream_out_size})));
    }

    if (!save_old_buffer && buffer_.size() >= new_size) {
      // Reuse the existing buffer in place by shifting the kept tail down.
      if (!buffered.empty() && buffered.data() != buffer_.data()) {
        std::memmove(buffer_.data(), buffered.data(), buffered.size());
      }
      buffered = {buffer_.data(), buffered.size()};
      return;
    }

    ByteVector next(new_size);
    const size_t count = std::min(buffered.size(), next.size());
    if (count > 0) {
      std::copy_n(buffered.begin(), count, next.data());
    }
    save_ephemeral_buffer();
    buffer_ = std::move(next);
    buffered = {buffer_.data(), count};
  };

  auto pump_more = [&](size_t skip) -> fit::result<Error> {
    const uint64_t avail = file_pos_.offset < file_end_ ? file_end_ - file_pos_.offset : 0;
    const uint64_t to_read = std::min<uint64_t>(file_pos_.size, avail);
    ByteView compressed;
    if (to_read > 0) {
      auto read_result = file_->ReadProbe({.offset = file_pos_.offset, .size = to_read});
      if (read_result.is_error()) {
        return read_result.take_error();
      }
      compressed = read_result.value();
    }

    auto result = Pump(compressed, skip);
    if (result.is_error()) {
      return result.take_error();
    }

    if (file_pos_.size > 0 && result->consumed == 0 && result->produced == 0) {
      if (compressed.size() < file_pos_.size) {
        return TruncatedDump();
      }
      return CorruptedDump();
    }
    return fit::ok();
  };

  auto ok = [&] -> fit::result<Error, ByteView> {
    if (!probe && buffered.size() < where.size) {
      return TruncatedDump();
    }
    if (permanent) {
      ByteVector saved;
      if (!save_old_buffer && buffered.data() == buffer_.data() && buffer_.size() == where.size &&
          buffer_range_.size == where.size) {
        // The whole buffer belongs exclusively to this request, so steal it.
        std::swap(saved, buffer_);
        buffer_range_.offset += buffer_range_.size;
        buffer_range_.size = 0;
      } else {
        // Copy into a new permanent buffer.
        saved = ByteVector(buffered.size());
        std::ranges::copy(buffered, saved.data());
        buffered = {saved.data(), saved.size()};
      }
      keepalive_.push_front(std::move(saved));
    }
    return fit::ok(buffered);
  };

  // Slice the matching prefix out of buffer_. Returns true when the entire
  // request is satisfied (leaving the slice in buffered), or false after
  // compacting the prefix to the start of buffer_ for further decompression.
  auto consume_buffered = [&](uint64_t ofs) -> bool {
    buffered = ByteView{buffer_.data(), buffer_range_.size}.subspan(
        static_cast<size_t>(ofs), std::min<uint64_t>(buffer_range_.size - ofs, where.size));
    if (buffered.size() == where.size) {
      return true;
    }
    // Move the tail we need into the head of the buffer so we can fill the rest.
    replace_buffer();
    buffer_range_ = {.offset = where.offset, .size = buffered.size()};
    return false;
  };

  if (uint64_t ofs = where.offset - buffer_range_.offset; ofs < buffered.size()) {
    // Some of the data we need is in the buffer we already have.
    if (consume_buffered(ofs)) {
      return ok();
    }
  } else {
    uint64_t stream_pos = buffer_range_.offset + buffer_range_.size;
    buffered = {};

    if (where.offset > stream_pos) {
      // Decompress and discard intervening bytes until we reach where.offset.
      save_ephemeral_buffer();
      while (stream_pos < where.offset && file_pos_.size > 0) {
        if (buffer_.size() < stream_out_size) {
          buffer_ = ByteVector(stream_out_size);
        }
        buffer_range_ = {.offset = stream_pos, .size = 0};
        auto pumped = pump_more(0);
        if (pumped.is_error()) {
          return pumped.take_error();
        }
        stream_pos = buffer_range_.offset + buffer_range_.size;
      }

      if (stream_pos < where.offset) {
        buffer_range_ = {.offset = stream_pos, .size = 0};
        if (!probe) {
          return TruncatedDump();
        }
        return fit::ok(ByteView{});
      }

      if (where.offset < stream_pos) {
        if (consume_buffered(where.offset - buffer_range_.offset)) {
          return ok();
        }
      } else {
        buffer_range_ = {.offset = where.offset, .size = 0};
      }
    } else {
      if (where.size == 0) {
        return ok();
      }
      save_ephemeral_buffer();
      buffer_range_ = {.offset = where.offset, .size = 0};
    }
  }

  // Decompress more data as long as we don't have enough data in the
  // buffer yet and the compressed stream hasn't ended (as indicated by
  // file_pos_.size == 0).
  while (buffered.size() < where.size && file_pos_.size > 0) {
    if (buffer_.empty() || buffered.size() == buffer_.size()) {
      replace_buffer(/*grow=*/!buffer_.empty());
    }

    auto pumped = pump_more(buffered.size());
    if (pumped.is_error()) {
      return pumped.take_error();
    }
    buffered = {buffer_.data(), buffer_range_.size};
  }

  ZX_DEBUG_ASSERT(buffer_range_.offset == where.offset);
  buffered = buffered.subspan(0, std::min<uint64_t>(buffered.size(), where.size));
  return ok();
}

}  // namespace zxdump::internal
