// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/multi_previous_boot_logs.h"

#include <lib/async/cpp/task.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback/previous_boot_logs/boot_info.h"
#include "src/developer/forensics/utils/numbered_entries.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"

namespace forensics::feedback {
namespace {

std::optional<BootInfo> ReadBootInfo(const std::string& boot_dir) {
  std::string json;
  const std::string path = files::JoinPath(boot_dir, kBootInfoFilename);
  if (!files::ReadFileToString(path, &json)) {
    return std::nullopt;
  }

  return BootInfo::FromJson(json);
}

bool DeleteBootDir(const std::string& dir) {
  // Retry once in case system_log_recorder concurrently unlinked an evicted chunk file inside
  // |dir|, which causes files::DeletePath() to fail mid-traversal.
  if (!files::DeletePath(dir, /*recursive=*/true) && !files::DeletePath(dir, /*recursive=*/true)) {
    FX_LOGS(WARNING) << "Failed to delete previous boot directory: " << dir;
    return false;
  }
  return true;
}

}  // namespace

MultiPreviousBootLogs::MultiPreviousBootLogs(async_dispatcher_t* dispatcher,
                                             timekeeper::Clock* clock,
                                             const size_t max_previous_boots,
                                             const zx::duration max_previous_boot_age_uptime,
                                             std::string previous_logs_dir)
    : dispatcher_(dispatcher),
      clock_(clock),
      max_previous_boots_(max_previous_boots),
      max_previous_boot_age_uptime_(max_previous_boot_age_uptime),
      previous_logs_dir_(std::move(previous_logs_dir)) {
  PruneAndScheduleNextExpiry();
}

AttachmentKeys MultiPreviousBootLogs::GetKeys() const {
  // TODO(https://fxbug.dev/540147629): return keys for the retained boots' logs and annotations.
  return {};
}

::fpromise::promise<AttachmentDataMap> MultiPreviousBootLogs::Get(const uint64_t ticket) {
  Prune(clock_->BootNow());
  // TODO(https://fxbug.dev/540147629): collect logs and startup annotations for the retained boots.
  return ::fpromise::make_ok_promise(AttachmentDataMap{});
}

void MultiPreviousBootLogs::ForceCompletion(const uint64_t ticket, const Error error) {}

std::vector<MultiPreviousBootLogs::RetainedBoot> MultiPreviousBootLogs::Prune(
    const zx::time_boot now) {
  std::vector<uint64_t> seqs = GetNumberedEntries(previous_logs_dir_, EntryType::kDirectory);

  // GetNumberedEntries returns sequence numbers oldest-first; reverse so we walk newest-first to
  // keep the most recent boots and accumulate prior-boot uptime as we go.
  std::ranges::reverse(seqs);

  zx::duration prior_uptime_sum = zx::sec(0);
  std::vector<RetainedBoot> boots;

  for (const uint64_t seq : seqs) {
    if (boots.size() >= max_previous_boots_) {
      break;
    }

    const zx::time_boot expires_at =
        zx::time_boot(0) + (max_previous_boot_age_uptime_ - prior_uptime_sum);
    if (now >= expires_at) {
      break;
    }

    std::string dir = files::JoinPath(previous_logs_dir_, std::to_string(seq));
    const std::optional<BootInfo> info = ReadBootInfo(dir);
    if (!info.has_value()) {
      // A missing or corrupt boot_info.json means this boot is invalid (e.g. incomplete rotation),
      // and without its uptime we can't verify the age of older boots either, so discard this boot
      // and all older boots.
      break;
    }

    boots.push_back(RetainedBoot{
        .dir = std::move(dir),
        .expires_at = expires_at,
    });

    if (!info->uptime.has_value() || *info->uptime < zx::sec(0)) {
      // This boot's own age is known, so keep it, but without its valid uptime we can't verify the
      // age of any older boots; assume all older boots are invalid.
      break;
    }
    prior_uptime_sum += *info->uptime;
  }

  // Delete oldest-to-newest so an invalid or expired newer boot stays on disk as a barrier if
  // deleting an older boot fails or power is lost mid-prune.
  bool deleted_all_invalid = true;
  for (size_t i = seqs.size(); i > boots.size(); --i) {
    if (!DeleteBootDir(files::JoinPath(previous_logs_dir_, std::to_string(seqs[i - 1])))) {
      deleted_all_invalid = false;
      break;
    }
  }

  // Walk the remaining boots oldest -> newest and delete the oldest boot directories if they have
  // no log files left. A log-less boot in the middle must stay so its boot_info.json uptime keeps
  // the age chain intact for older boots that still have logs.
  if (deleted_all_invalid) {
    while (!boots.empty() && GetNumberedEntries(boots.back().dir, EntryType::kFile).empty()) {
      if (!DeleteBootDir(boots.back().dir)) {
        break;
      }
      boots.pop_back();
    }
  }

  return boots;
}

void MultiPreviousBootLogs::PruneAndScheduleNextExpiry() {
  const zx::time_boot now = clock_->BootNow();
  const std::vector<RetainedBoot> boots = Prune(now);
  if (boots.empty()) {
    return;
  }

  // |boots| is ordered newest-first with non-increasing expiry deadlines, so the oldest boot
  // (boots.back()) always expires first (strictly after |now|).
  expiry_task_.PostDelayed(dispatcher_, boots.back().expires_at - now);
}

}  // namespace forensics::feedback
