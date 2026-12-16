// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/analytics_event.h"

#include <stdlib.h>

#include <chrono>
#include <cstdint>
#include <string>
#include <string_view>
#include <variant>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/client/analytics_reporter.h"
#include "src/developer/debug/zxdb/client/remote_api_test.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/common/scoped_test_env.h"

namespace zxdb {

class AnalyticsEventTest : public RemoteAPITest {};

TEST_F(AnalyticsEventTest, SessionStartedRecordsRunByAgent) {
  for (bool run_by_agent : {true, false}) {
    SessionStarted event("1234");
    event.SetRunByAgent(run_by_agent);

    ASSERT_TRUE(event.parameters_opt());
    auto parameters = *event.parameters_opt();

    ASSERT_NE(parameters.find("is_agent_env"), parameters.end());
    EXPECT_EQ(std::get<bool>(parameters.find("is_agent_env")->second), run_by_agent);
  }
}

TEST_F(AnalyticsEventTest, DoNotLeakUsername) {
  const std::string kUsername = "BobAlice";
  ScopedTestEnv env;

  ASSERT_EQ(env.Set("USER", kUsername), 0);

  // A valid verb with an invalid argument that contains a username should be anonymized.
  CommandReport report;
  report.verb = "jump";
  report.arguments.emplace_back("/path/home/" + kUsername);

  CommandEvent event("1234");
  event.FromCommandReport(report);

  ASSERT_TRUE(event.parameters_opt());
  auto parameters = *event.parameters_opt();

  EXPECT_NE(parameters.find("argument0"), parameters.end());
  EXPECT_STREQ(std::get<std::string>(parameters.find("argument0")->second).c_str(),
               "/path/home/$USER");

  // An invalid verb prints an error message with the text verbatim from the command line, which
  // should also be anonymized. This is also important for testing that the replacement works
  // properly. The string could be enclosed in escaped double quotes by different error paths, and
  // if the username appears immediately preceding an escaped double quote, the rest of the string
  // following that would be lost without careful handling.
  report = CommandReport();
  report.err = Err("Invalid command \"pasted/with/" + kUsername + "\" is not a valid verb.");
  event = CommandEvent("6789");
  event.FromCommandReport(report);

  ASSERT_TRUE(event.parameters_opt());
  parameters = *event.parameters_opt();

  EXPECT_NE(parameters.find("error_message"), parameters.end());
  EXPECT_STREQ(std::get<std::string>(parameters.find("error_message")->second).c_str(),
               "Invalid command \"pasted/with/$USER\" is not a valid verb.");

  // Edge cases.
  report = CommandReport();
  report.err = Err(kUsername + " error.");
  event = CommandEvent("1357");
  event.FromCommandReport(report);

  ASSERT_TRUE(event.parameters_opt());
  parameters = *event.parameters_opt();

  EXPECT_NE(parameters.find("error_message"), parameters.end());
  EXPECT_STREQ(std::get<std::string>(parameters.find("error_message")->second).c_str(),
               "$USER error.");

  report = CommandReport();
  report.err = Err("Error: " + kUsername);
  event = CommandEvent("0246");
  event.FromCommandReport(report);

  ASSERT_TRUE(event.parameters_opt());
  parameters = *event.parameters_opt();

  EXPECT_NE(parameters.find("error_message"), parameters.end());
  EXPECT_STREQ(std::get<std::string>(parameters.find("error_message")->second).c_str(),
               "Error: $USER");

  report = CommandReport();
  report.err = Err(kUsername);
  event = CommandEvent("9876");
  event.FromCommandReport(report);

  ASSERT_TRUE(event.parameters_opt());
  parameters = *event.parameters_opt();

  EXPECT_NE(parameters.find("error_message"), parameters.end());
  EXPECT_STREQ(std::get<std::string>(parameters.find("error_message")->second).c_str(), "$USER");

  // The username should be escaped every time that it appears in the string.
  report = CommandReport();
  report.err = Err(kUsername + " " + kUsername);
  event = CommandEvent("4321");
  event.FromCommandReport(report);

  ASSERT_TRUE(event.parameters_opt());
  parameters = *event.parameters_opt();

  EXPECT_NE(parameters.find("error_message"), parameters.end());
  EXPECT_STREQ(std::get<std::string>(parameters.find("error_message")->second).c_str(),
               "$USER $USER");

  report = CommandReport();
  report.err = Err(kUsername + kUsername);
  event = CommandEvent("1000");
  event.FromCommandReport(report);

  ASSERT_TRUE(event.parameters_opt());
  parameters = *event.parameters_opt();

  EXPECT_NE(parameters.find("error_message"), parameters.end());
  EXPECT_STREQ(std::get<std::string>(parameters.find("error_message")->second).c_str(),
               "$USER$USER");
}

namespace {

class DapAnalyticsReporterTest : public RemoteAPITest {
 public:
  void TearDown() override {
    session().analytics().SetDapRequestObserverForTesting({});
    session().analytics().SetDapEventSummaryObserverForTesting({});
    RemoteAPITest::TearDown();
  }
};

TEST(ObfuscateUserTest, ReplacesAllOccurrencesAndPreservesSuffix) {
  ScopedTestEnv env;
  ASSERT_EQ(env.Set("USER", "BobAlice"), 0);

  struct TestCase {
    std::string_view input;
    std::string_view expected;
  };
  const std::vector<TestCase> kCases = {
      // Middle-of-string replacement must preserve suffixes longer than 40 characters.
      {
          .input = "/home/BobAlice/projects/fuchsia/src/developer/debug/zxdb/client/"
                   "analytics_event.cc:123",
          .expected =
              "/home/$USER/projects/fuchsia/src/developer/debug/zxdb/client/analytics_event.cc:123",
      },
      // An escaped double quote immediately after the username must not truncate the tail.
      {
          .input = "Error in \\\"/tmp/BobAlice\\\" while loading symbols from build directory",
          .expected = "Error in \\\"/tmp/$USER\\\" while loading symbols from build directory",
      },
      {.input = "BobAlice", .expected = "$USER"},
      {.input = "BobAlice failed early", .expected = "$USER failed early"},
      {.input = "Failed for BobAlice", .expected = "Failed for $USER"},
      {
          .input = "BobAlice met BobAlice and BobAliceBobAlice",
          .expected = "$USER met $USER and $USER$USER",
      },
  };

  for (const auto& test_case : kCases) {
    EXPECT_EQ(ObfuscateUser(test_case.input), test_case.expected) << "input=" << test_case.input;
  }
}

TEST(ObfuscateUserTest, HandlesEmptyUnsetAndSelfReferentialEnv) {
  ScopedTestEnv env;

  ASSERT_EQ(env.Set("USER", ""), 0);
  EXPECT_EQ(ObfuscateUser("/home/alice/project/main.cc"), "/home/alice/project/main.cc");
  EXPECT_EQ(ObfuscateUser(""), "");

  ASSERT_EQ(env.Unset("USER"), 0);
  EXPECT_EQ(ObfuscateUser("/home/alice/project/main.cc"), "/home/alice/project/main.cc");

  ASSERT_EQ(env.Set("USER", "USER"), 0);
  EXPECT_EQ(ObfuscateUser("USER /home/USER/USER"), "$USER /home/$USER/$USER");
}

TEST(DapAnalyticsEventTest, DapRequestEventPopulatesGa4Parameters) {
  DapRequestReport report;
  report.request = "attach";
  report.duration = std::chrono::milliseconds(42);
  report.has_error = true;
  report.cancelled = true;

  DapRequestEvent event("session-abc");
  event.FromDapRequestReport(report);

  EXPECT_EQ(event.name(), "dap_request");
  ASSERT_TRUE(event.parameters_opt().has_value());
  const auto& params = *event.parameters_opt();
  EXPECT_EQ(params.size(), 5u);

  EXPECT_EQ(std::get<std::string>(params.at("session_id")), "session-abc");
  EXPECT_EQ(std::get<std::string>(params.at("request")), "attach");
  EXPECT_EQ(std::get<int64_t>(params.at("duration_ms")), 42);
  EXPECT_TRUE(std::get<bool>(params.at("has_error")));
  EXPECT_TRUE(std::get<bool>(params.at("cancelled")));
}

TEST(DapAnalyticsEventTest, DapEventSummaryTotalsAndPopulatesAll15Counters) {
  const DapEventSummaryReport empty_report;
  EXPECT_EQ(empty_report.TotalCount(), 0);

  DapEventSummaryReport report;
  report.initialized_count = 1;
  report.process_count = 2;
  report.stopped_breakpoint_count = 3;
  report.stopped_exception_count = 4;
  report.stopped_pause_count = 5;
  report.stopped_step_count = 6;
  report.stopped_other_count = 7;
  report.process_stopped_count = 8;
  report.thread_event_count = 9;
  report.breakpoint_event_count = 10;
  report.tracepoint_hit_count = 11;
  report.async_backtrace_update_count = 12;
  report.invalidated_count = 13;
  report.exited_count = 14;
  report.terminated_count = 15;
  EXPECT_EQ(report.TotalCount(), 120);

  DapEventSummary event("session-xyz");
  event.FromDapEventSummaryReport(report);

  EXPECT_EQ(event.name(), "dap_event_summary");
  ASSERT_TRUE(event.parameters_opt().has_value());
  const auto& params = *event.parameters_opt();
  EXPECT_EQ(params.size(), 16u);
  EXPECT_EQ(std::get<std::string>(params.at("session_id")), "session-xyz");
  EXPECT_EQ(std::get<int64_t>(params.at("initialized_count")), 1);
  EXPECT_EQ(std::get<int64_t>(params.at("process_count")), 2);
  EXPECT_EQ(std::get<int64_t>(params.at("stopped_breakpoint_count")), 3);
  EXPECT_EQ(std::get<int64_t>(params.at("stopped_exception_count")), 4);
  EXPECT_EQ(std::get<int64_t>(params.at("stopped_pause_count")), 5);
  EXPECT_EQ(std::get<int64_t>(params.at("stopped_step_count")), 6);
  EXPECT_EQ(std::get<int64_t>(params.at("stopped_other_count")), 7);
  EXPECT_EQ(std::get<int64_t>(params.at("process_stopped_count")), 8);
  EXPECT_EQ(std::get<int64_t>(params.at("thread_event_count")), 9);
  EXPECT_EQ(std::get<int64_t>(params.at("breakpoint_event_count")), 10);
  EXPECT_EQ(std::get<int64_t>(params.at("tracepoint_hit_count")), 11);
  EXPECT_EQ(std::get<int64_t>(params.at("async_backtrace_update_count")), 12);
  EXPECT_EQ(std::get<int64_t>(params.at("invalidated_count")), 13);
  EXPECT_EQ(std::get<int64_t>(params.at("exited_count")), 14);
  EXPECT_EQ(std::get<int64_t>(params.at("terminated_count")), 15);
}

TEST_F(DapAnalyticsReporterTest, ReportDapEventSummarySkipsEmptyReports) {
  std::vector<DapEventSummaryReport> observed;
  session().analytics().SetDapEventSummaryObserverForTesting(
      [&observed](const DapEventSummaryReport& report) { observed.push_back(report); });

  const DapEventSummaryReport empty_report;
  session().analytics().ReportDapEventSummary(empty_report);
  EXPECT_TRUE(observed.empty());

  DapEventSummaryReport non_empty_report;
  non_empty_report.initialized_count = 1;
  non_empty_report.terminated_count = 2;
  session().analytics().ReportDapEventSummary(non_empty_report);

  ASSERT_EQ(observed.size(), 1u);
  EXPECT_EQ(observed[0].initialized_count, 1);
  EXPECT_EQ(observed[0].terminated_count, 2);
  EXPECT_EQ(observed[0].TotalCount(), 3);
}

TEST_F(AnalyticsEventTest, SessionConnectedRemoteType) {
  struct Case {
    SessionConnected::RemoteType type;
    const char* expected;
  };
  const Case kCases[] = {
      {.type = SessionConnected::RemoteType::kRemoteAgent, .expected = "remote agent"},
      {.type = SessionConnected::RemoteType::kLocalAgent, .expected = "local agent"},
      {.type = SessionConnected::RemoteType::kMinidump, .expected = "minidump"},
      {.type = SessionConnected::RemoteType::kZxdump, .expected = "zxdump"},
  };

  for (const auto& c : kCases) {
    SessionConnected event("1234");
    event.SetRemoteType(c.type);

    ASSERT_TRUE(event.parameters_opt());
    auto parameters = *event.parameters_opt();
    auto found = parameters.find("remote_type");
    ASSERT_NE(found, parameters.end());
    EXPECT_EQ(std::get<std::string>(found->second), c.expected);
  }
}

}  // namespace
}  // namespace zxdb
