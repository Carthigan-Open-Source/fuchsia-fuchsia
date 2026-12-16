// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/starnix/tests/selinux/userspace/audit_checker.h"

#include <string>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/audit.h>

namespace {

using Action = AuditChecker::AuditLogCollector::Action;
using AuditLogCollector = AuditChecker::AuditLogCollector;
using AuditLogEntry = AuditChecker::AuditLogEntry;

constexpr char kStart[] = "SENTINEL_START:42:1:";
constexpr char kEnd[] = "SENTINEL_END:42:1:";
constexpr char kFlush[] = "SENTINEL_FLUSH:42:1:";

std::pair<uint16_t, std::string> Avc(const std::string& stamp, const std::string& perm) {
  return {AUDIT_AVC, "audit(" + stamp + "): avc:  denied  { " + perm +
                         " } for  pid=138 comm=\"perf_event_bin\" "
                         "scontext=test_u:test_r:s_t:s0 tcontext=test_u:test_r:t_t:s0 "
                         "tclass=perf_event permissive=0"};
}

std::pair<uint16_t, std::string> UserAvc(const std::string& stamp, const std::string& msg) {
  return {AUDIT_USER_AVC, "audit(" + stamp + "): pid=100 msg='" + msg + "'"};
}

AuditLogEntry Expected(const std::string& perm) {
  return AuditLogEntry{
      .denied = true,
      .permission = {perm},
      .scontext = "test_u:test_r:s_t:s0",
      .tcontext = "test_u:test_r:t_t:s0",
      .tclass = "perf_event",
      .permissive = false,
  };
}

TEST(AuditCheckerTest, ParseAuditSerial) {
  EXPECT_EQ(AuditChecker::ParseAuditSerial("audit(1796217949.016:725): avc:  denied"), 725u);
  EXPECT_EQ(AuditChecker::ParseAuditSerial("audit(0.000:1): SENTINEL_START:42:1:"), 1u);
  EXPECT_EQ(
      AuditChecker::ParseAuditSerial("audit(18446744073709551615.999:18446744073709551615): x"),
      UINT64_MAX);

  for (const char* invalid : {
           "",
           "avc: denied { read }",
           "msg=audit(1.000:1): test",
           "audit(.000:1): test",
           "audit(1.00:1): test",
           "audit(1.0000:1): test",
           "audit(1.000:): test",
           "audit(1.000:1) missing colon",
           "audit(1.000:1)",
           "audit(-1.000:1): test",
           "audit(99999999999999999999.000:1): x",
           "audit(1.000:99999999999999999999): x",
       }) {
    EXPECT_FALSE(AuditChecker::ParseAuditSerial(invalid).has_value()) << invalid;
  }
}

TEST(AuditCheckerTest, InOrderDeliveryDoesNotFlush) {
  AuditLogCollector collector(kStart, kEnd, kFlush);
  for (const auto& [msg, expected_action] : {
           std::pair{UserAvc("100.001:10", kStart), Action::kContinue},
           std::pair{Avc("100.001:11", "kernel"), Action::kContinue},
           std::pair{UserAvc("100.001:12", kEnd), Action::kDone},
       }) {
    EXPECT_EQ(collector.ProcessMessage(msg.first, msg.second), expected_action);
  }

  auto res = collector.Finish();
  ASSERT_TRUE(res.is_ok()) << res.error_value();
  EXPECT_THAT(res.value().parsed, testing::ElementsAre(Expected("kernel")));
}

TEST(AuditCheckerTest, OutOfOrderEndBeforeStartFlushesAndOrders) {
  // Simulates `avc2` + `end` arriving before delayed `start` + `avc1`, followed by `flush`.
  AuditLogCollector collector(kStart, kEnd, kFlush);
  const std::vector<std::pair<std::pair<uint16_t, std::string>, Action>> steps = {
      {Avc("1796217949.016:726", "cpu"), Action::kContinue},
      {UserAvc("1796217949.016:727", kEnd), Action::kContinue},
      {UserAvc("1796217949.016:724", kStart), Action::kSendFlush},
      {Avc("1796217949.016:725", "kernel"), Action::kContinue},
      {UserAvc("1796217949.016:728", kFlush), Action::kDone},
  };
  for (const auto& [msg, expected_action] : steps) {
    EXPECT_EQ(collector.ProcessMessage(msg.first, msg.second), expected_action);
  }

  auto res = collector.Finish();
  ASSERT_TRUE(res.is_ok()) << res.error_value();
  EXPECT_THAT(res.value().parsed, testing::ElementsAre(Expected("kernel"), Expected("cpu")));
}

TEST(AuditCheckerTest, FiltersOutsideWindowIgnoresStaleSentinelsAndStablySorts) {
  AuditLogCollector collector(kStart, kEnd, kFlush);
  const std::vector<std::pair<uint16_t, std::string>> messages = {
      // Stale sentinels with prefix-similar ID `:10:` vs `:1:`.
      UserAvc("100.000:5", "SENTINEL_START:42:10:"),
      UserAvc("100.000:6", "SENTINEL_END:42:10:"),
      // Pre-start AVC arriving before `start`.
      Avc("100.000:9", "read"),
      UserAvc("100.500:10", kStart),
      // Unrelated user AVC from test body.
      UserAvc("100.500:11", "GENERIC_MESSAGE"),
      // Pre-start AVC arriving late (after `start`), even with a later wall-clock timestamp.
      Avc("100.600:8", "write"),
      // Later serial arriving ahead of earlier ones, despite a backward wall-clock step.
      Avc("100.200:14", "open"),
      // Two records sharing the same serial preserve relative arrival order.
      Avc("100.300:12", "kernel"),
      Avc("100.300:12", "cpu"),
      // Post-end AVC arriving early.
      Avc("100.100:20", "tracepoint"),
      UserAvc("100.250:15", kEnd),
  };

  Action last_action = Action::kContinue;
  for (const auto& [type, msg] : messages) {
    auto action = collector.ProcessMessage(type, msg);
    ASSERT_TRUE(action.is_ok()) << action.error_value();
    last_action = action.value();
  }
  EXPECT_EQ(last_action, Action::kDone);

  auto res = collector.Finish();
  ASSERT_TRUE(res.is_ok()) << res.error_value();
  EXPECT_THAT(res.value().parsed,
              testing::ElementsAre(Expected("kernel"), Expected("cpu"), Expected("open")));
}

TEST(AuditCheckerTest, RejectsMissingOrInvertedSentinels) {
  AuditLogCollector missing_start(kStart, kEnd, kFlush);
  auto [end_type, end_msg] = UserAvc("100.001:12", kEnd);
  EXPECT_EQ(missing_start.ProcessMessage(end_type, end_msg), Action::kContinue);
  EXPECT_TRUE(missing_start.Finish().is_error());

  AuditLogCollector inverted(kStart, kEnd, kFlush);
  auto [start_type, start_msg] = UserAvc("100.001:15", kStart);
  auto [early_end_type, early_end_msg] = UserAvc("100.002:10", kEnd);
  EXPECT_EQ(inverted.ProcessMessage(start_type, start_msg), Action::kContinue);
  EXPECT_EQ(inverted.ProcessMessage(early_end_type, early_end_msg), Action::kDone);
  EXPECT_TRUE(inverted.Finish().is_error());
}

}  // namespace
