// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/utils/archive.h"

#include <fidl/fuchsia.mem/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>

#include <map>
#include <string>
#include <vector>

#include <contrib/minizip/unzip.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/lib/files/file.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/fsl/vmo/file.h"
#include "src/lib/fsl/vmo/sized_vmo.h"
#include "src/lib/fsl/vmo/vector.h"

namespace forensics {
namespace {

using fuchsia_mem::Buffer;
using testing::Pair;
using testing::UnorderedElementsAreArray;

constexpr char kPlainTextFilename[] = "filename.txt";
constexpr char kJsonFilename[] = "filename.json";
constexpr char kXmlFilename[] = "filename.xml";
constexpr char kPlainTextFileContent[] = "plain text content";
constexpr char kJsonFileContent[] = R"({
  "key": "json content"
})";
constexpr char kXmlFileContent[] = "<tag>xml content</tag>";

// This corresponds to the content of resources/test_data.zip
const std::map<std::string, std::string> kAttachments = {
    {kPlainTextFilename, kPlainTextFileContent},
    {kJsonFilename, kJsonFileContent},
    {kXmlFilename, kXmlFileContent},
};

TEST(ArchiveTest, Archive) {
  fsl::SizedVmo archive;
  ASSERT_TRUE(Archive(kAttachments, &archive));
  ASSERT_GT(archive.size(), 0u);

  fsl::SizedVmo expected_vmo;
  ASSERT_TRUE(fsl::VmoFromFilename("/pkg/data/test_data.zip", &expected_vmo));
  std::vector<uint8_t> expected_bytes;
  ASSERT_TRUE(fsl::VectorFromVmo(expected_vmo, &expected_bytes));
  std::vector<uint8_t> actual_bytes;
  ASSERT_TRUE(fsl::VectorFromVmo(archive, &actual_bytes));
  EXPECT_EQ(actual_bytes, expected_bytes);
}

TEST(ArchiveTest, Unpack) {
  fsl::SizedVmo vmo;
  ASSERT_TRUE(fsl::VmoFromFilename("/pkg/data/test_data.zip", &vmo));
  Buffer archive = std::move(vmo).ToNaturalTransport();

  std::map<std::string, std::string> unpacked_attachments;
  ASSERT_TRUE(Unpack(archive, &unpacked_attachments));
  EXPECT_THAT(unpacked_attachments, UnorderedElementsAreArray({
                                        Pair(kPlainTextFilename, kPlainTextFileContent),
                                        Pair(kJsonFilename, kJsonFileContent),
                                        Pair(kXmlFilename, kXmlFileContent),
                                    }));
}

TEST(ArchiveTest, UnpackArchive) {
  fsl::SizedVmo archive;
  ASSERT_TRUE(Archive(kAttachments, &archive));

  std::map<std::string, std::string> unpacked_attachments;
  ASSERT_TRUE(Unpack(std::move(archive).ToNaturalTransport(), &unpacked_attachments));
  EXPECT_EQ(unpacked_attachments, kAttachments);
}

uLong GetZipCompressionMethod(const fsl::SizedVmo& archive, const std::string& filename) {
  std::vector<uint8_t> bytes;
  FX_CHECK(fsl::VectorFromVmo(archive, &bytes));

  files::ScopedTempDir tmp_dir;
  std::string archive_path;
  FX_CHECK(tmp_dir.NewTempFile(&archive_path));
  FX_CHECK(
      files::WriteFile(archive_path, reinterpret_cast<const char*>(bytes.data()), bytes.size()));

  unzFile uf = unzOpen64(archive_path.c_str());
  FX_CHECK(uf != nullptr);
  FX_CHECK(unzLocateFile(uf, filename.c_str(), /*iCaseSensitivity=*/1) == UNZ_OK);

  unz_file_info64 file_info;
  FX_CHECK(unzGetCurrentFileInfo64(uf, &file_info, nullptr, 0, nullptr, 0, nullptr, 0) == UNZ_OK);
  FX_CHECK(unzClose(uf) == UNZ_OK);
  return file_info.compression_method;
}

TEST(ArchiveTest, UncompressedFilesUseZipStoreMode) {
  const std::string compressible_text(4096, 'A');
  const std::string stored_content(4096, 'Z');
  const std::map<std::string, std::string> files = {
      {"compressed.txt", compressible_text},
      {"stored.zst", stored_content},
  };

  fsl::SizedVmo archive;
  std::map<std::string, ArchiveFileStats> stats;
  ASSERT_TRUE(Archive(files, &archive, &stats, /*allowed_uncompressed_files=*/{"stored.zst"}));

  EXPECT_EQ(stats.at("compressed.txt").raw_bytes, compressible_text.size());
  EXPECT_LT(stats.at("compressed.txt").compressed_bytes, compressible_text.size() / 2);
  EXPECT_EQ(stats.at("stored.zst").raw_bytes, stored_content.size());
  EXPECT_GE(stats.at("stored.zst").compressed_bytes, stored_content.size());

  // ZIP compression method 0 is STORE.
  EXPECT_EQ(GetZipCompressionMethod(archive, "stored.zst"), 0ul);
  EXPECT_EQ(GetZipCompressionMethod(archive, "compressed.txt"), static_cast<uLong>(Z_DEFLATED));

  std::map<std::string, std::string> unpacked;
  ASSERT_TRUE(Unpack(std::move(archive).ToNaturalTransport(), &unpacked));
  EXPECT_EQ(unpacked, files);
}

}  // namespace
}  // namespace forensics
