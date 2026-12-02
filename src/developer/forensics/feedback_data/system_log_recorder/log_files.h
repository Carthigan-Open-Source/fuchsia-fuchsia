// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_SYSTEM_LOG_RECORDER_LOG_FILES_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_SYSTEM_LOG_RECORDER_LOG_FILES_H_

#include <cstdint>
#include <string>
#include <vector>

namespace forensics::feedback_data::system_log_recorder {

constexpr uint64_t kFirstLogFileNumber = 0;

enum class LogOrder : std::uint8_t {
  kOldestFirst,
  kNewestFirst,
};

// A persisted log chunk file in a boot directory.
struct LogFile {
  // Monotonically increasing sequence number assigned by SystemLogWriter, starting at
  // kFirstLogFileNumber.
  uint64_t number;
  std::string path;

  bool operator==(const LogFile& other) const = default;
};

// Returns the path for persisted log file |number| in |boot_dir|.
std::string LogFilePath(const std::string& boot_dir, uint64_t number);

// Returns the paths of the persisted previous-boot directories in |previous_logs_dir|, ordered
// according to |order|.
//
// Returns an empty vector if |previous_logs_dir| doesn't exist or can't be read.
std::vector<std::string> GetPreviousBootDirs(const std::string& previous_logs_dir, LogOrder order);

// Returns the path for a new previous-boot directory in |previous_logs_dir| that sorts newer than
// all existing previous-boot directories.
std::string NextPreviousBootDir(const std::string& previous_logs_dir);

// Returns the persisted log files in |boot_dir|, ordered according to |order|.
//
// Non-log files in |boot_dir| (e.g. metadata or annotations) are ignored. Returns an empty vector
// if |boot_dir| doesn't exist or can't be read.
std::vector<LogFile> GetLogFiles(const std::string& boot_dir, LogOrder order);

// Returns true if |boot_dir| contains at least one persisted log file.
bool HasLogFiles(const std::string& boot_dir);

}  // namespace forensics::feedback_data::system_log_recorder

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_SYSTEM_LOG_RECORDER_LOG_FILES_H_
