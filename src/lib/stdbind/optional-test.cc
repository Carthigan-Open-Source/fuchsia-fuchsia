// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/stdbind/optional.h>

#include <cstdint>
#include <cstring>
#include <optional>

#include <zxtest/zxtest.h>

namespace {

struct Point {
  int x;
  int y;

  bool operator==(const Point& other) const = default;
};

TEST(OptionalTest, DefaultConstruction) {
  stdbind::optional<int> opt;
  EXPECT_FALSE(opt);
  EXPECT_FALSE(opt.has_value());
  EXPECT_EQ(opt.to_std(), std::nullopt);
  EXPECT_EQ(std::optional<int>(opt), std::nullopt);
}

TEST(OptionalTest, NulloptConstruction) {
  stdbind::optional<int> opt(std::nullopt);
  EXPECT_FALSE(opt);
  EXPECT_FALSE(opt.has_value());
  EXPECT_EQ(opt.to_std(), std::nullopt);
  EXPECT_EQ(std::optional<int>(opt), std::nullopt);
}

TEST(OptionalTest, ValueConstruction) {
  int val = 42;
  stdbind::optional<int> from_lvalue(val);
  EXPECT_TRUE(from_lvalue);
  EXPECT_TRUE(from_lvalue.has_value());
  EXPECT_EQ(from_lvalue.to_std(), std::optional<int>(42));
  EXPECT_EQ(std::optional<int>(from_lvalue), std::optional<int>(42));

  stdbind::optional<int> from_rvalue(100);
  EXPECT_EQ(from_rvalue.to_std(), std::optional<int>(100));
  EXPECT_EQ(std::optional<int>(from_rvalue), std::optional<int>(100));
}

TEST(OptionalTest, StdOptionalConstruction) {
  std::optional<int> some = 50;
  stdbind::optional<int> from_some(some);
  EXPECT_EQ(from_some.to_std(), std::optional<int>(50));

  std::optional<int> none = std::nullopt;
  stdbind::optional<int> from_none(none);
  EXPECT_EQ(from_none.to_std(), std::nullopt);

  stdbind::optional<int> from_rvalue_some(std::optional<int>(75));
  EXPECT_EQ(from_rvalue_some.to_std(), std::optional<int>(75));

  stdbind::optional<int> from_rvalue_none(std::optional<int>{});
  EXPECT_EQ(from_rvalue_none.to_std(), std::nullopt);
}

TEST(OptionalTest, ValueAssignment) {
  stdbind::optional<int> opt;
  EXPECT_EQ(opt.to_std(), std::nullopt);

  int val = 123;
  opt = val;
  EXPECT_EQ(opt.to_std(), std::optional<int>(123));

  opt = 456;
  EXPECT_EQ(opt.to_std(), std::optional<int>(456));
}

TEST(OptionalTest, NulloptAssignment) {
  stdbind::optional<int> opt(42);
  EXPECT_EQ(opt.to_std(), std::optional<int>(42));

  opt = std::nullopt;
  EXPECT_EQ(opt.to_std(), std::nullopt);
}

TEST(OptionalTest, StdOptionalAssignment) {
  stdbind::optional<int> opt;

  std::optional<int> some = 999;
  opt = some;
  EXPECT_EQ(opt.to_std(), std::optional<int>(999));

  std::optional<int> none = std::nullopt;
  opt = none;
  EXPECT_EQ(opt.to_std(), std::nullopt);

  opt = std::optional<int>(888);
  EXPECT_EQ(opt.to_std(), std::optional<int>(888));

  opt = std::optional<int>{};
  EXPECT_EQ(opt.to_std(), std::nullopt);
}

TEST(OptionalTest, PodStruct) {
  Point p{.x = 10, .y = 20};
  stdbind::optional<Point> opt(p);
  EXPECT_EQ(opt.to_std(), std::optional<Point>(Point{.x = 10, .y = 20}));

  opt = Point{.x = 30, .y = 40};
  EXPECT_EQ(opt.to_std(), std::optional<Point>(Point{.x = 30, .y = 40}));

  opt = std::nullopt;
  EXPECT_EQ(opt.to_std(), std::nullopt);
}

TEST(OptionalTest, Comparisons) {
  stdbind::optional<int> none1;
  stdbind::optional<int> none2(std::nullopt);
  stdbind::optional<int> some1(42);
  stdbind::optional<int> some2(42);
  stdbind::optional<int> some3(100);

  EXPECT_EQ(none1, none2);
  EXPECT_EQ(some1, some2);
  EXPECT_NE(none1, some1);
  EXPECT_NE(some1, some3);
  EXPECT_LT(none1, some1);
  EXPECT_LT(some1, some3);
}

TEST(OptionalTest, AbiLayoutAndDiscriminant) {
  stdbind::optional<uint32_t> none;
  EXPECT_EQ(*reinterpret_cast<const uint64_t*>(&none), 0);

  stdbind::optional<uint32_t> some(0x12345678);
  EXPECT_EQ(*reinterpret_cast<const uint64_t*>(&some), 1);
  EXPECT_EQ(*reinterpret_cast<const uint32_t*>(reinterpret_cast<const uint8_t*>(&some) + 8),
            0x12345678);
}

struct MoveOnlyTracked {
  static inline int destructions = 0;

  explicit MoveOnlyTracked(int v) : value(v) {}
  MoveOnlyTracked(const MoveOnlyTracked&) = delete;
  MoveOnlyTracked& operator=(const MoveOnlyTracked&) = delete;
  MoveOnlyTracked(MoveOnlyTracked&& other) noexcept : value(other.value) { other.value = -1; }
  MoveOnlyTracked& operator=(MoveOnlyTracked&& other) noexcept {
    value = other.value;
    other.value = -1;
    return *this;
  }
  ~MoveOnlyTracked() { ++destructions; }

  int value;
};

struct CopyableTracked {
  static inline int destructions = 0;

  explicit CopyableTracked(int v) : value(v) {}
  CopyableTracked(const CopyableTracked& other) : value(other.value) {}
  CopyableTracked& operator=(const CopyableTracked& other) {
    value = other.value;
    return *this;
  }
  CopyableTracked(CopyableTracked&& other) noexcept : value(other.value) { other.value = -1; }
  CopyableTracked& operator=(CopyableTracked&& other) noexcept {
    value = other.value;
    other.value = -1;
    return *this;
  }
  ~CopyableTracked() { ++destructions; }

  int value;
};

TEST(OptionalTest, MoveOnlyAndNonTrivialDestructor) {
  MoveOnlyTracked::destructions = 0;
  {
    stdbind::optional<MoveOnlyTracked> opt;
    EXPECT_FALSE(opt.has_value());
    EXPECT_EQ(MoveOnlyTracked::destructions, 0);

    // Resetting an empty optional is a no-op.
    opt.reset();
    EXPECT_FALSE(opt.has_value());
    EXPECT_EQ(MoveOnlyTracked::destructions, 0);

    opt = std::optional<MoveOnlyTracked>(std::in_place, 42);
    ASSERT_TRUE(opt.has_value());
    EXPECT_EQ(opt->value, 42);
    // The temporary std::optional's moved-from element was destroyed.
    EXPECT_EQ(MoveOnlyTracked::destructions, 1);

    uint64_t tag = 0;
    int payload = 0;
    std::memcpy(&tag, &opt, sizeof(tag));
    std::memcpy(&payload, reinterpret_cast<const uint8_t*>(&opt) + 8, sizeof(payload));
    EXPECT_EQ(tag, 1u);
    EXPECT_EQ(payload, 42);

    // Move construction transfers the payload.
    stdbind::optional<MoveOnlyTracked> moved_ctor(std::move(opt));
    ASSERT_TRUE(moved_ctor.has_value());
    EXPECT_EQ(moved_ctor->value, 42);

    // Move assignment overwriting a live value and from an empty optional.
    stdbind::optional<MoveOnlyTracked> target(MoveOnlyTracked(7));
    target = std::move(moved_ctor);
    ASSERT_TRUE(target.has_value());
    EXPECT_EQ(target->value, 42);

    // Self move-assignment leaves the live value intact.
    stdbind::optional<MoveOnlyTracked>& target_ref = target;
    target = std::move(target_ref);
    ASSERT_TRUE(target.has_value());
    EXPECT_EQ(target->value, 42);

    stdbind::optional<MoveOnlyTracked> empty;
    target = std::move(empty);
    EXPECT_FALSE(target.has_value());

    opt.reset();
    EXPECT_FALSE(opt.has_value());
    std::memcpy(&tag, &opt, sizeof(tag));
    EXPECT_EQ(tag, 0u);

    opt = MoveOnlyTracked(99);
    ASSERT_TRUE(opt.has_value());
    EXPECT_EQ((*opt).value, 99);
  }
  EXPECT_GT(MoveOnlyTracked::destructions, 0);
}

TEST(OptionalTest, NonTrivialCopyAndAssign) {
  CopyableTracked::destructions = 0;
  {
    stdbind::optional<CopyableTracked> a(CopyableTracked(10));
    stdbind::optional<CopyableTracked> b(a);
    ASSERT_TRUE(b.has_value());
    EXPECT_EQ(b->value, 10);

    stdbind::optional<CopyableTracked> c;
    c = a;
    ASSERT_TRUE(c.has_value());
    EXPECT_EQ(c->value, 10);

    // Copy-assign over a live value and self-assign.
    a = CopyableTracked(20);
    c = a;
    EXPECT_EQ(c->value, 20);
    const stdbind::optional<CopyableTracked>& c_ref = c;
    c = c_ref;
    EXPECT_EQ(c->value, 20);

    // Copy-assign from empty resets the destination.
    stdbind::optional<CopyableTracked> empty;
    c = empty;
    EXPECT_FALSE(c.has_value());
  }
  EXPECT_GT(CopyableTracked::destructions, 0);
}

static_assert(std::is_trivially_copyable_v<stdbind::optional<int>>);
static_assert(std::is_trivially_destructible_v<stdbind::optional<int>>);
static_assert(std::is_standard_layout_v<stdbind::optional<MoveOnlyTracked>>);
static_assert(!std::is_copy_constructible_v<stdbind::optional<MoveOnlyTracked>>);
static_assert(!std::is_copy_assignable_v<stdbind::optional<MoveOnlyTracked>>);
static_assert(std::is_move_constructible_v<stdbind::optional<MoveOnlyTracked>>);
static_assert(std::is_move_assignable_v<stdbind::optional<MoveOnlyTracked>>);
static_assert(!std::is_trivially_destructible_v<stdbind::optional<MoveOnlyTracked>>);
static_assert(std::is_standard_layout_v<stdbind::optional<CopyableTracked>>);
static_assert(std::is_copy_constructible_v<stdbind::optional<CopyableTracked>>);
static_assert(std::is_copy_assignable_v<stdbind::optional<CopyableTracked>>);
static_assert(!std::is_trivially_copyable_v<stdbind::optional<CopyableTracked>>);

static_assert(sizeof(stdbind::optional<uint8_t>) == 16);
static_assert(alignof(stdbind::optional<uint8_t>) == 8);

static_assert(sizeof(stdbind::optional<uint16_t>) == 16);
static_assert(alignof(stdbind::optional<uint16_t>) == 8);

static_assert(sizeof(stdbind::optional<uint32_t>) == 16);
static_assert(alignof(stdbind::optional<uint32_t>) == 8);

static_assert(sizeof(stdbind::optional<uint64_t>) == 16);
static_assert(alignof(stdbind::optional<uint64_t>) == 8);

static_assert(sizeof(stdbind::optional<Point>) == 16);
static_assert(alignof(stdbind::optional<Point>) == 8);

static_assert(stdbind::optional<int>().to_std() == std::nullopt);
static_assert(stdbind::optional<int>(42).to_std() == std::optional<int>(42));
static_assert(std::optional<int>(stdbind::optional<int>(42)) == std::optional<int>(42));
static_assert(static_cast<bool>(stdbind::optional<int>(42)));
static_assert(!static_cast<bool>(stdbind::optional<int>()));
static_assert(stdbind::optional<int>(42).has_value());
static_assert(!stdbind::optional<int>().has_value());

}  // namespace
