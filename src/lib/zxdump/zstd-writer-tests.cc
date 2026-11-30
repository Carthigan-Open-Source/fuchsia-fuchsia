// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/testing/test-pipe-reader.h>
#include <lib/fit/defer.h>
#include <lib/zxdump/zstd-writer.h>
#include <stdio.h>

#include <array>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include <fbl/unique_fd.h>

#include "test-tool-process.h"
#include "writer-tests.h"

namespace {

using namespace std::literals;

TEST(ZxdumpTests, ZstdWriterToFile) {
  // We'll verify the data written to the file by decompressing it with the
  // zstd tool and catching the output via pipe.
  zxdump::testing::TestToolProcess zstd;
  ASSERT_NO_FATAL_FAILURE(zstd.Init());

  // Set up the writer to send the compressed data to a temporary file.
  zxdump::testing::TestToolProcess::File& zstd_file =
      zstd.MakeFile("zstd-writer-test", zxdump::testing::TestToolProcess::File::kZstdSuffix);
  zxdump::ZstdWriter writer(zstd_file.CreateInput());

  // Pump some stock test data through the writer API.
  zxdump::testing::WriterTest::WriteTestData(writer);

  // Complete the compressed stream.
  auto finish = writer.Finish();
  ASSERT_TRUE(finish.is_ok()) << finish.error_value();

  // Now decompress the file onto the collected stdout.
  std::vector<std::string> args({"-dc"s, zstd_file.name()});
  ASSERT_NO_FATAL_FAILURE(zstd.Start("zstd"s, args));
  ASSERT_NO_FATAL_FAILURE(zstd.CollectStdout());
  ASSERT_NO_FATAL_FAILURE(zstd.CollectStderr());
  int exit_status;
  ASSERT_NO_FATAL_FAILURE(zstd.Finish(exit_status));
  EXPECT_EQ(exit_status, EXIT_SUCCESS);

  // The zstd tool would complain about a malformed file.
  EXPECT_EQ(zstd.collected_stderr(), "");

  // It wrote out the decompressed data, which should match what went in.
  EXPECT_EQ(zstd.collected_stdout(), zxdump::testing::WriterTest::kTestData);
}

TEST(ZxdumpTests, ZstdWriterToPipe) {
  // As above, but using the zstd tool as a filter with pipes on both ends.
  zxdump::testing::TestToolProcess zstd;
  ASSERT_NO_FATAL_FAILURE(zstd.Init());

  // Use the write side of the reader's pipe as the tool's stdout.
  elfldltl::testing::TestPipeReader reader;
  ASSERT_NO_FATAL_FAILURE(reader.Init(zstd.tool_stdout()));

  // Now start the decompressor running as a filter.
  std::vector<std::string> args({"-dc"s});
  ASSERT_NO_FATAL_FAILURE(zstd.Start("zstd"s, args));
  ASSERT_NO_FATAL_FAILURE(zstd.CollectStderr());

  {
    // Set up the writer to send the compressed data to the tool's stdin.
    zxdump::ZstdWriter writer(std::move(zstd.tool_stdin()));

    // Pump some stock test data through the writer API.
    zxdump::testing::WriterTest::WriteTestData(writer);

    // Complete the compressed stream.
    auto finish = writer.Finish();
    ASSERT_TRUE(finish.is_ok()) << finish.error_value();

    // The write side of the pipe is closed when the writer goes out of scope,
    // so the reader can finish.
  }

  // Let the decompressor finish.
  int exit_status;
  ASSERT_NO_FATAL_FAILURE(zstd.Finish(exit_status));
  EXPECT_EQ(exit_status, EXIT_SUCCESS);

  // The zstd tool would complain about a malformed stream.
  EXPECT_EQ(zstd.collected_stderr(), "");

  // It wrote out the decompressed data, which should match what went in.
  std::string contents = std::move(reader).Finish();
  EXPECT_EQ(contents, zxdump::testing::WriterTest::kTestData);
}

struct WriteChunk {
  size_t offset;
  std::string_view data;
};

void VerifyZstdWriterChunks(const char* file_prefix, std::span<const WriteChunk> chunks) {
  zxdump::testing::TestToolProcess zstd;
  ASSERT_NO_FATAL_FAILURE(zstd.Init());

  zxdump::testing::TestToolProcess::File& zstd_file =
      zstd.MakeFile(file_prefix, zxdump::testing::TestToolProcess::File::kZstdSuffix);
  zxdump::ZstdWriter writer(zstd_file.CreateInput());
  auto write_chunk = writer.WriteCallback();

  std::string expected;
  for (const auto& [offset, data] : chunks) {
    ASSERT_GE(offset, expected.size());
    expected.append(offset - expected.size(), '\0');
    expected.append(data);

    auto result = write_chunk(offset, zxdump::testing::AsBytes(data));
    ASSERT_TRUE(result.is_ok()) << result.error_value();

    auto frags_result = writer.WriteFragments();
    ASSERT_TRUE(frags_result.is_ok()) << frags_result.error_value();
    EXPECT_EQ(frags_result.value(), expected.size());
  }

  auto finish = writer.Finish();
  ASSERT_TRUE(finish.is_ok()) << finish.error_value();

  std::vector<std::string> args({"-dc"s, zstd_file.name()});
  ASSERT_NO_FATAL_FAILURE(zstd.Start("zstd"s, args));
  ASSERT_NO_FATAL_FAILURE(zstd.CollectStdout());
  ASSERT_NO_FATAL_FAILURE(zstd.CollectStderr());
  int exit_status;
  ASSERT_NO_FATAL_FAILURE(zstd.Finish(exit_status));
  EXPECT_EQ(exit_status, EXIT_SUCCESS);
  EXPECT_EQ(zstd.collected_stderr(), "");

  const std::string output = zstd.collected_stdout();
  EXPECT_EQ(output.size(), expected.size());
  EXPECT_EQ(output, expected);
}

TEST(ZxdumpTests, ZstdWriterLargeGap) {
  constexpr std::string_view kHeader = "header"sv;
  constexpr std::string_view kPage1 = "page1"sv;
  constexpr std::string_view kPage2 = "page2"sv;
  constexpr size_t kPageAlignedOffset = 4096;
  constexpr size_t kExactGap = 4096;
  static_assert(kPageAlignedOffset > kHeader.size());

  // Mirror a page-aligned PT_LOAD gap (4090 bytes, non-multiple of 32) followed
  // by an exact 4096-byte gap (exact multiple of 32).
  constexpr auto kChunks = std::to_array<WriteChunk>({
      {.offset = 0, .data = kHeader},
      {.offset = kPageAlignedOffset, .data = kPage1},
      {.offset = kPageAlignedOffset + kPage1.size() + kExactGap, .data = kPage2},
  });
  ASSERT_NO_FATAL_FAILURE(VerifyZstdWriterChunks("zstd-writer-large-gap", kChunks));
}

TEST(ZxdumpTests, ZstdWriterGapBoundaries) {
  constexpr std::array<size_t, 7> kGapSizes = {0, 1, 31, 32, 33, 64, 65};
  constexpr std::array<std::string_view, 7> kMarkers = {
      "g0"sv, "g1"sv, "g31"sv, "g32"sv, "g33"sv, "g64"sv, "g65"sv,
  };

  std::vector<WriteChunk> chunks;
  chunks.reserve(1 + kGapSizes.size());
  chunks.push_back({.offset = 0, .data = "init"sv});
  size_t offset = chunks.back().data.size();

  for (size_t i = 0; i < kGapSizes.size(); ++i) {
    offset += kGapSizes[i];
    chunks.push_back({.offset = offset, .data = kMarkers[i]});
    offset += kMarkers[i].size();
  }

  ASSERT_NO_FATAL_FAILURE(VerifyZstdWriterChunks("zstd-writer-gap-boundaries", chunks));
}

TEST(ZxdumpTests, ZstdWriterLeadingGap) {
  constexpr size_t kLeadingOffset = 65;
  constexpr std::string_view kLead = "lead"sv;
  constexpr std::string_view kMid = "mid"sv;
  constexpr std::string_view kTail = "tail"sv;
  constexpr size_t kMidOffset = kLeadingOffset + kLead.size() + 33;
  constexpr size_t kTailOffset = kMidOffset + kMid.size() + 64;

  constexpr auto kChunks = std::to_array<WriteChunk>({
      {.offset = kLeadingOffset, .data = kLead},
      {.offset = kMidOffset, .data = kMid},
      {.offset = kTailOffset, .data = kTail},
  });
  ASSERT_NO_FATAL_FAILURE(VerifyZstdWriterChunks("zstd-writer-leading-gap", kChunks));
}

}  // namespace
