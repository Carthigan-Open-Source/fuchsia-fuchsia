// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_STARTUP_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_STARTUP_H_

#include <lib/zx/time.h>

#include <optional>
#include <set>
#include <string>

#include "src/developer/forensics/feedback/annotations/types.h"
#include "src/developer/forensics/utils/cobalt/logger.h"
#include "src/developer/forensics/utils/storage_size.h"

namespace forensics::feedback {

struct SingleBootStartupPaths {
  std::string current_logs_dir;
  std::string previous_logs_dir;
  std::string previous_logs_file;
};

struct MultiBootStartupPaths {
  std::string current_logs_dir;
  std::string previous_logs_dir;
  std::string previous_utc_boot_difference;
};

// Decodes the previous boot's logs into |paths.previous_logs_file| and deletes any leftover
// multi-boot state.
void PrepareSinglePreviousBootLogs(cobalt::Logger* cobalt, StorageSize total_size,
                                   const SingleBootStartupPaths& paths);

// Renames |paths.current_logs_dir| into |paths.previous_logs_dir|/<seq> and writes boot_info.json
// alongside those logs. Then writes allowed entries from |current_startup_annotations| to
// |paths.current_logs_dir|/annotations.json for the next boot. An entry is allowed if it is in
// |default_annotations| and not in |excluded_annotations|.
//
// If rotation fails, deletes both |paths.previous_logs_dir| and |paths.current_logs_dir| so older
// boots cannot outlive retention limits and stale logs are not treated as a current-boot restart.
void PrepareMultiPreviousBootLogs(std::optional<zx::duration> previous_boot_uptime,
                                  const Annotations& current_startup_annotations,
                                  const std::set<std::string>& default_annotations,
                                  const std::set<std::string>& excluded_annotations,
                                  const MultiBootStartupPaths& paths);

}  // namespace forensics::feedback

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_STARTUP_H_
