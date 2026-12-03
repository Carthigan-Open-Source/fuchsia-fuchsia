// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/single_previous_boot_logs.h"

#include <lib/async/cpp/task.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>

#include <cstdint>
#include <format>
#include <utility>

#include "src/developer/forensics/feedback_data/constants.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"

namespace forensics::feedback {

SinglePreviousBootLogs::SinglePreviousBootLogs(
    async_dispatcher_t* dispatcher, timekeeper::Clock* clock,
    const zx::duration max_previous_boot_age_uptime, std::string path,
    const std::optional<zx::duration> utc_boot_difference)
    : FileBackedProvider(feedback_data::kAttachmentLogSystemPrevious, path,
                         /*warn_if_unavailable=*/true,
                         AttachmentMetadata{.utc_boot_difference = utc_boot_difference}),
      clock_(clock),
      is_file_deleted_(false),
      path_(std::move(path)),
      delete_previous_boot_log_at_(std::nullopt) {
  if (!files::IsFile(path_)) {
    return;
  }

  delete_previous_boot_log_at_ = zx::time_boot(0) + max_previous_boot_age_uptime;
  const zx::time_boot now = clock_->BootNow();
  if (now >= *delete_previous_boot_log_at_) {
    DeletePreviousBootLog(/*lazy=*/false);
    return;
  }

  // The previous boot logs will eventually be lazily deleted, but we should still try to
  // proactively delete them to save space.
  fxl::WeakPtr<SinglePreviousBootLogs> self = weak_factory_.GetWeakPtr();
  async::PostDelayedTask(
      dispatcher,
      [self] {
        if (self) {
          self->DeletePreviousBootLog(/*lazy=*/false);
        }
      },
      // Delayed tasks run on the monotonic clock, so account for elapsed boot uptime at scheduling
      // time; any later suspend is caught lazily by Get().
      *delete_previous_boot_log_at_ - now);
}

::fpromise::promise<AttachmentDataMap> SinglePreviousBootLogs::Get(const uint64_t ticket) {
  // Lazily check if the previous boot log should be deleted because we have no easy way to schedule
  // async work based on the boot clock.
  if (!is_file_deleted_ && delete_previous_boot_log_at_.has_value() &&
      (clock_->BootNow() >= *delete_previous_boot_log_at_)) {
    DeletePreviousBootLog(/*lazy=*/true);
  }

  if (is_file_deleted_) {
    return fpromise::make_ok_promise(MakeAttachmentDataMap(
        feedback_data::kAttachmentLogSystemPrevious, AttachmentData(Error::kCustom)));
  }

  return FileBackedProvider::Get(ticket);
}

void SinglePreviousBootLogs::DeletePreviousBootLog(const bool lazy) {
  if (is_file_deleted_) {
    return;
  }

  FX_CHECK(delete_previous_boot_log_at_.has_value());
  const int64_t max_age_hours = (*delete_previous_boot_log_at_ - zx::time_boot(0)).to_hours();
  FX_LOGS(INFO) << std::format("{} previous boot logs after {} {} of uptime",
                               lazy ? "Lazily deleting" : "Deleting", max_age_hours,
                               max_age_hours == 1 ? "hour" : "hours");
  is_file_deleted_ = true;
  if (!files::DeletePath(path_, /*recursive=*/false)) {
    FX_LOGS(WARNING) << "Failed to delete previous boot logs at " << path_;
  }
}

}  // namespace forensics::feedback
