// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_SINGLE_PREVIOUS_BOOT_LOGS_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_SINGLE_PREVIOUS_BOOT_LOGS_H_

#include <lib/async/dispatcher.h>
#include <lib/fpromise/promise.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <optional>
#include <string>

#include "src/developer/forensics/feedback/attachments/file_backed_provider.h"
#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/lib/timekeeper/clock.h"

namespace forensics::feedback {

// Collects the previous boot log from |path| and deletes it after |max_previous_boot_age_uptime|
// of uptime. Deletion is attempted in 3 different ways: proactively at construction, "proactively"
// via a delayed task (which does not advance during suspend), and lazily at snapshot generation if
// |max_previous_boot_age_uptime| has passed.
//
// If |utc_boot_difference| is set, it is carried in the attachment's metadata.
class SinglePreviousBootLogs : public FileBackedProvider {
 public:
  SinglePreviousBootLogs(async_dispatcher_t* dispatcher, timekeeper::Clock* clock,
                         zx::duration max_previous_boot_age_uptime, std::string path,
                         std::optional<zx::duration> utc_boot_difference);

  // Returns a promise, that is immediately available, to the previous boot log.
  ::fpromise::promise<AttachmentDataMap> Get(uint64_t ticket) override;

 private:
  void DeletePreviousBootLog(bool lazy);

  timekeeper::Clock* clock_;
  bool is_file_deleted_;
  std::string path_;
  std::optional<zx::time_boot> delete_previous_boot_log_at_;
  fxl::WeakPtrFactory<SinglePreviousBootLogs> weak_factory_{this};
};

}  // namespace forensics::feedback

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_SINGLE_PREVIOUS_BOOT_LOGS_H_
