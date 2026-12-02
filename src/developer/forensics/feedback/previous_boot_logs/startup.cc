// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/startup.h"

#include <errno.h>
#include <lib/syslog/cpp/macros.h>
#include <stdio.h>
#include <string.h>

#include <optional>
#include <set>
#include <string>

#include "src/developer/forensics/feedback/annotations/constants.h"
#include "src/developer/forensics/feedback/annotations/encode.h"
#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback/namespace_init.h"
#include "src/developer/forensics/feedback/previous_boot_logs/boot_info.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/log_files.h"
#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"

namespace forensics::feedback {
namespace {

std::optional<std::string> PreviousBootId(const Annotations& startup_annotations) {
  const auto it = startup_annotations.find(kSystemBootIdPreviousKey);
  if (it == startup_annotations.end() || !it->second.HasValue() || it->second.Value().empty()) {
    return std::nullopt;
  }

  return it->second.Value();
}

bool Rotate(const MultiBootStartupPaths& paths, const BootInfo& info) {
  if (!files::CreateDirectory(paths.previous_logs_dir)) {
    FX_LOGS(ERROR) << "Failed to create previous boot logs directory: " << paths.previous_logs_dir;
    return false;
  }

  const std::string next_boot_dir =
      feedback_data::system_log_recorder::NextPreviousBootDir(paths.previous_logs_dir);

  if (files::IsDirectory(paths.current_logs_dir)) {
    if (rename(paths.current_logs_dir.c_str(), next_boot_dir.c_str()) != 0) {
      FX_LOGS(ERROR) << "Failed to rename " << paths.current_logs_dir << " to " << next_boot_dir
                     << ": " << strerror(errno);
      return false;
    }
  } else if (!files::CreateDirectory(next_boot_dir)) {
    FX_LOGS(ERROR) << "Failed to create empty boot directory: " << next_boot_dir;
    return false;
  }

  const std::string boot_info_path = files::JoinPath(next_boot_dir, kBootInfoFilename);
  if (!files::WriteFile(boot_info_path, info.ToJson())) {
    FX_LOGS(ERROR) << "Failed to write boot info to: " << boot_info_path;
  }

  return true;
}

void WriteStartupAnnotations(const Annotations& startup_annotations,
                             const std::set<std::string>& default_annotations,
                             const std::set<std::string>& excluded_annotations,
                             const std::string& dir) {
  if (!files::CreateDirectory(dir)) {
    FX_LOGS(ERROR) << "Failed to create directory " << dir;
    return;
  }

  Annotations allowed_annotations;
  for (const auto& [key, value] : startup_annotations) {
    if (default_annotations.contains(key) && !excluded_annotations.contains(key)) {
      allowed_annotations.emplace(key, value);
    }
  }

  const std::string path = files::JoinPath(dir, feedback_data::kAttachmentAnnotations);
  if (!files::WriteFile(path, Encode<std::string>(allowed_annotations))) {
    FX_LOGS(ERROR) << "Failed to write startup annotations to " << path;
  }
}

}  // namespace

void PrepareSinglePreviousBootLogs(cobalt::Logger* cobalt, const StorageSize total_size,
                                   const SingleBootStartupPaths& paths) {
  CreatePreviousLogsFile(cobalt, total_size, paths.current_logs_dir, paths.previous_logs_file);

  // If the previous boot had multi-boot enabled, |paths.current_logs_dir| contains its
  // annotations.json. CreatePreviousLogsFile only deletes |paths.current_logs_dir| after decoding
  // and writing logs successfully. Delete any leftover annotations file so it isn't paired with a
  // later boot's logs if multi-boot persistence is re-enabled.
  const std::string annotations_path =
      files::JoinPath(paths.current_logs_dir, feedback_data::kAttachmentAnnotations);
  if (!files::DeletePath(annotations_path, /*recursive=*/false)) {
    FX_LOGS(ERROR) << "Failed to delete " << annotations_path;
  }

  if (!files::DeletePath(paths.previous_logs_dir, /*recursive=*/true)) {
    FX_LOGS(ERROR) << "Failed to delete " << paths.previous_logs_dir;
  }
}

void PrepareMultiPreviousBootLogs(const std::optional<zx::duration> previous_boot_uptime,
                                  const Annotations& current_startup_annotations,
                                  const std::set<std::string>& default_annotations,
                                  const std::set<std::string>& excluded_annotations,
                                  const MultiBootStartupPaths& paths) {
  const BootInfo previous_boot_info{
      .boot_id = PreviousBootId(current_startup_annotations),
      .uptime = previous_boot_uptime,
      .utc_boot_difference = ReadPreviousBootUtcBootDifference(paths.previous_utc_boot_difference),
  };
  if (!Rotate(paths, previous_boot_info)) {
    // Without an entry recording the previous boot's uptime, older boots could outlive the
    // retention limit. Clear both directories so stale logs aren't misread as a current-boot
    // restart by the log recorder.
    if (!files::DeletePath(paths.previous_logs_dir, /*recursive=*/true)) {
      FX_LOGS(ERROR) << "Failed to delete " << paths.previous_logs_dir;
    }
    if (!files::DeletePath(paths.current_logs_dir, /*recursive=*/true)) {
      FX_LOGS(ERROR) << "Failed to delete " << paths.current_logs_dir;
      return;
    }
  }

  WriteStartupAnnotations(current_startup_annotations, default_annotations, excluded_annotations,
                          paths.current_logs_dir);
}

}  // namespace forensics::feedback
