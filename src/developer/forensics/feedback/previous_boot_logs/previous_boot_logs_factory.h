// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_PREVIOUS_BOOT_LOGS_FACTORY_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_PREVIOUS_BOOT_LOGS_FACTORY_H_

#include <lib/async/dispatcher.h>

#include <memory>

#include "src/developer/forensics/feedback/attachments/provider.h"
#include "src/developer/forensics/feedback/config.h"
#include "src/lib/timekeeper/clock.h"

namespace forensics::feedback {

// Creates the AttachmentProvider that owns the system logs Feedback keeps from prior boots.
//
// Callers don't need to know how many previous boots are retained:
//  * with one, the previous boot's logs are served from a single file in /tmp.
//  * with more, the previous boots' logs and startup annotations are served from per-boot
//    directories in /cache.
std::unique_ptr<AttachmentProvider> MakePreviousBootLogs(async_dispatcher_t* dispatcher,
                                                         timekeeper::Clock* clock,
                                                         const PersistedLogsConfig& config);

}  // namespace forensics::feedback

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_PREVIOUS_BOOT_LOGS_FACTORY_H_
