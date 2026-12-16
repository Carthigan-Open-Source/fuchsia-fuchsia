// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/testing/test-pipe-reader.h>
#include <lib/fit/defer.h>
#include <lib/zxdump/fd-writer.h>
#include <stdio.h>
#include <unistd.h>

#include <climits>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include <fbl/unique_fd.h>

#include "writer-tests.h"

namespace {

TEST(ZxdumpTests, FdWriterToFile) {
  FILE* tmpf = tmpfile();
  ASSERT_TRUE(tmpf);
  auto close_tmpf = fit::defer([tmpf]() { fclose(tmpf); });

  fbl::unique_fd tmpfd(dup(fileno(tmpf)));
  ASSERT_TRUE(tmpfd);

  zxdump::FdWriter writer(std::move(tmpfd));

  // Pump some stock test data through the writer API.
  zxdump::testing::WriterTest::WriteTestData(writer);

  // Now verify the data written to the file.
  rewind(tmpf);
  EXPECT_FALSE(ferror(tmpf));
  char buf[zxdump::testing::WriterTest::kTestData.size()];
  size_t n = fread(buf, 1, sizeof(buf), tmpf);
  EXPECT_FALSE(ferror(tmpf));
  ASSERT_LE(n, sizeof(buf));
  EXPECT_EQ(n, zxdump::testing::WriterTest::kTestData.size());
  std::string_view tmpf_contents{buf, n};
  EXPECT_EQ(tmpf_contents, zxdump::testing::WriterTest::kTestData);
}

TEST(ZxdumpTests, FdWriterToPipe) {
  elfldltl::testing::TestPipeReader reader;
  fbl::unique_fd write_pipe;
  ASSERT_NO_FATAL_FAILURE(reader.Init(write_pipe));

  {
    zxdump::FdWriter writer(std::move(write_pipe));

    // Pump some stock test data through the writer API.
    zxdump::testing::WriterTest::WriteTestData(writer);

    // The write side of the pipe is closed when the writer goes out of scope,
    // so the reader can finish.
  }

  std::string contents = std::move(reader).Finish();
  EXPECT_EQ(contents, zxdump::testing::WriterTest::kTestData);
}

TEST(ZxdumpTests, FdWriterManyFragmentsAndPartialWritev) {
  // Exceed IOV_MAX fragments with a non-power-of-two fragment size whose first
  // IOV_MAX batch exceeds 256 KiB (Linux pipe buffer and Fuchsia zx::socket
  // capacity) so both multi-batch writev and partial writev across a fragment
  // boundary are exercised.
  constexpr size_t kFragmentCount = static_cast<size_t>(IOV_MAX) + 37;
  constexpr size_t kFragmentSize = 263;
  std::vector<std::string> storage;
  storage.reserve(kFragmentCount);
  std::string expected;
  expected.reserve(kFragmentCount * kFragmentSize);
  for (size_t i = 0; i < kFragmentCount; ++i) {
    char fill = static_cast<char>('a' + (i % 26));
    std::string chunk(kFragmentSize, fill);
    chunk[0] = static_cast<char>('A' + ((i / 26) % 26));
    chunk.back() = static_cast<char>('0' + (i % 10));
    expected += chunk;
    storage.push_back(std::move(chunk));
  }

  auto write_fragments = [&](fbl::unique_fd fd) {
    zxdump::FdWriter writer(std::move(fd));
    auto accumulate = writer.AccumulateFragmentsCallback();
    size_t offset = 0;
    for (const std::string& chunk : storage) {
      auto res = accumulate(offset, std::as_bytes(std::span{chunk}));
      ASSERT_TRUE(res.is_ok()) << res.error_value();
      offset += chunk.size();
    }
    auto written = writer.WriteFragments();
    ASSERT_TRUE(written.is_ok()) << written.error_value();
    EXPECT_EQ(*written, expected.size());
  };

  // Test against a pipe (exercises both > IOV_MAX and partial writev).
  // Passing write_pipe by value closes the write end before Finish().
  {
    elfldltl::testing::TestPipeReader reader;
    fbl::unique_fd write_pipe;
    ASSERT_NO_FATAL_FAILURE(reader.Init(write_pipe));

    ASSERT_NO_FATAL_FAILURE(write_fragments(std::move(write_pipe)));

    std::string contents = std::move(reader).Finish();
    EXPECT_EQ(contents.size(), expected.size());
    EXPECT_EQ(contents, expected);
  }

  // Test against a regular file (exercises > IOV_MAX).
  {
    FILE* tmpf = tmpfile();
    ASSERT_TRUE(tmpf);
    auto close_tmpf = fit::defer([tmpf] { fclose(tmpf); });
    fbl::unique_fd tmpfd(dup(fileno(tmpf)));
    ASSERT_TRUE(tmpfd);

    ASSERT_NO_FATAL_FAILURE(write_fragments(std::move(tmpfd)));

    ASSERT_EQ(fseek(tmpf, 0, SEEK_SET), 0);
    std::string contents(expected.size(), '\0');
    ASSERT_EQ(fread(contents.data(), 1, contents.size(), tmpf), expected.size());
    EXPECT_EQ(contents, expected);
  }
}

TEST(ZxdumpTests, FdWriterLargeGapToPipe) {
  constexpr std::string_view kHead = "HEAD";
  constexpr std::string_view kTail = "TAIL";
  constexpr size_t kGap = (128 * 1024) + 13;

  elfldltl::testing::TestPipeReader reader;
  fbl::unique_fd write_pipe;
  ASSERT_NO_FATAL_FAILURE(reader.Init(write_pipe));

  {
    zxdump::FdWriter writer(std::move(write_pipe));
    auto write_cb = writer.WriteCallback();
    auto res1 = write_cb(0, std::as_bytes(std::span{kHead}));
    ASSERT_TRUE(res1.is_ok()) << res1.error_value();
    auto res2 = write_cb(kHead.size() + kGap, std::as_bytes(std::span{kTail}));
    ASSERT_TRUE(res2.is_ok()) << res2.error_value();
  }

  std::string contents = std::move(reader).Finish();
  ASSERT_EQ(contents.size(), kHead.size() + kGap + kTail.size());
  EXPECT_EQ(std::string_view(contents).substr(0, kHead.size()), kHead);
  EXPECT_EQ(std::string_view(contents).substr(kHead.size(), kGap), std::string(kGap, '\0'));
  EXPECT_EQ(std::string_view(contents).substr(kHead.size() + kGap), kTail);
}

}  // namespace
