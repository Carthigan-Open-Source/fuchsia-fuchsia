// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/internal/const-string.h>

#include <cstdint>
#include <limits>

#include <gtest/gtest.h>

namespace {

using namespace std::literals;
using elfldltl::internal::ToString;

using elfldltl::internal::ConstString;

constexpr ConstString kEmpty{[] { return ""s; }};
static_assert(kEmpty.empty());

constexpr ConstString kFoo{[] { return "foo"s; }};
static_assert(kFoo.size() == 3);
static_assert(std::string_view(kFoo) == "foo");
static_assert(kFoo.c_str()[3] == '\0');

constexpr ConstString kFoobar{[] { return std::string(kFoo) + "bar"; }};
static_assert(kFoobar.size() == 6);
static_assert(std::string_view(kFoobar) == "foobar");

constexpr ConstString kFoobarbaz{[] { return std::string(kFoo) + "bar" + "baz"; }};
static_assert(kFoobarbaz.size() == 9);
static_assert(std::string_view(kFoobarbaz) == "foobarbaz");

constexpr std::string_view kFooSv = kFoo;
static_assert(kFooSv == "foo");
static_assert(kFooSv.data() == kFoo.data());
static_assert(kFooSv.size() == kFoo.size());

constexpr ConstString kInt8Min{[] { return ToString(std::numeric_limits<int8_t>::min()); }};
static_assert(kInt8Min == std::string_view("-128"));
constexpr ConstString kInt8NegOne{[] { return ToString(int8_t{-1}); }};
static_assert(kInt8NegOne == std::string_view("-1"));
constexpr ConstString kInt16Min{[] { return ToString(std::numeric_limits<int16_t>::min()); }};
static_assert(kInt16Min == std::string_view("-32768"));
constexpr ConstString kInt16NegOne{[] { return ToString(int16_t{-1}); }};
static_assert(kInt16NegOne == std::string_view("-1"));
constexpr ConstString kInt32Min{[] { return ToString(std::numeric_limits<int32_t>::min()); }};
static_assert(kInt32Min == std::string_view("-2147483648"));
constexpr ConstString kInt64Min{[] { return ToString(std::numeric_limits<int64_t>::min()); }};
static_assert(kInt64Min == std::string_view("-9223372036854775808"));
constexpr ConstString kUint8Max{[] { return ToString(std::numeric_limits<uint8_t>::max()); }};
static_assert(kUint8Max == std::string_view("255"));
constexpr ConstString kAltHex{[] { return ToString(0xf, 16, true); }};
static_assert(kAltHex == std::string_view("0xf"));
constexpr ConstString kNegAltHex{[] { return ToString(-16, 16, true); }};
static_assert(kNegAltHex == std::string_view("-0x10"));
constexpr ConstString kNegAltOct{[] { return ToString(-8, 8, true); }};
static_assert(kNegAltOct == std::string_view("-010"));

constexpr ConstString kFromSv{[] { return "bar"sv; }};
static_assert(kFromSv == "bar");
static_assert(kFromSv.c_str()[3] == '\0');

TEST(ElfldltlInternalTests, ConstString) {
  EXPECT_EQ(std::string_view(kFoo), "foo");
  EXPECT_STREQ(kFoo.c_str(), "foo");
  EXPECT_EQ(std::string_view(kFoobar), "foobar");
  EXPECT_EQ(std::string_view(kFoobarbaz), "foobarbaz");
  EXPECT_EQ(kFooSv, "foo");
  EXPECT_STREQ(kFromSv.c_str(), "bar");
}

}  // namespace
