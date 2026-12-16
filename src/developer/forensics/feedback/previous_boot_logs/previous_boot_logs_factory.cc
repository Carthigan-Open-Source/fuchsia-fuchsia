// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/previous_boot_logs_factory.h"

#include <memory>

#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback/namespace_init.h"
#include "src/developer/forensics/feedback/previous_boot_logs/multi_previous_boot_logs.h"
#include "src/developer/forensics/feedback/previous_boot_logs/single_previous_boot_logs.h"
#include "src/developer/forensics/feedback_data/constants.h"

namespace forensics::feedback {

std::unique_ptr<AttachmentProvider> MakePreviousBootLogs(async_dispatcher_t* dispatcher,
                                                         timekeeper::Clock* clock,
                                                         const PersistedLogsConfig& config) {
  if (!UsesMultiPreviousBootLogs(config.max_previous_boots)) {
    return std::make_unique<SinglePreviousBootLogs>(
        dispatcher, clock, kMaxPreviousBootAgeUptime, kPreviousLogsFilePath,
        ReadPreviousBootUtcBootDifference(feedback_data::kPreviousUtcBootDifferencePath));
  }

  return std::make_unique<MultiPreviousBootLogs>(dispatcher, clock, config.total_size,
                                                 config.max_previous_boots,
                                                 kMaxPreviousBootAgeUptime, kPreviousLogsDir);
}

}  // namespace forensics::feedback
