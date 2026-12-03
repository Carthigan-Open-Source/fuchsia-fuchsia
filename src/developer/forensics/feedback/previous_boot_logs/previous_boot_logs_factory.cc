// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/previous_boot_logs_factory.h"

#include <memory>

#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback/namespace_init.h"
#include "src/developer/forensics/feedback/previous_boot_logs/single_previous_boot_logs.h"
#include "src/developer/forensics/feedback_data/constants.h"

namespace forensics::feedback {

std::unique_ptr<AttachmentProvider> MakePreviousBootLogs(async_dispatcher_t* dispatcher,
                                                         timekeeper::Clock* clock,
                                                         const PersistedLogsConfig& config) {
  // TODO(https://fxbug.dev/540147629): Keep the logs compressed in /cache when the product is
  // configured to retain more than one previous boot.
  return std::make_unique<SinglePreviousBootLogs>(
      dispatcher, clock, config.max_previous_boot_age_uptime, kPreviousLogsFilePath,
      ReadPreviousBootUtcBootDifference(feedback_data::kPreviousUtcBootDifferencePath));
}

}  // namespace forensics::feedback
