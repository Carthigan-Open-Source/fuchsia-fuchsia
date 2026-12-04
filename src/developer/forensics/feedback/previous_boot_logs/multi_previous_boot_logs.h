// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_MULTI_PREVIOUS_BOOT_LOGS_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_MULTI_PREVIOUS_BOOT_LOGS_H_

#include <lib/async/cpp/task.h>
#include <lib/async/dispatcher.h>
#include <lib/fpromise/promise.h>
#include <lib/zx/time.h>

#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

#include "src/developer/forensics/feedback/attachments/provider.h"
#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback/previous_boot_logs/boot_info.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/developer/forensics/utils/storage_size.h"
#include "src/lib/timekeeper/clock.h"

namespace forensics::feedback {

// Keeps the logs and startup annotations from previous boots in |previous_logs_dir|. Up to
// |max_previous_boots| are retained.
class MultiPreviousBootLogs : public AttachmentProvider {
 public:
  MultiPreviousBootLogs(async_dispatcher_t* dispatcher, timekeeper::Clock* clock,
                        StorageSize persisted_logs_total_size, size_t max_previous_boots,
                        zx::duration max_previous_boot_age_uptime, std::string previous_logs_dir);

  AttachmentKeys GetKeys() const override;

  ::fpromise::promise<AttachmentDataMap> Get(uint64_t ticket) override;

  void ForceCompletion(uint64_t ticket, Error error) override;

 private:
  struct RetainedBoot {
    std::string dir;
    BootInfo info;
    zx::time_boot expires_at;
  };

  // Deletes previous boot directories that have expired or become invalid. If a boot is deleted,
  // all older boots are deleted as well. This is done because the older boots are either also
  // invalid or their validity can't be verified.
  //
  // A boot is invalid or expired if any of the following are true:
  // - has a missing or corrupt boot_info.json
  // - exceeds |max_previous_boots_|
  // - has an unknown age
  // - has an accumulated age >= |max_previous_boot_age_uptime_|
  //
  // The oldest remaining boot directories will be deleted if they have no log files left.
  // Returns the surviving boots ordered newest-first.
  std::vector<RetainedBoot> Prune(zx::time_boot now);

  // Prunes expired boots and schedules |expiry_task_| for the earliest surviving boot.
  void PruneAndScheduleNextExpiry();

  async_dispatcher_t* dispatcher_;
  timekeeper::Clock* clock_;
  const StorageSize persisted_logs_total_size_;
  const size_t max_previous_boots_;
  const zx::duration max_previous_boot_age_uptime_;
  std::string previous_logs_dir_;

  async::TaskClosureMethod<MultiPreviousBootLogs,
                           &MultiPreviousBootLogs::PruneAndScheduleNextExpiry>
      expiry_task_{this};
};

}  // namespace forensics::feedback

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_PREVIOUS_BOOT_LOGS_MULTI_PREVIOUS_BOOT_LOGS_H_
