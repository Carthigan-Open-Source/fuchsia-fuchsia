// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fidl/cpp/wire/arena.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>

namespace fidl {

ArenaBase::~ArenaBase() { Clean(); }

void ArenaBase::Clean() {
  // Call all the destructors (starting with the last allocated object).
  // Because we only work with views, the destructors only close handles.
  while (last_destructor_ != nullptr) {
    last_destructor_->destructor(
        reinterpret_cast<uint8_t*>(last_destructor_) + FIDL_ALIGN(sizeof(Destructor)),
        last_destructor_->count);
    last_destructor_ = last_destructor_->next;
  }
  // Deletes all the extra blocks.
  while (last_extra_block_ != nullptr) {
    ExtraBlock* to_be_deleted = last_extra_block_;
    last_extra_block_ = last_extra_block_->next_block();
    delete[] reinterpret_cast<char*>(to_be_deleted);
  }
}

uint8_t* ArenaBase::Allocate(size_t size, size_t count,
                             void (*destructor_function)(uint8_t*, size_t)) {
  // Total size needed for the allocation (the header used for the deallocation and the data).
  size_t block_size = 0;
  constexpr size_t kAlignMask = FIDL_ALIGNMENT - 1;
  static_assert(FIDL_ALIGNMENT > 0 && (FIDL_ALIGNMENT & kAlignMask) == 0,
                "FIDL_ALIGNMENT must be a power of two");
  if (unlikely(mul_overflow(size, count, &block_size) ||
               add_overflow(block_size, kAlignMask, &block_size))) {
    ZX_PANIC("Arena allocation size overflow: size=%zu, count=%zu", size, count);
  }
  block_size &= ~kAlignMask;

  constexpr size_t kDestructorSize = static_cast<size_t>(FIDL_ALIGN(sizeof(Destructor)));
  if (destructor_function != nullptr) {
    if (unlikely(add_overflow(block_size, kDestructorSize, &block_size))) {
      ZX_PANIC("Arena allocation size overflow with destructor: size=%zu, count=%zu", size, count);
    }
  }
  if (available_size_ < block_size) {
    // The data doesn't fit within the current block => allocate a new block.
    // Note: the data available at the end of the current block is lost forever (until the
    // deallocation of the arena).
    const size_t new_available_size =
        (block_size > ExtraBlock::kDefaultExtraSize) ? block_size : ExtraBlock::kDefaultExtraSize;
    constexpr size_t kExtraBlockHeaderSize =
        static_cast<size_t>(FIDL_ALIGN(ExtraBlock::kExtraBlockHeaderSize));
    size_t extra_block_size = 0;
    if (unlikely(add_overflow(new_available_size, kExtraBlockHeaderSize, &extra_block_size))) {
      ZX_PANIC("Arena extra block size overflow: size=%zu, count=%zu", size, count);
    }
    last_extra_block_ =
        new (new uint8_t[extra_block_size]) ExtraBlock(last_extra_block_, new_available_size);
    available_size_ = new_available_size;
    next_data_available_ = last_extra_block_->data();
  }
  // At this point we have enough space within the current block (either because there was enough
  // space within the existing block or because we allocate a new block).
  uint8_t* data = next_data_available_;
  next_data_available_ += block_size;
  available_size_ -= block_size;
  if (destructor_function != nullptr) {
    // Creates the data used to deallocate this allocation.
    last_destructor_ = new (data) Destructor(last_destructor_, count, destructor_function);
    return data + kDestructorSize;
  }
  return data;
}

AnyMemoryResource MakeFidlAnyMemoryResource(AnyArena& arena) {
  class ArenaMemoryResource : public MemoryResource {
   public:
    explicit ArenaMemoryResource(AnyArena& arena) : arena_(&arena) {}

    uint8_t* Allocate(uint32_t num_bytes) final {
      return arena_->AllocateVector<uint8_t>(num_bytes);
    }

   private:
    AnyArena* arena_;
  };
  return AnyMemoryResource(std::in_place_type_t<ArenaMemoryResource>{}, arena);
}

}  // namespace fidl
