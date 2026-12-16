// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/volume_image/serialization/schema.h"

#include <filesystem>
#include <fstream>
#include <iterator>
#include <streambuf>
#include <string>
#include <system_error>

#include "src/storage/volume_image/utils/path.h"

namespace storage::volume_image {

// Path to where the schema lives. Left to be injected by a compile time definition.
static constexpr char kPath[] = STORAGE_VOLUME_IMAGE_SCHEMA_PATH;

std::string GetSchema(Schema schema) {
  const char* filename = nullptr;
  switch (schema) {
    case Schema::kVolumeDescriptor:
      filename = "volume_descriptor.schema.json";
      break;
    case Schema::kAddressDescriptor:
      filename = "address_descriptor.schema.json";
      break;
    case Schema::kVolumeImage:
      filename = "volume_image.schema.json";
      break;
    case Schema::kBlobManifest:
      filename = "blob_manifest.schema.json";
      break;
    default:
      return std::string();
  }

  // Bazel host tests stage host_test_data_files() relative to the current
  // working directory (the test's runtime directory), whereas GN host tests
  // place them next to the executable.
  std::filesystem::path path = std::filesystem::path(kPath) / filename;
  std::error_code ec;
  if (!std::filesystem::exists(path, ec)) {
    path = std::filesystem::path(GetBasePath()) / kPath / filename;
  }

  std::ifstream file(path);
  return std::string(std::istreambuf_iterator<char>(file), std::istreambuf_iterator<char>());
}

}  // namespace storage::volume_image
