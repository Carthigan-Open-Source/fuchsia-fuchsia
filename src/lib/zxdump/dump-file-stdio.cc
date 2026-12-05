// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "dump-file-stdio.h"

#include <algorithm>
#include <array>
#include <limits>

#include "buffer-impl.h"

namespace zxdump::internal {

DumpFile::Stdio::~Stdio() = default;

// Return the available subset of the requested data, a view valid for the
// life of the Stdio.
fit::result<Error, ByteView> DumpFile::Stdio::ReadPermanent(FileRange where) {
  auto result = Read(where);
  if (result.is_error()) {
    return result.take_error();
  }
  if (result->size() < where.size) {
    return TruncatedDump();
  }
  ByteView data{result->data(), result->size()};
  keepalive_.push_front(std::move(result).value());
  return fit::ok(data);
}

// Return the available subset of the requested data, a view valid only
// until the next call to this method.  The returned data might be less
// than what's requested if EOF is reached.
fit::result<Error, ByteView> DumpFile::Stdio::ReadProbe(FileRange where) {
  auto result = Read(where);
  if (result.is_error()) {
    return result.take_error();
  }
  ByteView data{result->data(), result->size()};
  ephemeral_buffer_ = std::move(result).value();
  ephemeral_buffer_range_ = {.offset = where.offset, .size = ephemeral_buffer_.size()};
  return fit::ok(data);
}

// Return the available subset of the requested data, a view valid only
// until the next call to this method.  The data must be present.
fit::result<Error, ByteView> DumpFile::Stdio::ReadEphemeral(FileRange where) {
  auto result = ReadProbe(where);
  if (result.is_ok() && result->size() < where.size) {
    return TruncatedDump();
  }
  return result;
}

fit::result<Error, Buffer<>> DumpFile::Stdio::ReadMemory(FileRange where) {
  auto result = Read(where);
  if (result.is_error()) {
    return result.take_error();
  }
  if (result->size() < where.size) {
    return TruncatedDump();
  }
  Buffer<> buffer;
  auto copy = std::make_unique<BufferImplVector>(*std::move(result));
  buffer.data_ = std::span<std::byte>(*copy);
  buffer.impl_ = std::move(copy);
  return fit::ok(std::move(buffer));
}

fit::result<Error, DumpFile::ByteVector> DumpFile::Stdio::Read(FileRange where) {
  if (size_ == 0) {
    return fit::ok(ByteVector{});
  }
  if (!stream_) {
    return fit::error(Error{.op_ = "read_memory disabled", .status_ = ZX_ERR_NOT_SUPPORTED});
  }

  // Bound reads against the known regular-file size before allocating or seeking.
  if (size_ != std::numeric_limits<size_t>::max()) {
    if (where.offset >= size_) {
      return fit::ok(ByteVector{});
    }
    where.size = std::min<uint64_t>(where.size, size_ - where.offset);
  }

  // Seek if necessary and possible.
  if (where.offset != pos_ && !is_pipe_) {
    if (where.offset > static_cast<uint64_t>(std::numeric_limits<off_t>::max())) {
      return fit::ok(ByteVector{});
    }
    if (fseeko(stream_.get(), static_cast<off_t>(where.offset), SEEK_SET) == 0) {
      pos_ = where.offset;
    } else if (errno == ESPIPE) {
      is_pipe_ = true;
    } else {
      return fit::error(Error{.op_ = "fseeko", .status_ = ZX_ERR_IO});
    }
  }

  // In general the reader can only ever need to look backward when attempting
  // random access for reading memory segments.  The one exception is after
  // reading the initial header probe with ReadEphemeral, when the next data
  // needed might overlap with the end of the probe that was more than it
  // turned out was actually needed for the header.  So in that case we can
  // steal the data from the ephemeral_buffer_ already on hand.
  ByteVector buffer;
  while (where.size > 0 && where.offset < pos_) {
    ByteView old_data{ephemeral_buffer_};
    if (where.offset >= ephemeral_buffer_range_.offset) {
      size_t ofs = where.offset - ephemeral_buffer_range_.offset;
      if (ofs < old_data.size()) {
        ByteView chunk =
            old_data.subspan(ofs, std::min<uint64_t>(old_data.size() - ofs, where.size));
        buffer.insert(buffer.end(), chunk.begin(), chunk.end());
        where.offset += chunk.size();
        where.size -= chunk.size();
        continue;
      }
    }
    return fit::error(Error{.op_ = "random access not available", .status_ = ZX_ERR_IO_REFUSED});
  }

  // Not seekable, so just eat any data being skipped over.
  if (where.offset > pos_) {
    std::array<std::byte, 4096> discard;
    while (where.offset > pos_) {
      const size_t to_skip =
          static_cast<size_t>(std::min<uint64_t>(where.offset - pos_, discard.size()));
      const size_t n = fread(discard.data(), 1, to_skip, stream_.get());
      if (n == 0) {
        if (feof(stream_.get())) {
          break;
        }
        return fit::error(Error{.op_ = "fread", .status_ = ZX_ERR_IO});
      }
      pos_ += n;
    }
  }

  if (where.offset == pos_) {
    // When the file size is unknown (e.g. a pipe), grow the buffer in chunks
    // so a bogus header size cannot cause an unbounded allocation before EOF.
    constexpr size_t kPipeChunkSize = 65536;
    if (size_ != std::numeric_limits<size_t>::max()) {
      buffer.reserve(buffer.size() + static_cast<size_t>(where.size));
    }
    while (where.size > 0) {
      const size_t chunk = size_ == std::numeric_limits<size_t>::max()
                               ? static_cast<size_t>(std::min<uint64_t>(where.size, kPipeChunkSize))
                               : static_cast<size_t>(where.size);
      const size_t old_size = buffer.size();
      buffer.resize(old_size + chunk);
      const size_t n = fread(buffer.data() + old_size, 1, chunk, stream_.get());
      buffer.resize(old_size + n);
      if (n == 0) {
        if (feof(stream_.get())) {
          break;
        }
        return fit::error(Error{.op_ = "fread", .status_ = ZX_ERR_IO});
      }
      pos_ += n;
      where.size -= n;
    }
  }
  buffer.shrink_to_fit();
  return fit::ok(std::move(buffer));
}

}  // namespace zxdump::internal
