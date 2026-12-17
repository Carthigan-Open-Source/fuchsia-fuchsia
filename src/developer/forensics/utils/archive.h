// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_UTILS_ARCHIVE_H_
#define SRC_DEVELOPER_FORENSICS_UTILS_ARCHIVE_H_

#include <fidl/fuchsia.mem/cpp/fidl.h>

#include <map>
#include <set>
#include <string>

#include "src/lib/fsl/vmo/sized_vmo.h"

namespace forensics {

struct ArchiveFileStats {
  size_t raw_bytes;
  size_t compressed_bytes;
};

// Bundles filenames and contents into a ZIP archive using DEFLATE by default.
// Entries in `allowed_uncompressed_files` use ZIP STORE mode instead.
bool Archive(const std::map<std::string, std::string>& files, fsl::SizedVmo* archive,
             std::map<std::string, ArchiveFileStats>* file_to_size_stats = nullptr,
             const std::set<std::string>& allowed_uncompressed_files = {});

// Unpack a ZIP archive into a map of filenames to string content.
bool Unpack(const fuchsia_mem::Buffer& archive, std::map<std::string, std::string>* files);

}  // namespace forensics

#endif  // SRC_DEVELOPER_FORENSICS_UTILS_ARCHIVE_H_
