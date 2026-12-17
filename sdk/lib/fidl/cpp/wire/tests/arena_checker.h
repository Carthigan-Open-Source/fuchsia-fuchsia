// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_FIDL_CPP_WIRE_TESTS_ARENA_CHECKER_H_
#define LIB_FIDL_CPP_WIRE_TESTS_ARENA_CHECKER_H_

#include <lib/fidl/cpp/wire/arena.h>
#include <zircon/fidl.h>

namespace fidl_testing {

class ArenaChecker {
 public:
  static constexpr size_t kAlignedDestructorSize =
      static_cast<size_t>(FIDL_ALIGN(sizeof(::fidl::ArenaBase::Destructor)));
  static constexpr size_t kAlignedExtraBlockHeaderSize =
      static_cast<size_t>(FIDL_ALIGN(::fidl::ArenaBase::ExtraBlock::kExtraBlockHeaderSize));

  template <size_t kInitialCapacity>
  static bool IsPointerInArena(const void* pointer, ::fidl::Arena<kInitialCapacity>& arena) {
    return IsPointerInArena(pointer, arena, arena.initial_buffer_, kInitialCapacity);
  }

  // Returns if the arena was used to allocate any buffer at all.
  template <size_t kInitialCapacity>
  static bool DidUse(::fidl::Arena<kInitialCapacity>& arena) {
    return DidUse(arena, arena.initial_buffer_);
  }

  static uint8_t* Allocate(::fidl::ArenaBase& arena, size_t item_size, size_t count,
                           void (*destructor_function)(uint8_t*, size_t)) {
    return arena.Allocate(item_size, count, destructor_function);
  }

 private:
  static bool IsPointerInArena(const void* pointer, ::fidl::ArenaBase& arena,
                               const uint8_t* initial_buffer, size_t initial_capacity);

  static bool DidUse(::fidl::ArenaBase& arena, const uint8_t* initial_buffer);
};

}  // namespace fidl_testing

#endif  // LIB_FIDL_CPP_WIRE_TESTS_ARENA_CHECKER_H_
