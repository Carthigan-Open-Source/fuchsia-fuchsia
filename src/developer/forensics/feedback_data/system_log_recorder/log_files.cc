// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback_data/system_log_recorder/log_files.h"

#include <cstdint>
#include <string>
#include <vector>

#include "src/developer/forensics/utils/numbered_entries.h"
#include "src/lib/files/path.h"

namespace forensics::feedback_data::system_log_recorder {
namespace {

SortOrder ToSortOrder(const LogOrder order) {
  switch (order) {
    case LogOrder::kOldestFirst:
      return SortOrder::kAscending;
    case LogOrder::kNewestFirst:
      return SortOrder::kDescending;
  }
}

}  // namespace

std::string LogFilePath(const std::string& boot_dir, const uint64_t number) {
  return files::JoinPath(boot_dir, std::to_string(number));
}

std::vector<std::string> GetPreviousBootDirs(const std::string& previous_logs_dir,
                                             const LogOrder order) {
  const std::vector<uint64_t> seqs =
      GetNumberedEntries(previous_logs_dir, EntryType::kDirectory, ToSortOrder(order));

  std::vector<std::string> dirs;
  dirs.reserve(seqs.size());
  for (const uint64_t seq : seqs) {
    dirs.push_back(files::JoinPath(previous_logs_dir, std::to_string(seq)));
  }

  return dirs;
}

std::string NextPreviousBootDir(const std::string& previous_logs_dir) {
  const std::vector<uint64_t> seqs =
      GetNumberedEntries(previous_logs_dir, EntryType::kDirectory, SortOrder::kDescending);
  const uint64_t next_seq = seqs.empty() ? 0u : (seqs.front() + 1u);
  return files::JoinPath(previous_logs_dir, std::to_string(next_seq));
}

std::vector<LogFile> GetLogFiles(const std::string& boot_dir, const LogOrder order) {
  const std::vector<uint64_t> file_nums =
      GetNumberedEntries(boot_dir, EntryType::kFile, ToSortOrder(order));

  std::vector<LogFile> log_files;
  log_files.reserve(file_nums.size());
  for (const uint64_t file_num : file_nums) {
    log_files.push_back(LogFile{
        .number = file_num,
        .path = LogFilePath(boot_dir, file_num),
    });
  }

  return log_files;
}

bool HasLogFiles(const std::string& boot_dir) {
  return !GetNumberedEntries(boot_dir, EntryType::kFile, SortOrder::kAscending).empty();
}

}  // namespace forensics::feedback_data::system_log_recorder
