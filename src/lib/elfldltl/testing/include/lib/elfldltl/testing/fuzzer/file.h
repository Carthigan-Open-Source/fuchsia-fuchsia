// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_FILE_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_FILE_H_

#include <lib/elfldltl/file.h>
#include <lib/elfldltl/memory.h>
#include <lib/elfldltl/posix.h>
#include <lib/fit/result.h>
#include <sys/types.h>
#include <zircon/assert.h>

#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <optional>
#include <span>
#include <utility>

namespace elfldltl::testing {

// Mock file descriptor backed by the raw fuzzer input byte span.
class FuzzerFd {
 public:
  constexpr FuzzerFd() = default;
  constexpr explicit FuzzerFd(std::span<const std::byte> image) : image_(image), valid_(true) {}

  constexpr bool valid() const { return valid_; }
  constexpr std::span<const std::byte> image() const { return image_; }

 private:
  std::span<const std::byte> image_;
  bool valid_ = false;
};

inline fit::result<elfldltl::PosixError> ReadFuzzerFd(FuzzerFd& fd, off_t offset,
                                                      std::span<std::byte> buffer) {
  if (!fd.valid()) {
    return fit::error{elfldltl::PosixError{EBADF}};
  }
  if (offset < 0) {
    return fit::error{elfldltl::PosixError{EINVAL}};
  }
  if (buffer.empty()) {
    return fit::ok();
  }
  const size_t uoffset = static_cast<size_t>(offset);
  const std::span<const std::byte> image = fd.image();
  if (uoffset >= image.size() || image.size() - uoffset < buffer.size()) {
    // A default-constructed PosixError represents EOF in elfldltl::File.
    return fit::error{elfldltl::PosixError{}};
  }
  std::memcpy(buffer.data(), image.data() + uoffset, buffer.size());
  return fit::ok();
}

template <class Diagnostics>
class FuzzerFdFile : public elfldltl::File<Diagnostics, FuzzerFd, off_t, ReadFuzzerFd> {
 public:
  using Base = elfldltl::File<Diagnostics, FuzzerFd, off_t, ReadFuzzerFd>;
  using Base::Base;

  const FuzzerFd& borrow() const { return this->get(); }
};

template <class Diagnostics>
FuzzerFdFile(FuzzerFd, Diagnostics&) -> FuzzerFdFile<Diagnostics>;

// A simpler file implementation just wrapping DirectMemory, often useful in fuzzers.
class DirectMemoryFile {
 public:
  explicit DirectMemoryFile(elfldltl::DirectMemory memory) : memory_(memory) {}

  // DirectMemory hands out pointers into the image, so the image must be
  // aligned for whatever types will be read from aligned file offsets.  The
  // default suffices for any ELF format's data structures.
  explicit DirectMemoryFile(std::span<const std::byte> image, size_t align = alignof(uint64_t))
      : memory_(std::span<std::byte>(const_cast<std::byte*>(image.data()), image.size()), 0) {
    ZX_ASSERT_MSG(reinterpret_cast<uintptr_t>(image.data()) % align == 0,
                  "image must be aligned to %zu bytes", align);
  }

  template <typename T>
  std::optional<T> ReadFromFile(size_t offset) {
    return memory_.ReadFromFile<T>(offset);
  }

  template <typename T, typename Allocator>
  auto ReadArrayFromFile(size_t offset, Allocator&& allocator, size_t count) {
    return memory_.ReadArrayFromFile<T>(offset, std::forward<Allocator>(allocator), count);
  }

  elfldltl::DirectMemory borrow() const { return memory_; }

 private:
  elfldltl::DirectMemory memory_;
};

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_FILE_H_
