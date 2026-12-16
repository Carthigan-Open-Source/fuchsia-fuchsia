// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/test/misc/cpp/fidl.h>
#include <lib/fidl/cpp/comparison.h>

#include <vector>

#include <zxtest/zxtest.h>

#include "test/test_util.h"

namespace fidl {
namespace {

TEST(Union, SetterReturnsSelf) {
  using test::misc::SampleUnion;
  using test::misc::SimpleTable;

  SimpleTable st;
  st.set_x(42);

  SampleUnion u;
  u.set_st(std::move(st));

  EXPECT_TRUE(u.is_st());
  EXPECT_EQ(42, u.st().x());

  EXPECT_TRUE(fidl::Equals(u, SampleUnion().set_st(std::move(SimpleTable().set_x(42)))));
}

TEST(Union, EmptyUnionEquality) {
  using test::misc::SampleUnion;

  EXPECT_TRUE(::fidl::Equals(SampleUnion(), SampleUnion()));
}

TEST(Union, UnionFactoryFunctions) {
  using test::misc::SampleUnion;
  using test::misc::SimpleTable;

  SampleUnion prim_u = SampleUnion::WithI(123);

  EXPECT_EQ(prim_u.i(), 123);
  EXPECT_EQ(prim_u.Which(), SampleUnion::Tag::kI);
  EXPECT_EQ(prim_u.Ordinal(), SampleUnion::Tag::kI);
  EXPECT_EQ(prim_u.UnknownBytes(), nullptr);

  // Test passing an object with no copy constructor (only move) to the
  // factory function.
  SimpleTable tbl;
  SampleUnion tbl_u = SampleUnion::WithSt(std::move(tbl));

  EXPECT_EQ(tbl_u.Which(), SampleUnion::Tag::kSt);
  EXPECT_EQ(tbl_u.Ordinal(), SampleUnion::Tag::kSt);
  EXPECT_EQ(tbl_u.UnknownBytes(), nullptr);
}

// Confirms that a union can have a variant with both type and name identifiers as "empty" and not
// collide with any tags, internal or otherwise, indicating the union is in its unknown monostate.
TEST(Union, UnionContainingEmptyStruct) {
  using test::misc::Empty;
  using test::misc::UnionContainingEmptyStruct;

  UnionContainingEmptyStruct u;

  EXPECT_EQ(u.Which(), UnionContainingEmptyStruct::Tag::Invalid);
  EXPECT_FALSE(u.is_empty());

  Empty empty;
  u.set_empty(std::move(empty));
  EXPECT_EQ(u.Which(), UnionContainingEmptyStruct::Tag::kEmpty);
  EXPECT_TRUE(u.is_empty());
}

TEST(Union, DecodeRejectsInvalidTagOrdinal) {
  using test::misc::SampleUnion;
  constexpr auto kV2 = internal::WireFormatVersion::kV2;

  // Known ordinal 1 with inline int32 payload 42.
  SampleUnion known =
      test::util::DecodedBytes<SampleUnion>({0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2a,
                                             0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00});
  EXPECT_FALSE(known.has_invalid_tag());
  EXPECT_EQ(known.Which(), SampleUnion::Tag::kI);
  EXPECT_EQ(known.i(), 42);

  // Unknown ordinal 999 with inline payload.
  SampleUnion unknown =
      test::util::DecodedBytes<SampleUnion>({0xe7, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
                                             0x02, 0x03, 0x04, 0x00, 0x00, 0x01, 0x00});
  EXPECT_FALSE(unknown.has_invalid_tag());
  EXPECT_EQ(unknown.Which(), SampleUnion::Tag::kUnknown);
  EXPECT_EQ(unknown.Ordinal(), 999u);
  ASSERT_NE(unknown.UnknownBytes(), nullptr);
  EXPECT_EQ(*unknown.UnknownBytes(), (std::vector<uint8_t>{0x01, 0x02, 0x03, 0x04}));

  // Unknown 64-bit ordinal 0x100000001 with inline payload.
  SampleUnion unknown_64bit =
      test::util::DecodedBytes<SampleUnion>({0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
                                             0x02, 0x03, 0x04, 0x00, 0x00, 0x01, 0x00});
  EXPECT_FALSE(unknown_64bit.has_invalid_tag());
  EXPECT_EQ(unknown_64bit.Which(), SampleUnion::Tag::kUnknown);
  EXPECT_EQ(unknown_64bit.Ordinal(), 0x100000001ull);

  // Ordinal 0xffffffff collides with Tag::Invalid and is rejected (inline and out-of-line).
  test::util::CheckDecodeFailure<SampleUnion>(kV2,
                                              {0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x01,
                                               0x02, 0x03, 0x04, 0x00, 0x00, 0x01, 0x00},
                                              {}, ZX_ERR_INVALID_ARGS);
  test::util::CheckDecodeFailure<SampleUnion>(
      kV2, {0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08},
      {}, ZX_ERR_INVALID_ARGS);
}

}  // namespace
}  // namespace fidl
