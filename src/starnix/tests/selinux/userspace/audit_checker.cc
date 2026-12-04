// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/starnix/tests/selinux/userspace/audit_checker.h"

#include <inttypes.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <charconv>
#include <cstring>
#include <optional>
#include <regex>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/audit.h>
#include <linux/netlink.h>

#include "src/lib/fxl/strings/join_strings.h"
#include "src/lib/fxl/strings/split_string.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/lib/json_parser/json_parser.h"
#include "src/starnix/tests/selinux/userspace/audit_utils.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr int kTabSize = 4;

// Buffer size for reading from the netlink socket.
constexpr int kNetlinkBufSize = 4096;

constexpr char kSuccessKey[] = "audit_success";
constexpr char kExpectedFailureKey[] = "audit-failure";
constexpr char kSkipKey[] = "audit-skip";
constexpr char kTestNameKey[] = "name";
constexpr char kTestAuditExpectationsKey[] = "audit_expectations";
constexpr char kExpectationsFile[] = "data/audit_expectations/audit_expectations.json";
constexpr char kSentinelStart[] = "SENTINEL_START";
constexpr char kSentinelEnd[] = "SENTINEL_END";
constexpr char kSentinelFlush[] = "SENTINEL_FLUSH";
constexpr char kSentinelDrain[] = "SENTINEL_DRAIN";

const std::regex kAuditLogRegex = std::regex(
    R"(avc:\s+(denied|granted)\s+\{\s*([^}]+)\s*\}.*scontext=([^ ]+)\s+tcontext=([^ ]+)\s+tclass=([^ ]+).*)");

std::string MakeSentinel(const char* prefix, uint64_t id) {
  // Include PID and trailing `:` so sentinels stay unique across processes sharing a container and
  // cannot match numeric prefixes (e.g. `:1:` vs `:10:`).
  return fxl::StringPrintf("%s:%d:%" PRIu64 ":", prefix, getpid(), id);
}

void EscapeAuditLog(std::string& audit_log) {
  size_t i = 0;
  while (i < audit_log.size()) {
    if (audit_log.at(i) == '"') {
      audit_log.insert(i, 1, '\\');
      i += 2;
      continue;
    }
    i += 1;
  }
}

void PrintWithTab(int multiplier, const char* format, ...) {
  printf("%*s", multiplier * kTabSize, "");
  va_list args;
  va_start(args, format);
  vprintf(format, args);
  va_end(args);
}

fit::result<std::string, AuditChecker::AuditLogEntry> ParseAuditLogString(const std::string& line) {
  std::smatch matches;
  if (std::regex_search(line, matches, kAuditLogRegex) && matches.size() == 6) {
    auto perms =
        fxl::SplitStringCopy(matches[2].str(), " ", fxl::WhiteSpaceHandling::kTrimWhitespace,
                             fxl::SplitResult::kSplitWantNonEmpty);
    bool permissive = strstr(line.c_str(), "permissive=1") != 0;
    return fit::ok(
        AuditChecker::AuditLogEntry{.denied = matches[1].str() == "denied",
                                    .permission = std::set<std::string>{perms.begin(), perms.end()},
                                    .scontext = matches[3].str(),
                                    .tcontext = matches[4].str(),
                                    .tclass = matches[5].str(),
                                    .permissive = permissive});
  }
  return fit::error("Failed to parse audit log string: " + line);
}

void ExpectationsToJSON(std::vector<std::string> logs, const std::string& test_name) {
  printf("\n{\n");
  PrintWithTab(1, "\"%s\": \"%s\",\n", kTestNameKey, test_name.c_str());
  PrintWithTab(1, "\"%s\": [\n", kTestAuditExpectationsKey);
  for (int i = 0; i < (int)logs.size(); i++) {
    EscapeAuditLog(logs[i]);
    PrintWithTab(2, "\"%s\"", logs[i].c_str());
    if (i != (int)logs.size() - 1) {
      printf(",");
    }
    printf("\n");
  }
  PrintWithTab(1, "]\n");
  printf("}\n");
}

bool SendSentinel(const std::string& sentinel) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  if (!fd.is_valid()) {
    fprintf(stderr, "Failed to open netlink audit socket for %s\n", sentinel.c_str());
    return false;
  }
  auto send_res = SendUserAuditMessage(fd.get(), /*seq=*/1, sentinel);
  if (send_res.is_error()) {
    fprintf(stderr, "Sentinel %s send error %s\n", sentinel.c_str(),
            strerror(send_res.error_value()));
    return false;
  }
  return true;
}

// Best-effort receive buffer sizing and receive timeout for the persistent audit daemon socket: a
// larger buffer avoids socket buffer saturation across tests, and a bounded timeout ensures lost
// sentinels fail fast instead of hanging until the suite timeout.
void ConfigureAuditSocket(int fd) {
  constexpr int kAuditSocketRecvBufSize = 1024 * 1024;
  int buf_res = setsockopt(fd, SOL_SOCKET, SO_RCVBUFFORCE, &kAuditSocketRecvBufSize,
                           sizeof(kAuditSocketRecvBufSize));
  if (buf_res != 0 && errno == EPERM) {
    buf_res = setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &kAuditSocketRecvBufSize,
                         sizeof(kAuditSocketRecvBufSize));
  }
  if (buf_res != 0 && errno != EOPNOTSUPP) {
    fprintf(stderr, "Failed to increase NETLINK_AUDIT receive buffer: %s\n", strerror(errno));
  }

  constexpr struct timeval kAuditSocketRecvTimeout = {.tv_sec = 5, .tv_usec = 0};
  if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &kAuditSocketRecvTimeout,
                 sizeof(kAuditSocketRecvTimeout)) != 0) {
    fprintf(stderr, "Failed to set NETLINK_AUDIT receive timeout: %s\n", strerror(errno));
  }
}

}  // namespace

std::optional<uint64_t> AuditChecker::ParseAuditSerial(std::string_view message) {
  constexpr std::string_view kPrefix = "audit(";
  if (!message.starts_with(kPrefix)) {
    return std::nullopt;
  }
  const char* ptr = message.data() + kPrefix.size();
  const char* end = message.data() + message.size();

  uint64_t seconds = 0;
  auto [dot_ptr, sec_ec] = std::from_chars(ptr, end, seconds);
  if (sec_ec != std::errc{} || dot_ptr == end || *dot_ptr != '.') {
    return std::nullopt;
  }

  const char* millis_start = dot_ptr + 1;
  uint32_t millis = 0;
  auto [colon_ptr, millis_ec] = std::from_chars(millis_start, end, millis);
  if (millis_ec != std::errc{} || colon_ptr - millis_start != 3 || colon_ptr == end ||
      *colon_ptr != ':') {
    return std::nullopt;
  }

  const char* serial_start = colon_ptr + 1;
  uint64_t serial = 0;
  auto [close_ptr, serial_ec] = std::from_chars(serial_start, end, serial);
  if (serial_ec != std::errc{} || end - close_ptr < 2 || close_ptr[0] != ')' ||
      close_ptr[1] != ':') {
    return std::nullopt;
  }
  return serial;
}

AuditChecker::AuditLogCollector::AuditLogCollector(std::string start_sentinel,
                                                   std::string end_sentinel,
                                                   std::string flush_sentinel)
    : start_sentinel_(std::move(start_sentinel)),
      end_sentinel_(std::move(end_sentinel)),
      flush_sentinel_(std::move(flush_sentinel)) {}

fit::result<std::string, AuditChecker::AuditLogCollector::Action>
AuditChecker::AuditLogCollector::ProcessMessage(uint16_t type, std::string message) {
  if (type == AUDIT_USER_AVC) {
    if (!start_serial_ && message.contains(start_sentinel_)) {
      start_serial_ = ParseAuditSerial(message);
      if (!start_serial_) {
        return fit::error("Failed to parse audit serial from start sentinel: " + message);
      }
      if (end_serial_ && !flush_sent_) {
        // When `end_sentinel_` arrives before `start_sentinel_`, records queued behind
        // `start_sentinel_` may still be pending delivery; queue a flush sentinel to drain them.
        flush_sent_ = true;
        return fit::ok(Action::kSendFlush);
      }
      return fit::ok(Action::kContinue);
    }
    if (!end_serial_ && message.contains(end_sentinel_)) {
      end_serial_ = ParseAuditSerial(message);
      if (!end_serial_) {
        return fit::error("Failed to parse audit serial from end sentinel: " + message);
      }
      // `end_sentinel_` is sent while the audit daemon is registered, so it queues behind any
      // previously held or retried records. Assuming audited tests complete their work
      // synchronously before `OnTestEnd()` and do not manipulate daemon registration, and barring
      // socket buffer saturation, `end_sentinel_` cannot overtake held or retried test records
      // without also arriving before `start_sentinel_`, so observing `start_serial_` first means
      // all in-window records have already been delivered.
      return fit::ok(start_serial_ ? Action::kDone : Action::kContinue);
    }
    if (flush_sent_ && message.contains(flush_sentinel_)) {
      return fit::ok(Action::kDone);
    }
    return fit::ok(Action::kContinue);
  }

  if (type != AUDIT_AVC) {
    return fit::ok(Action::kContinue);
  }

  auto serial = ParseAuditSerial(message);
  if (!serial) {
    ADD_FAILURE() << "Failed to parse audit serial from AUDIT_AVC message: " << message;
    return fit::ok(Action::kContinue);
  }
  auto parse_result = ParseAuditLogString(message);
  if (parse_result.is_error()) {
    ADD_FAILURE() << "Failed to parse AUDIT_AVC message: " << parse_result.error_value()
                  << "\nMessage: " << message;
    return fit::ok(Action::kContinue);
  }
  pending_logs_.push_back(PendingLog{
      .serial = *serial,
      .entry = std::move(parse_result.value()),
      .raw = std::move(message),
  });
  return fit::ok(Action::kContinue);
}

fit::result<std::string, AuditChecker::CollectedLogs> AuditChecker::AuditLogCollector::Finish() {
  if (!start_serial_) {
    return fit::error("Did not find start sentinel: " + start_sentinel_);
  }
  if (!end_serial_) {
    return fit::error("Did not find end sentinel: " + end_sentinel_);
  }
  if (*end_serial_ < *start_serial_) {
    return fit::error(fxl::StringPrintf("End sentinel serial (%" PRIu64
                                        ") precedes start sentinel serial (%" PRIu64 ")",
                                        *end_serial_, *start_serial_));
  }

  // Filter `AUDIT_AVC` records to `(start_serial_, end_serial_)` and sort by monotonic serial
  // (rather than wall-clock timestamp, which can step or skew relative to serial allocation),
  // preserving arrival order for records sharing a serial (e.g. multiple denials in one syscall).
  std::vector<PendingLog> in_range;
  for (auto& log : pending_logs_) {
    if (log.serial < *start_serial_) {
      fprintf(stderr, "Found AUDIT_AVC log before start sentinel: %s\n", log.raw.c_str());
    } else if (log.serial > *end_serial_) {
      fprintf(stderr, "Found AUDIT_AVC log after end sentinel: %s\n", log.raw.c_str());
    } else if (log.serial != *start_serial_ && log.serial != *end_serial_) {
      in_range.push_back(std::move(log));
    }
  }
  std::ranges::stable_sort(in_range, {}, &PendingLog::serial);

  CollectedLogs collected;
  collected.parsed.reserve(in_range.size());
  collected.raw.reserve(in_range.size());
  for (auto& log : in_range) {
    collected.parsed.push_back(std::move(log.entry));
    collected.raw.push_back(std::move(log.raw));
  }
  return fit::ok(std::move(collected));
}

fit::result<std::string, ScopedAuditDaemon*> AuditChecker::EnsureAuditDaemonRegistered() {
  if (daemon_.has_value()) {
    return fit::ok(&*daemon_);
  }
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  if (!fd.is_valid()) {
    return fit::error(std::string("Failed to open NETLINK_AUDIT socket: ") + strerror(errno));
  }
  ConfigureAuditSocket(fd.get());
  auto daemon = ScopedAuditDaemon::Register(fd.get());
  if (daemon.is_error()) {
    return fit::error(std::string("Failed to register audit daemon: ") +
                      strerror(daemon.error_value()));
  }
  daemon_fd_ = std::move(fd);
  return fit::ok(&daemon_.emplace(std::move(daemon.value())));
}

void AuditChecker::ResetAuditDaemon() {
  daemon_.reset();
  daemon_fd_.reset();
}

void AuditChecker::DrainAuditLog() {
  auto daemon = EnsureAuditDaemonRegistered();
  if (daemon.is_error()) {
    ADD_FAILURE() << "audit_drainer: " << daemon.error_value();
    needs_drain_ = true;
    return;
  }

  // Send the drain sentinel while registered so it queues behind any previously held or retried
  // records and wakes kernel delivery.
  std::string drain_sentinel = MakeSentinel(kSentinelDrain, next_sentinel_id_++);
  if (!SendSentinel(drain_sentinel)) {
    ADD_FAILURE() << "audit_drainer: failed to send drain sentinel";
    ResetAuditDaemon();
    needs_drain_ = true;
    return;
  }

  // Drain the audit backlog until the drain sentinel is observed.
  while (true) {
    auto recv_res = daemon.value()->ReceiveUserAvcMessage();
    if (recv_res.is_error()) {
      if (recv_res.error_value() == EINTR) {
        continue;
      }
      static_assert(EAGAIN == EWOULDBLOCK);
      if (recv_res.error_value() == EAGAIN) {
        ADD_FAILURE() << "audit_drainer: timed out waiting for drain sentinel: " << drain_sentinel;
      } else {
        ADD_FAILURE() << "audit_drainer: recv failed: " << strerror(recv_res.error_value());
      }
      ResetAuditDaemon();
      needs_drain_ = true;
      break;
    }
    if (recv_res.value().contains(drain_sentinel)) {
      break;
    }
  }
}

AuditChecker* AuditChecker::with_json_generation() {
  auto checker = new AuditChecker;
  checker->generate_json_ = true;
  return checker;
}

void AuditChecker::OnTestProgramStart(const testing::UnitTest& unit_test) {
  // Use `ADD_FAILURE` here to trigger an environment setup failure in
  // `UserspaceTestEnvironment::SetUp()`.
  if (!ParseExpectationsFile(kExpectationsFile)) {
    ADD_FAILURE() << "Failed to parse audit expectations file.";
  }
}

void AuditChecker::OnTestProgramEnd(const testing::UnitTest& unit_test) { ResetAuditDaemon(); }

bool AuditChecker::ParseExpectationsFile(const std::string& file_path) {
  json_parser::JSONParser parser;
  rapidjson::Document doc = parser.ParseFromFile(file_path);

  if (parser.HasError()) {
    return false;
  }
  if (!doc.IsObject() || !doc.HasMember(kSuccessKey) || !doc[kSuccessKey].IsArray()) {
    return false;
  }

  if (doc.HasMember(kExpectedFailureKey) && !doc[kExpectedFailureKey].IsArray()) {
    return false;
  }
  for (const auto& failing_test : doc[kExpectedFailureKey].GetArray()) {
    if (!failing_test.IsString()) {
      return false;
    }
    expected_failure_tests_.push_back(failing_test.GetString());
  }
  if (!std::is_sorted(expected_failure_tests_.begin(), expected_failure_tests_.end())) {
    fprintf(stderr, "AuditChecker Error: %s is not sorted lexicographically.\n",
            kExpectedFailureKey);
    return false;
  }

  if (doc.HasMember(kSkipKey) && !doc[kSkipKey].IsArray()) {
    return false;
  }
  for (const auto& skipped_test : doc[kSkipKey].GetArray()) {
    if (!skipped_test.IsString()) {
      return false;
    }
    skipped_tests_.push_back(skipped_test.GetString());
  }
  if (!std::is_sorted(skipped_tests_.begin(), skipped_tests_.end())) {
    fprintf(stderr, "AuditChecker Error: %s is not sorted lexicographically.\n", kSkipKey);
    return false;
  }

  std::vector<std::string> success_test_names;
  for (const auto& test_obj : doc[kSuccessKey].GetArray()) {
    if (!test_obj.IsObject() || !test_obj.HasMember(kTestNameKey) ||
        !test_obj[kTestNameKey].IsString() || !test_obj.HasMember(kTestAuditExpectationsKey) ||
        !test_obj[kTestAuditExpectationsKey].IsArray()) {
      return false;
    }

    std::string test_name = test_obj[kTestNameKey].GetString();
    success_test_names.push_back(test_name);
    std::vector<std::string> expected_logs;

    for (const auto& log_str_val : test_obj[kTestAuditExpectationsKey].GetArray()) {
      if (!log_str_val.IsString()) {
        return false;
      }
      expected_logs.emplace_back(log_str_val.GetString());
    }
    raw_expectations_map_[test_name] = std::move(expected_logs);
  }
  if (!std::is_sorted(success_test_names.begin(), success_test_names.end())) {
    fprintf(stderr, "AuditChecker Error: %s is not sorted lexicographically.\n", kSuccessKey);
    return false;
  }
  return true;
}

bool AuditChecker::AuditLogEntry::operator==(const AuditChecker::AuditLogEntry& other) const =
    default;

std::string AuditChecker::AuditLogEntry::ToString() const {
  auto perms_str = fxl::JoinStrings(permission, " ");
  auto permissive_str = permissive ? "1" : "0";
  return fxl::StringPrintf("avc: %s { %s } scontext=%s tcontext=%s tclass=%s permissive=%s",
                           denied ? "denied" : "granted", perms_str.c_str(), scontext.c_str(),
                           tcontext.c_str(), tclass.c_str(), permissive_str);
}

fit::result<std::string, std::vector<AuditChecker::AuditLogEntry>> AuditChecker::ReadAuditLogs(
    uint64_t sentinel_id) {
  current_test_raw_logs_.clear();

  auto daemon = EnsureAuditDaemonRegistered();
  if (daemon.is_error()) {
    return daemon.take_error();
  }

  // Send the end sentinel while registered so it queues behind any previously held or retried
  // records and wakes kernel delivery.
  std::string end_sentinel = MakeSentinel(kSentinelEnd, sentinel_id);
  if (!SendSentinel(end_sentinel)) {
    return fit::error("Failed to send end sentinel");
  }

  std::string flush_sentinel = MakeSentinel(kSentinelFlush, sentinel_id);
  AuditLogCollector collector(MakeSentinel(kSentinelStart, sentinel_id), std::move(end_sentinel),
                              flush_sentinel);

  alignas(struct nlmsghdr) char buf[kNetlinkBufSize];
  while (true) {
    auto recv_res = daemon.value()->ReceiveMessage(buf, sizeof(buf));
    if (recv_res.is_error()) {
      if (recv_res.error_value() == EINTR) {
        continue;
      }
      static_assert(EAGAIN == EWOULDBLOCK);
      if (recv_res.error_value() == EAGAIN) {
        if (auto finish_res = collector.Finish(); finish_res.is_error()) {
          return fit::error("Timed out waiting for audit logs: " + finish_res.error_value());
        }
        return fit::error("Timed out waiting for flush sentinel: " + flush_sentinel);
      }
      return fit::error(std::string("Failed to receive audit message: ") +
                        strerror(recv_res.error_value()));
    }
    if (recv_res.value() < static_cast<ssize_t>(NLMSG_LENGTH(0))) {
      fprintf(stderr, "audit_listener: message too short\n");
      continue;
    }

    struct nlmsghdr* header = reinterpret_cast<struct nlmsghdr*>(buf);
    if (header->nlmsg_type != AUDIT_AVC && header->nlmsg_type != AUDIT_USER_AVC) {
      continue;
    }
    auto action = collector.ProcessMessage(
        header->nlmsg_type, std::string(ExtractAuditMessage(header, recv_res.value())));
    if (action.is_error()) {
      return action.take_error();
    }
    if (action.value() == AuditLogCollector::Action::kSendFlush) {
      if (!SendSentinel(flush_sentinel)) {
        return fit::error("Failed to send flush sentinel");
      }
    } else if (action.value() == AuditLogCollector::Action::kDone) {
      break;
    }
  }

  auto collected = collector.Finish();
  if (collected.is_error()) {
    return collected.take_error();
  }
  for (const auto& raw : collected.value().raw) {
    fprintf(stderr, "%s\n", raw.c_str());
  }
  if (generate_json_) {
    current_test_raw_logs_ = std::move(collected.value().raw);
  }
  return fit::ok(std::move(collected.value().parsed));
}

bool AuditChecker::ShouldOnlyDrainAudits(const std::string& test_name) const {
  auto found = std::ranges::find(skipped_tests_, test_name);
  return found != skipped_tests_.end();
}

bool AuditChecker::IsExpectedToFail(const std::string& test_name) const {
  if (!test_helper::IsStarnix()) {
    return false;
  }

  auto found = std::ranges::find(expected_failure_tests_, test_name);
  return found != expected_failure_tests_.end();
}

void AuditChecker::OnTestSuiteEnd(const testing::TestSuite& test_suite) {
  if (generate_json_) {
    // Add a sleep to allow the Linux kernel to print syslog messages before
    // printing any audit JSON objects.
    sleep(1);
    for (auto test_logs : current_test_suite_raw_logs_) {
      const auto& logs = std::get<0>(test_logs);
      const auto& test_name = std::get<1>(test_logs);
      if (!logs.empty() || raw_expectations_map_.count(test_name) > 0) {
        ExpectationsToJSON(logs, test_name);
      }
    }
    current_test_suite_raw_logs_.clear();
  }
}

void AuditChecker::OnTestStart(const testing::TestInfo& test_info) {
  current_test_sentinel_id_.reset();
  auto test_name = fxl::StringPrintf("%s.%s", test_info.test_suite_name(), test_info.name());
  if (ShouldOnlyDrainAudits(test_name)) {
    // Unregister before skipped tests so tests that manage `NETLINK_AUDIT` directly can register
    // their own daemon.
    ResetAuditDaemon();
    return;
  }
  if (auto reg = EnsureAuditDaemonRegistered(); reg.is_error()) {
    ADD_FAILURE() << reg.error_value();
    needs_drain_ = true;
    return;
  }
  if (needs_drain_) {
    needs_drain_ = false;
    DrainAuditLog();
    if (!daemon_.has_value()) {
      return;
    }
  }
  uint64_t sentinel_id = next_sentinel_id_++;
  if (!SendSentinel(MakeSentinel(kSentinelStart, sentinel_id))) {
    ADD_FAILURE() << "Failed to send start sentinel";
    return;
  }
  current_test_sentinel_id_ = sentinel_id;
}

void AuditChecker::OnTestEnd(const testing::TestInfo& test_info) {
  std::optional<uint64_t> sentinel_id = std::exchange(current_test_sentinel_id_, std::nullopt);
  auto test_name = fxl::StringPrintf("%s.%s", test_info.test_suite_name(), test_info.name());
  // If the audit log checking should be skipped, mark the audit logs to be
  // drained before the next audited test starts.
  // This can be used for tests that fail on Starnix or do not produce any
  // useful logs.
  if (ShouldOnlyDrainAudits(test_name)) {
    needs_drain_ = true;
    return;
  }
  // Skip the audit check if the test is skipped at runtime.
  if (::testing::Test::IsSkipped()) {
    DrainAuditLog();
    return;
  }
  if (!sentinel_id) {
    needs_drain_ = true;
    return;
  }
  bool result = CheckAuditExpectations(test_name, *sentinel_id);
  if (!result && generate_json_) {
    // Only update the JSON file if the test fails: upon success, there are no meaningful audit
    // updates.
    current_test_suite_raw_logs_.emplace_back(std::move(current_test_raw_logs_), test_name);
  }
}

bool AuditChecker::CheckAuditExpectations(const std::string& test_name, uint64_t sentinel_id) {
  auto read_result = ReadAuditLogs(sentinel_id);
  if (read_result.is_error()) {
    ResetAuditDaemon();
    needs_drain_ = true;
    ADD_FAILURE() << read_result.error_value();
    return false;
  }

  // Fetch and parse the current expectations, if any, for `test_name`.
  std::vector<AuditLogEntry> expected_logs;
  if (auto it = raw_expectations_map_.find(test_name); it != raw_expectations_map_.end()) {
    expected_logs.reserve(it->second.size());
    for (const auto& log_str : it->second) {
      auto parse_result = ParseAuditLogString(log_str);
      if (parse_result.is_error()) {
        ADD_FAILURE() << parse_result.error_value();
        return false;
      }
      expected_logs.push_back(std::move(parse_result.value()));
    }
  }
  auto actual_logs = read_result.value();

  if (test_helper::IsStarnix()) {
    // TODO: Introduce an explicit ignore-audit-logs scope so that permissive logs can be compared.
    std::erase_if(expected_logs, [](auto& x) { return x.permissive; });
    std::erase_if(actual_logs, [](auto& x) { return !x.denied || x.permissive; });
  }

  // Expectations are generally expected to match in-order, so iterate over the two lists to
  // emit each line with a prefix indicating the difference between the
  // observed and expected lists.
  std::string audit_diff;
  auto actual_it = actual_logs.begin();
  auto expected_it = expected_logs.begin();
  bool audit_logs_match = true;

  while (actual_it != actual_logs.end() && expected_it != expected_logs.end()) {
    // Expect observed and expected audit log entries to match one-for-one.
    if (*expected_it == *actual_it) {
      audit_diff += "\n " + actual_it->ToString();
      actual_it++;
      expected_it++;
      continue;
    }

    audit_logs_match = false;

    if (auto it = std::ranges::find(expected_it, expected_logs.end(), *actual_it);
        it != expected_logs.end()) {
      // Items don't match, but the observed audit log matches an expectation that appears later.
      // Emit all the intervening expected logs with a prefix indicating they're missing.
      for (; expected_it != it; expected_it++) {
        audit_diff += "\n-" + expected_it->ToString();
      }
    } else {
      // Item doesn't appear in the expected audit logs at all.
      audit_diff += "\n+" + actual_it->ToString();
      actual_it++;
    }
  }

  for (; expected_it != expected_logs.end(); expected_it++) {
    audit_diff += "\n-" + expected_it->ToString();
    audit_logs_match = false;
  }
  for (; actual_it != actual_logs.end(); actual_it++) {
    audit_diff += "\n+" + actual_it->ToString();
    audit_logs_match = false;
  }

  bool expect_success = !IsExpectedToFail(test_name);
  if (audit_logs_match == expect_success) {
    return true;
  }

  if (generate_json_) {
    return false;
  }

  if (!expect_success) {
    // Audit logs matched expectations, despite us expecting them to mismatch.
    ADD_FAILURE() << "Got matching audit logs, expected mismatch, for test: " << test_name;
    return false;
  }

  ADD_FAILURE() << "Audit logs mismatch. Expected " << expected_logs.size() << ", got "
                << actual_logs.size() << "." << std::endl
                << "Diff of observed from expected audit logs: " << audit_diff;
  return false;
}
