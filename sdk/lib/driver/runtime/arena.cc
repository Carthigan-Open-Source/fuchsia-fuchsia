// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fdf/cpp/arena.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>

namespace fdf {

uint8_t* Arena::FidlArena::Allocate(size_t size, size_t count,
                                    void (*destructor_function)(uint8_t* data, size_t count)) {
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
        (block_size > Block::kDefaultBlockSize) ? block_size : Block::kDefaultBlockSize;
    constexpr size_t kBlockHeaderSize = static_cast<size_t>(FIDL_ALIGN(Block::kBlockHeaderSize));
    size_t new_block_size = 0;
    if (unlikely(add_overflow(new_available_size, kBlockHeaderSize, &new_block_size))) {
      ZX_PANIC("Arena block size overflow: size=%zu, count=%zu", size, count);
    }
    last_block_ = new (new uint8_t[new_block_size]) Block(last_block_, new_available_size);
    available_size_ = new_available_size;
    next_data_available_ = last_block_->data();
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

void Arena::FidlArena::Clean() {
  // Call all the destructors (starting with the last allocated object).
  // Because we only work with views, the destructors only close handles.
  while (last_destructor_ != nullptr) {
    last_destructor_->destructor(
        reinterpret_cast<uint8_t*>(last_destructor_) + FIDL_ALIGN(sizeof(Destructor)),
        last_destructor_->count);
    last_destructor_ = last_destructor_->next;
  }
  // Deletes all the blocks.
  while (last_block_ != nullptr) {
    Block* to_be_deleted = last_block_;
    last_block_ = last_block_->next_block();
    delete[] reinterpret_cast<char*>(to_be_deleted);
  }
}

}  // namespace fdf
