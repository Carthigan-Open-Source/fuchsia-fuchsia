// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_MMAPPER_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_MMAPPER_H_

#include <lib/elfldltl/mmap-loader.h>
#include <lib/fit/result.h>
#include <sys/mman.h>
#include <sys/types.h>
#include <zircon/assert.h>

#include <algorithm>
#include <bit>
#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <new>
#include <span>
#include <utility>
#include <vector>

#include "file.h"

namespace elfldltl::testing {

// Tracks simulated page mappings and enforces MmapperApi memory bounds,
// alignment, and permission invariants entirely in user space.
class FuzzerAddressSpace {
 public:
  struct PageState {
    bool mapped = false;
    unsigned int prot = 0;
  };

  explicit FuzzerAddressSpace(size_t page_size) : page_size_(page_size) {
    ZX_ASSERT(std::has_single_bit(page_size_));
  }

  FuzzerAddressSpace(const FuzzerAddressSpace&) = delete;
  FuzzerAddressSpace& operator=(const FuzzerAddressSpace&) = delete;

  ~FuzzerAddressSpace() { Reset(); }

  size_t page_size() const { return page_size_; }
  const std::byte* base() const { return base_; }
  size_t reserved_size() const { return reserved_size_; }
  const std::vector<PageState>& pages() const { return pages_; }

  fit::result<int, void*> Reserve(size_t size) {
    ZX_ASSERT(!reserved_);
    ZX_ASSERT(size % page_size_ == 0);
    if (size == 0) {
      return fit::error{EINVAL};
    }
    // Cap mock virtual address reservations so adversarial p_vaddr spans return
    // ENOMEM cleanly without exhausting the fuzzer process RSS limit.
    constexpr size_t kMaxReservationBytes = size_t{4} << 20u;
    if (size > kMaxReservationBytes) {
      return fit::error{ENOMEM};
    }
    base_ = static_cast<std::byte*>(::operator new[](size, std::align_val_t{page_size_}));
    std::memset(base_, 0, size);
    reserved_size_ = size;
    reserved_ = true;
    pages_.assign(size / page_size_, PageState{});
    return fit::ok(base_);
  }

  void Reclaim(void* ptr, size_t size) {
    ZX_ASSERT(reserved_);
    ZX_ASSERT(ptr == base_);
    ZX_ASSERT(size == reserved_size_);
    Reset();
  }

  fit::result<int> MapZeroFill(void* ptr, size_t size, int prot) {
    ZX_ASSERT(prot >= 0);
    const auto uprot = static_cast<unsigned int>(prot);
    ZX_ASSERT((uprot & ~(PROT_READ | PROT_WRITE | PROT_EXEC)) ==
              0);  // PROT_ALL is 7 (READ 1, WRITE 2, EXEC 4) on POSIX.
    auto [first_page, page_count] = CheckAlignedSubrange(ptr, size);
    std::memset(ptr, 0, size);

    for (size_t i = 0; i < page_count; ++i) {
      pages_[first_page + i] = {.mapped = true, .prot = uprot};
    }
    return fit::ok();
  }

  fit::result<int> MapFromFile(void* ptr, size_t size, int prot, const FuzzerFd& fd, off_t offset) {
    ZX_ASSERT(fd.valid());
    ZX_ASSERT(prot >= 0);
    const auto uprot = static_cast<unsigned int>(prot);
    ZX_ASSERT((uprot & ~(PROT_READ | PROT_WRITE | PROT_EXEC)) == 0);
    auto [first_page, page_count] = CheckAlignedSubrange(ptr, size);

    if (offset < 0) {
      return fit::error{EINVAL};
    }

    const size_t uoffset = static_cast<size_t>(offset);
    ZX_ASSERT(uoffset % page_size_ == 0);

    const std::span<const std::byte> image = fd.image();
    if (uoffset >= image.size()) {
      return fit::error{EIO};
    }

    // File-backed mappings may cover the final partial page of the file (with
    // trailing bytes zero-filled), but must not map pages wholly past EOF.
    const size_t remaining_file = image.size() - uoffset;
    if (size > remaining_file && size - remaining_file >= page_size_) {
      return fit::error{EIO};
    }
    const size_t copy_bytes = std::min(size, remaining_file);
    if (copy_bytes > 0) {
      std::memcpy(ptr, image.data() + uoffset, copy_bytes);
    }
    if (copy_bytes < size) {
      std::memset(static_cast<std::byte*>(ptr) + copy_bytes, 0, size - copy_bytes);
    }

    for (size_t i = 0; i < page_count; ++i) {
      pages_[first_page + i] = {.mapped = true, .prot = uprot};
    }
    return fit::ok();
  }

  fit::result<int> ReadFromFile(void* ptr, size_t size, const FuzzerFd& fd, off_t offset) {
    ZX_ASSERT(reserved_);
    ZX_ASSERT(fd.valid());
    ZX_ASSERT(ptr != nullptr);
    ZX_ASSERT(size > 0);
    ZX_ASSERT(size < page_size_);

    const uintptr_t addr = reinterpret_cast<uintptr_t>(ptr);
    const uintptr_t base = reinterpret_cast<uintptr_t>(base_);
    ZX_ASSERT(addr >= base);
    const size_t mem_offset = addr - base;
    ZX_ASSERT(mem_offset <= reserved_size_);
    ZX_ASSERT(size <= reserved_size_ - mem_offset);

    const size_t first_page = mem_offset / page_size_;
    const size_t last_page = (mem_offset + size - 1) / page_size_;
    for (size_t page = first_page; page <= last_page; ++page) {
      ZX_ASSERT(pages_[page].mapped);
      ZX_ASSERT((pages_[page].prot & PROT_WRITE) != 0);
    }

    if (offset < 0) {
      return fit::error{EINVAL};
    }
    const size_t uoffset = static_cast<size_t>(offset);
    const std::span<const std::byte> image = fd.image();
    if (uoffset >= image.size() || image.size() - uoffset < size) {
      return fit::error{EIO};
    }

    std::memcpy(ptr, image.data() + uoffset, size);
    return fit::ok();
  }

  fit::result<int> MakeReadOnly(void* ptr, size_t size) {
    if (!reserved_ || ptr == nullptr || size == 0 || size % page_size_ != 0) {
      return fit::error{EINVAL};
    }
    const uintptr_t addr = reinterpret_cast<uintptr_t>(ptr);
    const uintptr_t base = reinterpret_cast<uintptr_t>(base_);
    if (addr % page_size_ != 0) {
      return fit::error{EINVAL};
    }
    if (addr < base || addr - base > reserved_size_ || size > reserved_size_ - (addr - base)) {
      return fit::error{ENOMEM};
    }
    const size_t first_page = (addr - base) / page_size_;
    const size_t page_count = size / page_size_;
    for (size_t i = 0; i < page_count; ++i) {
      if (!pages_[first_page + i].mapped) {
        return fit::error{ENOMEM};
      }
    }
    for (size_t i = 0; i < page_count; ++i) {
      pages_[first_page + i].prot = PROT_READ;
    }
    return fit::ok();
  }

 private:
  // A request to map anything outside the reservation is a bug in the code
  // under test that would clobber unrelated memory with a real mmap.
  std::pair<size_t, size_t> CheckAlignedSubrange(void* ptr, size_t size) const {
    ZX_ASSERT(reserved_);
    ZX_ASSERT(ptr != nullptr);
    ZX_ASSERT(size != 0);
    ZX_ASSERT(size % page_size_ == 0);
    const uintptr_t addr = reinterpret_cast<uintptr_t>(ptr);
    const uintptr_t base = reinterpret_cast<uintptr_t>(base_);
    ZX_ASSERT(addr % page_size_ == 0);
    ZX_ASSERT(addr >= base);
    const size_t offset = addr - base;
    ZX_ASSERT(offset <= reserved_size_);
    ZX_ASSERT(size <= reserved_size_ - offset);
    return {offset / page_size_, size / page_size_};
  }

  void Reset() {
    if (base_ != nullptr) {
      ::operator delete[](base_, std::align_val_t{page_size_});
      base_ = nullptr;
    }
    reserved_size_ = 0;
    reserved_ = false;
    pages_.clear();
  }

  size_t page_size_ = 0x1000;
  std::byte* base_ = nullptr;
  size_t reserved_size_ = 0;
  bool reserved_ = false;
  std::vector<PageState> pages_;
};

template <size_t PageSize = 0x1000>
class FuzzerMmapper {
 public:
  using File = FuzzerFd;
  constexpr explicit FuzzerMmapper(FuzzerAddressSpace* space) : space_(space) {}

  static constexpr size_t page_size() { return PageSize; }

  fit::result<int, void*> Reserve(size_t size) const { return space_->Reserve(size); }
  void Reclaim(void* ptr, size_t size) const { space_->Reclaim(ptr, size); }
  fit::result<int> MapZeroFill(void* ptr, size_t size, int prot) const {
    return space_->MapZeroFill(ptr, size, prot);
  }
  fit::result<int> MapFromFile(void* ptr, size_t size, int prot, const File& fd,
                               off_t offset) const {
    return space_->MapFromFile(ptr, size, prot, fd, offset);
  }
  fit::result<int> ReadFromFile(void* ptr, size_t size, const File& fd, off_t offset) const {
    return space_->ReadFromFile(ptr, size, fd, offset);
  }
  fit::result<int> MakeReadOnly(void* ptr, size_t size) const {
    return space_->MakeReadOnly(ptr, size);
  }

 private:
  FuzzerAddressSpace* space_ = nullptr;
};

static_assert(elfldltl::MmapperApi<FuzzerMmapper<>>);

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_MMAPPER_H_
