// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/test/misc/cpp/fidl.h>
#include <lib/fidl/cpp/comparison.h>
#include <lib/fidl/cpp/decoder.h>

#include <cstring>
#include <new>
#include <vector>

#include <zxtest/zxtest.h>

#include "sdk/lib/fidl/hlcpp/tests/test_util.h"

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

TEST(Union, DecodeInvalidTagDirectlyLeavesStorageUntouched) {
  using test::misc::SampleUnion;

  alignas(FIDL_ALIGNMENT) uint8_t bytes[] = {
      0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,
      0x01, 0x02, 0x03, 0x04, 0x00, 0x00, 0x01, 0x00,
  };
  HLCPPIncomingBody body(BytePart(bytes, sizeof(bytes), sizeof(bytes)), HandleInfoPart());
  Decoder decoder(std::move(body));

  alignas(SampleUnion) uint8_t storage[sizeof(SampleUnion)];
  std::memset(storage, 0x5a, sizeof(storage));
  auto* fresh = new (storage) SampleUnion();
  uint8_t before[sizeof(SampleUnion)];
  std::memcpy(before, storage, sizeof(storage));

  SampleUnion::Decode(&decoder, fresh, 0);
  EXPECT_EQ(0, std::memcmp(before, storage, sizeof(storage)));
  EXPECT_TRUE(fresh->has_invalid_tag());
  EXPECT_EQ(fresh->Which(), SampleUnion::Tag::Invalid);
  EXPECT_EQ(fresh->UnknownBytes(), nullptr);
  fresh->~SampleUnion();

  SampleUnion reused_known = SampleUnion::WithI(42);
  SampleUnion::Decode(&decoder, &reused_known, 0);
  EXPECT_TRUE(reused_known.has_invalid_tag());
  EXPECT_EQ(reused_known.Which(), SampleUnion::Tag::Invalid);
  EXPECT_EQ(reused_known.UnknownBytes(), nullptr);

  SampleUnion reused_unknown;
  reused_unknown.SetUnknownData(999u, {0xaa, 0xbb, 0xcc, 0xdd});
  SampleUnion::Decode(&decoder, &reused_unknown, 0);
  EXPECT_TRUE(reused_unknown.has_invalid_tag());
  EXPECT_EQ(reused_unknown.Which(), SampleUnion::Tag::Invalid);
  EXPECT_EQ(reused_unknown.UnknownBytes(), nullptr);
}

#ifdef __Fuchsia__
TEST(Union, SetUnknownDataRejectsInvalidTag) {
  using test::misc::SampleUnion;

  // Pass an empty vector so no heap allocation happens before ZX_ASSERT traps;
  // zxtest::ASSERT_DEATH exits the crashing thread without unwinding stack frames,
  // which would otherwise leak a temporary buffer under LeakSanitizer.
  ASSERT_DEATH([]() {
    SampleUnion u;
    u.SetUnknownData(static_cast<fidl_union_tag_t>(SampleUnion::Tag::Invalid), {});
  });
}

TEST(Union, SetUnknownDataRejectsKnownTag) {
  using test::misc::SampleUnion;

  // Pass an empty vector so no heap allocation happens before ZX_ASSERT traps.
  ASSERT_DEATH([]() {
    SampleUnion u;
    u.SetUnknownData(static_cast<fidl_union_tag_t>(SampleUnion::Tag::kI), {});
  });
}
#endif  // __Fuchsia__

}  // namespace
}  // namespace fidl
