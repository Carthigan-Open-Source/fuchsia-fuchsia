// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zxdump/buffer.h>
#include <lib/zxdump/types.h>

#include <cerrno>
#include <cstdio>
#include <sstream>
#include <string_view>

#include <gtest/gtest.h>

#include "dump-file.h"
#include "test-file.h"

namespace {

TEST(ZxdumpTests, OstreamErrorFormat) {
#ifdef __Fuchsia__
  constexpr std::string_view inval_str = "ZX_ERR_INVALID_ARGS";
#else  // status_string() is not available on host.
  std::string inval_str = std::string("error ") + std::to_string(ZX_ERR_INVALID_ARGS);
#endif

  const zxdump::Error e = {.op_ = "foo", .status_ = ZX_ERR_INVALID_ARGS};
#ifdef __Fuchsia__
  EXPECT_EQ(e.status_string(), inval_str);
#endif

  const std::string expected = std::string("foo: ") + std::string(inval_str);
  std::stringstream s;
  s << e;
  EXPECT_EQ(s.str(), expected);
}

TEST(ZxdumpTests, OstreamFdErrorFormat) {
  {
    constexpr zxdump::FdError e = {.op_ = "foo"};
    EXPECT_EQ(e.error_string(), strerror(0));

    std::stringstream s;
    s << e;
    EXPECT_EQ(s.str(), "foo");
  }
  {
    constexpr zxdump::FdError e = {.op_ = "foo", .error_ = EINVAL};
    EXPECT_EQ(e.error_string(), strerror(EINVAL));

    std::string foo_einval = std::string("foo: ") + strerror(EINVAL);
    std::stringstream s;
    s << e;
    EXPECT_EQ(s.str(), foo_einval);
  }
}

TEST(ZxdumpTests, FdErrorComparison) {
  constexpr zxdump::FdError a = {.op_ = "open", .error_ = ENOENT};
  constexpr zxdump::FdError b = {.op_ = "open", .error_ = ENOENT};
  constexpr zxdump::FdError c = {.op_ = "read", .error_ = EIO};
  static_assert(a == b);
  static_assert(a != c);
  static_assert(a < c);
  EXPECT_EQ(a, b);
  EXPECT_NE(a, c);
  EXPECT_LT(a, c);
}

TEST(ZxdumpTests, StringBufferConvertAndReinterpret) {
  constexpr std::string_view kPayload = "hello zxdump";
  zxdump::testing::TestFile file;
  ASSERT_EQ(fwrite(kPayload.data(), 1, kPayload.size(), file.stdio()), kPayload.size());
  ASSERT_EQ(fflush(file.stdio()), 0);

  auto opened = zxdump::internal::DumpFile::Open(file.RewoundFd(), /*try_mmap=*/false);
  ASSERT_TRUE(opened.is_ok()) << opened.error_value();
  auto mem = (*opened)->ReadMemory({.offset = 0, .size = kPayload.size()});
  ASSERT_TRUE(mem.is_ok()) << mem.error_value();

  zxdump::StringBuffer<char> str_buf = std::move(*mem).Reinterpret<char, std::string_view>();
  EXPECT_EQ(*str_buf, kPayload);

  // Converting move from StringBuffer<char> (std::string_view) to Buffer<char> (std::span).
  zxdump::Buffer<char> span_buf = std::move(str_buf);
  EXPECT_TRUE(str_buf->empty());  // NOLINT(bugprone-use-after-move)
  EXPECT_EQ(std::string_view(span_buf->data(), span_buf->size()), kPayload);

  // Reinterpret from StringBuffer<char> back to Buffer<std::byte>.
  zxdump::StringBuffer<char> str_buf2 = std::move(span_buf).Reinterpret<char, std::string_view>();
  EXPECT_EQ(*str_buf2, kPayload);
  zxdump::Buffer<std::byte> byte_buf =
      std::move(str_buf2).Reinterpret<std::byte, zxdump::ByteView>();
  EXPECT_TRUE(str_buf2->empty());  // NOLINT(bugprone-use-after-move)
  EXPECT_EQ(byte_buf->size(), kPayload.size());
}

}  // namespace
