// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/multi_previous_boot_logs.h"

#include <lib/async/cpp/task.h>
#include <lib/fit/result.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>

#include <cstddef>
#include <cstdint>
#include <format>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include <rapidjson/document.h>

#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/encoding/production_encoding.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/log_files.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/reader.h"
#include "src/developer/forensics/utils/storage_size.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"

namespace forensics::feedback {

using feedback_data::system_log_recorder::Concatenate;
using feedback_data::system_log_recorder::ConcatenateResult;
using feedback_data::system_log_recorder::GetPreviousBootDirs;
using feedback_data::system_log_recorder::HasLogFiles;
using feedback_data::system_log_recorder::LogOrder;
using feedback_data::system_log_recorder::ProductionDecoder;
using feedback_data::system_log_recorder::ReaderError;

namespace {

// Persisted system logs typically decompress to roughly 8x-10x their compressed size.
// Preallocating 10x avoids most buffer reallocations during decoding without over-reserving.
constexpr uint64_t kPreallocationMultiplier = 10;

std::string PreviousBootLogAttachmentKey(const size_t index) {
  FX_CHECK(index >= 1);
  if (index == 1) {
    return feedback_data::kAttachmentLogSystemPrevious;
  }
  return std::format("log.system.previous_boot_{}.txt", index);
}

std::string PreviousBootAnnotationsAttachmentKey(const size_t index) {
  FX_CHECK(index >= 1);
  if (index == 1) {
    return feedback_data::kAttachmentAnnotationsPreviousBoot;
  }
  return std::format("annotations.previous_boot_{}.json", index);
}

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

AttachmentData ReadBootLogs(const std::string& boot_dir, const BootInfo& info,
                            const StorageSize persisted_logs_total_size) {
  if (!HasLogFiles(boot_dir)) {
    return AttachmentData(Error::kMissingValue);
  }

  const StorageSize preallocation_hint = persisted_logs_total_size * kPreallocationMultiplier;

  // ProductionDecoder decodes one chunk file per Decode() call, so size its per-call output buffer
  // from the chunk file size limit rather than the full budget.
  const StorageSize decoder_preallocation_hint = kPersistedLogsFileSize * kPreallocationMultiplier;
  ProductionDecoder decoder(decoder_preallocation_hint.ToBytes());
  fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(boot_dir, preallocation_hint, &decoder);
  if (result.is_error()) {
    return AttachmentData(Error::kFileReadFailure);
  }

  if (result->logs.empty()) {
    return AttachmentData(Error::kMissingValue);
  }

  return AttachmentData(std::move(result->logs),
                        AttachmentMetadata{
                            .utc_boot_difference = info.utc_boot_difference,
                            .boot_id = info.boot_id,
                        });
}

AttachmentData ReadBootAnnotations(const std::string& boot_dir) {
  const std::string path = files::JoinPath(boot_dir, feedback_data::kAttachmentAnnotations);
  if (!files::IsFile(path)) {
    return AttachmentData(Error::kMissingValue);
  }

  std::string content;
  if (!files::ReadFileToString(path, &content)) {
    FX_LOGS(WARNING) << "Failed to read previous boot annotations file: " << path;
    return AttachmentData(Error::kFileReadFailure);
  }

  if (content.empty()) {
    return AttachmentData(Error::kMissingValue);
  }

  rapidjson::Document doc;
  if (doc.Parse(content.data(), content.size()).HasParseError() || !doc.IsObject()) {
    FX_LOGS(WARNING) << "Previous boot annotations file is not a valid JSON object: " << path;
    return AttachmentData(Error::kBadValue);
  }

  return AttachmentData(std::move(content));
}

}  // namespace

MultiPreviousBootLogs::MultiPreviousBootLogs(async_dispatcher_t* dispatcher,
                                             timekeeper::Clock* clock,
                                             const StorageSize persisted_logs_total_size,
                                             const size_t max_previous_boots,
                                             const zx::duration max_previous_boot_age_uptime,
                                             std::string previous_logs_dir)
    : dispatcher_(dispatcher),
      clock_(clock),
      persisted_logs_total_size_(persisted_logs_total_size),
      max_previous_boots_(max_previous_boots),
      max_previous_boot_age_uptime_(max_previous_boot_age_uptime),
      previous_logs_dir_(std::move(previous_logs_dir)) {
  PruneAndScheduleNextExpiry();
}

AttachmentKeys MultiPreviousBootLogs::GetKeys() const {
  AttachmentKeys keys;
  for (size_t index = 1; index <= max_previous_boots_; ++index) {
    keys.insert(PreviousBootLogAttachmentKey(index));
    keys.insert(PreviousBootAnnotationsAttachmentKey(index));
  }
  return keys;
}

::fpromise::promise<AttachmentDataMap> MultiPreviousBootLogs::Get(const uint64_t ticket) {
  const std::vector<RetainedBoot> boots = Prune(clock_->BootNow());
  AttachmentDataMap attachments;

  for (size_t i = 0; i < boots.size(); ++i) {
    const size_t boot_number = i + 1;
    attachments.emplace(PreviousBootLogAttachmentKey(boot_number),
                        ReadBootLogs(boots[i].dir, boots[i].info, persisted_logs_total_size_));
    attachments.emplace(PreviousBootAnnotationsAttachmentKey(boot_number),
                        ReadBootAnnotations(boots[i].dir));
  }

  for (size_t i = boots.size(); i < max_previous_boots_; ++i) {
    const size_t boot_number = i + 1;
    attachments.emplace(PreviousBootLogAttachmentKey(boot_number),
                        AttachmentData(Error::kMissingValue));
    attachments.emplace(PreviousBootAnnotationsAttachmentKey(boot_number),
                        AttachmentData(Error::kMissingValue));
  }

  return ::fpromise::make_ok_promise(std::move(attachments));
}

void MultiPreviousBootLogs::ForceCompletion(const uint64_t ticket, const Error error) {
  // Get() completes synchronously, so there is no pending promise to terminate early.
}

std::vector<MultiPreviousBootLogs::RetainedBoot> MultiPreviousBootLogs::Prune(
    const zx::time_boot now) {
  // Walk newest-first to keep the most recent boots and accumulate prior-boot uptime as we go.
  const std::vector<std::string> boot_dirs =
      GetPreviousBootDirs(previous_logs_dir_, LogOrder::kNewestFirst);

  zx::duration prior_uptime_sum = zx::sec(0);
  std::vector<RetainedBoot> boots;

  for (const std::string& dir : boot_dirs) {
    if (boots.size() >= max_previous_boots_) {
      break;
    }

    const zx::time_boot expires_at =
        zx::time_boot(0) + (max_previous_boot_age_uptime_ - prior_uptime_sum);
    if (now >= expires_at) {
      break;
    }

    const std::optional<BootInfo> info = ReadBootInfo(dir);
    if (!info.has_value()) {
      // A missing or corrupt boot_info.json means this boot is invalid (e.g. incomplete rotation),
      // and without its uptime we can't verify the age of older boots either, so discard this boot
      // and all older boots.
      break;
    }

    boots.push_back(RetainedBoot{
        .dir = dir,
        .info = *info,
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
  for (size_t i = boot_dirs.size(); i > boots.size(); --i) {
    if (!DeleteBootDir(boot_dirs[i - 1])) {
      deleted_all_invalid = false;
      break;
    }
  }

  // Walk the remaining boots oldest -> newest and delete the oldest boot directories if they have
  // no log files left. A log-less boot in the middle must stay so its boot_info.json uptime keeps
  // the age chain intact for older boots that still have logs.
  if (deleted_all_invalid) {
    while (!boots.empty() && !HasLogFiles(boots.back().dir)) {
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
