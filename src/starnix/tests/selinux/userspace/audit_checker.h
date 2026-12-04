// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STARNIX_TESTS_SELINUX_USERSPACE_AUDIT_CHECKER_H_
#define SRC_STARNIX_TESTS_SELINUX_USERSPACE_AUDIT_CHECKER_H_

#include <lib/fit/result.h>

#include <cstdint>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/audit_utils.h"

class AuditChecker : public testing::EmptyTestEventListener {
 public:
  AuditChecker() = default;

  // Creates an `AuditChecker` with audit log JSON generation.
  static AuditChecker* with_json_generation();

  void OnTestProgramStart(const testing::UnitTest& unit_test) override;
  void OnTestProgramEnd(const testing::UnitTest& unit_test) override;
  void OnTestSuiteEnd(const testing::TestSuite& test_suite) override;
  void OnTestStart(const testing::TestInfo& test_info) override;
  void OnTestEnd(const testing::TestInfo& test_info) override;

  struct AuditLogEntry {
    bool denied;
    std::set<std::string> permission;
    std::string scontext;
    std::string tcontext;
    std::string tclass;
    bool permissive;

    bool operator==(const AuditLogEntry& other) const;

    std::string ToString() const;
  };

  struct CollectedLogs {
    std::vector<AuditLogEntry> parsed;
    std::vector<std::string> raw;
  };

  // Parses the serial number from the leading `audit(<sec>.<msec>:<serial>):` metadata of an audit
  // record.
  static std::optional<uint64_t> ParseAuditSerial(std::string_view message);

  // Collects `AUDIT_AVC` records between a test's start and end sentinels, handling out-of-order
  // Netlink delivery using the monotonic serial in `audit(<sec>.<msec>:<serial>):` metadata.
  class AuditLogCollector {
   public:
    enum class Action : uint8_t { kContinue, kSendFlush, kDone };

    AuditLogCollector(std::string start_sentinel, std::string end_sentinel,
                      std::string flush_sentinel);

    fit::result<std::string, Action> ProcessMessage(uint16_t type, std::string message);

    fit::result<std::string, CollectedLogs> Finish();

   private:
    struct PendingLog {
      uint64_t serial;
      AuditLogEntry entry;
      std::string raw;
    };

    std::string start_sentinel_;
    std::string end_sentinel_;
    std::string flush_sentinel_;
    std::optional<uint64_t> start_serial_;
    std::optional<uint64_t> end_serial_;
    bool flush_sent_ = false;
    std::vector<PendingLog> pending_logs_;
  };

 private:
  // Parses the JSON expectations file.
  bool ParseExpectationsFile(const std::string& file_path);

  // Ensures the persistent audit daemon socket is open and registered.
  fit::result<std::string, ScopedAuditDaemon*> EnsureAuditDaemonRegistered();

  // Unregisters and closes the persistent audit daemon socket, if active.
  void ResetAuditDaemon();

  // Drains pending audit records up to a unique drain sentinel.
  void DrainAuditLog();

  // Ensures the audit daemon is registered, sends the end sentinel, and reads all audit logs
  // between the start and end sentinels.
  fit::result<std::string, std::vector<AuditChecker::AuditLogEntry>> ReadAuditLogs(
      uint64_t sentinel_id);

  // Checks if a given test should be skipped based on its name.
  bool ShouldOnlyDrainAudits(const std::string& test_name) const;

  // Checks if a give test is in the expected failures.
  bool IsExpectedToFail(const std::string& test_name) const;

  // The main method to perform the audit check against the expectations file.
  bool CheckAuditExpectations(const std::string& test_name, uint64_t sentinel_id);

  std::unordered_map<std::string, std::vector<std::string>> raw_expectations_map_;
  std::vector<std::string> skipped_tests_;
  std::vector<std::string> expected_failure_tests_;

  std::vector<std::tuple<std::vector<std::string>, std::string>> current_test_suite_raw_logs_;
  std::vector<std::string> current_test_raw_logs_;

  // `daemon_fd_` must be declared before `daemon_` so `ScopedAuditDaemon` unregisters before
  // `daemon_fd_` is closed.
  fbl::unique_fd daemon_fd_;
  std::optional<ScopedAuditDaemon> daemon_;

  uint64_t next_sentinel_id_ = 1;
  std::optional<uint64_t> current_test_sentinel_id_;

  bool needs_drain_ = false;

  // Set to true to generate audit log JSON objects without audit checks.
  bool generate_json_ = false;
};

#endif  // SRC_STARNIX_TESTS_SELINUX_USERSPACE_AUDIT_CHECKER_H_
