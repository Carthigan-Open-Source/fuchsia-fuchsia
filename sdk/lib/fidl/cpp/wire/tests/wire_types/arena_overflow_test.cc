// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fidl/cpp/wire/arena.h>
#include <lib/fidl/cpp/wire/vector_view.h>
#include <zircon/fidl.h>

#include <cstddef>
#include <cstdint>
#include <limits>
#include <type_traits>

#include <gtest/gtest.h>

#include "sdk/lib/fidl/cpp/wire/tests/arena_checker.h"

namespace {

using ::fidl_testing::ArenaChecker;

constexpr size_t kSizeMax = std::numeric_limits<size_t>::max();
constexpr size_t kMaxAligned = kSizeMax & ~(FIDL_ALIGNMENT - 1);

void NoOpDestructor(uint8_t*, size_t) {}

struct NonTrivialByte {
  uint8_t value = 0;
  ~NonTrivialByte() {}
};
static_assert(sizeof(NonTrivialByte) == 1);
static_assert(!std::is_trivially_destructible_v<NonTrivialByte>);

TEST(ArenaOverflowTest, ZeroSizeOrCountDoesNotOverflow) {
  fidl::Arena arena;
  EXPECT_NE(ArenaChecker::Allocate(arena, 0, kSizeMax, nullptr), nullptr);
  EXPECT_NE(ArenaChecker::Allocate(arena, kSizeMax, 0, nullptr), nullptr);
  EXPECT_NE(ArenaChecker::Allocate(arena, 0, kSizeMax, &NoOpDestructor), nullptr);
  EXPECT_NE(ArenaChecker::Allocate(arena, kSizeMax, 0, &NoOpDestructor), nullptr);
}

TEST(ArenaDeathTest, MultiplicationOverflowWrapsToZero) {
  fidl::Arena arena;
  constexpr size_t kSize = 8;
  constexpr size_t kCount = (kSizeMax / kSize) + 1;
  static_assert(kSize * kCount == 0);
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, kSize, kCount, nullptr); }, "Arena allocation size overflow");
}

TEST(ArenaDeathTest, MultiplicationOverflowWrapsToSmallNonZero) {
  fidl::Arena arena;
  // Wraps to a value >= kSize (which a naive `block_size >= size` check misses).
  constexpr size_t kPow2Size = 4;
  constexpr size_t kPow2Count = (kSizeMax / kPow2Size) + 2;
  static_assert(kPow2Size * kPow2Count == kPow2Size);
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, kPow2Size, kPow2Count, nullptr); },
      "Arena allocation size overflow");

  constexpr size_t kOddSize = 3;
  constexpr size_t kOddCount = (kSizeMax / kOddSize) + 2;
  static_assert(kOddSize * kOddCount >= kOddSize);
  static_assert(kOddSize * kOddCount < kOddSize * 2);
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, kOddSize, kOddCount, nullptr); },
      "Arena allocation size overflow");
}

TEST(ArenaDeathTest, AlignmentRoundingOverflow) {
  fidl::Arena arena;
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kSizeMax, nullptr); }, "Arena allocation size overflow");
  // Smallest value whose alignment rounding (`+ (FIDL_ALIGNMENT - 1)`) wraps.
  constexpr size_t kMinAlignOverflow = kSizeMax - (FIDL_ALIGNMENT - 2);
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kMinAlignOverflow, nullptr); },
      "Arena allocation size overflow");
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 3, kSizeMax / 3, nullptr); },
      "Arena allocation size overflow");
}

TEST(ArenaDeathTest, DestructorHeaderAdditionOverflow) {
  fidl::Arena arena;
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kMaxAligned, &NoOpDestructor); },
      "Arena allocation size overflow with destructor");
  // Smallest value that rounds up to a block_size which overflows when adding
  // the aligned Destructor header.
  constexpr size_t kMinDestructorOverflow = kMaxAligned - ArenaChecker::kAlignedDestructorSize + 1;
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kMinDestructorOverflow, &NoOpDestructor); },
      "Arena allocation size overflow with destructor");
}

TEST(ArenaDeathTest, ExtraBlockHeaderAdditionOverflow) {
  fidl::Arena arena;
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kMaxAligned, nullptr); },
      "Arena extra block size overflow");
  constexpr size_t kMinExtraBlockOverflow =
      kMaxAligned - ArenaChecker::kAlignedExtraBlockHeaderSize + 1;
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kMinExtraBlockOverflow, nullptr); },
      "Arena extra block size overflow");

  // Passes destructor addition, then overflows when adding ExtraBlock header.
  constexpr size_t kMaxWithDestructor = kMaxAligned - ArenaChecker::kAlignedDestructorSize;
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kMaxWithDestructor, &NoOpDestructor); },
      "Arena extra block size overflow");
  constexpr size_t kMinExtraBlockOverflowWithDestructor =
      kMaxWithDestructor - ArenaChecker::kAlignedExtraBlockHeaderSize + 1;
  EXPECT_DEATH(
      { ArenaChecker::Allocate(arena, 1, kMinExtraBlockOverflowWithDestructor, &NoOpDestructor); },
      "Arena extra block size overflow");
}

TEST(ArenaDeathTest, AllocateVectorAndVectorViewOverflow) {
  fidl::Arena arena;
  constexpr size_t kMinAlignOverflow = kSizeMax - (FIDL_ALIGNMENT - 2);
  EXPECT_DEATH({ arena.AllocateVector<uint8_t>(kSizeMax); }, "Arena allocation size overflow");
  EXPECT_DEATH(
      { arena.AllocateVector<uint8_t>(kMinAlignOverflow); }, "Arena allocation size overflow");
  EXPECT_DEATH({ arena.AllocateVector<uint8_t>(kMaxAligned); }, "Arena extra block size overflow");
  EXPECT_DEATH(
      { arena.AllocateVector<NonTrivialByte>(kMaxAligned); },
      "Arena allocation size overflow with destructor");

  // Placement array `new` may itself trap on multiplication overflow before
  // entering `ArenaBase::Allocate`, so accept any fatal abort here.
  constexpr size_t kMulOverflowCount = (kSizeMax / sizeof(uint32_t)) + 2;
  EXPECT_DEATH({ (void)fidl::VectorView<uint32_t>(arena, kMulOverflowCount); }, "");
}

}  // namespace
