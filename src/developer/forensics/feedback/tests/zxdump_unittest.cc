// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachments/zxdump.h"

#include <fidl/fuchsia.debugger.internal/cpp/fidl.h>
#include <lib/async/cpp/executor.h>
#include <lib/fpromise/result.h>
#include <zircon/errors.h>

#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/stubs/zxdump_collector.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/errors.h"

namespace forensics::feedback {
namespace {

using fuchsia_debugger_internal::CollectError;
using fuchsia_debugger_internal::DumpMode;
using ::testing::ElementsAre;

class StarnixDumpTest : public UnitTestFixture {
 public:
  StarnixDumpTest() : executor_(dispatcher()) {}

 protected:
  void StartCollect(StarnixDump& provider, uint64_t ticket, AttachmentData& result,
                    bool& completed) {
    executor_.schedule_task(provider.Get(ticket)
                                .and_then([&result, &completed](AttachmentDataMap& res) {
                                  result =
                                      std::move(res.at(feedback_data::kAttachmentStarnixZxdump));
                                  completed = true;
                                })
                                .or_else([] { FX_LOGS(FATAL) << "Unreachable branch"; }));
  }

  AttachmentData Collect(StarnixDump& provider, uint64_t ticket = 1) {
    AttachmentData result(Error::kNotSet);
    bool completed = false;
    StartCollect(provider, ticket, result, completed);
    RunLoopUntilIdle();
    FX_CHECK(completed);
    return result;
  }

 private:
  async::Executor executor_;
};

TEST_F(StarnixDumpTest, CheckKeys) {
  StarnixDump provider(dispatcher(), services());
  EXPECT_THAT(provider.GetKeys(), ElementsAre(feedback_data::kAttachmentStarnixZxdump));
}

TEST_F(StarnixDumpTest, ConnectsLazilyAndReturnsBinaryPayload) {
  stubs::ZxdumpCollector stub_collector;
  // Include embedded null bytes and non-UTF-8 bytes to verify binary safety.
  const std::string binary_payload("\x28\xb5\x2f\xfd\x00\x01\xff\xfe", 8);
  stub_collector.SetDumpData(binary_payload);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  RunLoopUntilIdle();
  EXPECT_EQ(stub_collector.connections(), 0u);

  const AttachmentData result = Collect(provider);
  EXPECT_EQ(stub_collector.connections(), 1u);
  EXPECT_EQ(stub_collector.collect_calls(), 1u);
  EXPECT_TRUE(stub_collector.last_is_starnix_target());
  EXPECT_EQ(stub_collector.last_mode(), DumpMode::kStacksOnly);
  EXPECT_THAT(result, AttachmentDataIs(binary_payload));
  EXPECT_EQ(stub_collector.active_bindings(), 0u);
}

TEST_F(StarnixDumpTest, ForceCompletionClosesChannelToCancelServerWork) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetHoldCompleter(true);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  AttachmentData result(Error::kNotSet);
  bool completed = false;
  StartCollect(provider, /*ticket=*/42, result, completed);
  RunLoopUntilIdle();
  EXPECT_FALSE(completed);
  EXPECT_EQ(stub_collector.collect_calls(), 1u);
  EXPECT_EQ(stub_collector.active_bindings(), 1u);

  provider.ForceCompletion(/*ticket=*/42, Error::kTimeout);
  RunLoopUntilIdle();
  EXPECT_TRUE(completed);
  EXPECT_THAT(result, AttachmentDataIs(Error::kTimeout));
  EXPECT_EQ(stub_collector.active_bindings(), 0u);
}

TEST_F(StarnixDumpTest, ForceCompletionOnUnknownAndCompletedTicketIsNoOp) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetDumpData("payload");
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  provider.ForceCompletion(/*ticket=*/99, Error::kTimeout);

  EXPECT_THAT(Collect(provider, /*ticket=*/1), AttachmentDataIs("payload"));
  provider.ForceCompletion(/*ticket=*/1, Error::kTimeout);
  RunLoopUntilIdle();
}

TEST_F(StarnixDumpTest, ConcurrentRequestsIndependentResolution) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetHoldCompleter(true);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  AttachmentData result1(Error::kNotSet);
  AttachmentData result2(Error::kNotSet);
  bool completed1 = false;
  bool completed2 = false;
  StartCollect(provider, /*ticket=*/1, result1, completed1);
  StartCollect(provider, /*ticket=*/2, result2, completed2);
  RunLoopUntilIdle();
  EXPECT_EQ(stub_collector.active_bindings(), 2u);

  provider.ForceCompletion(/*ticket=*/1, Error::kTimeout);
  RunLoopUntilIdle();
  EXPECT_TRUE(completed1);
  EXPECT_THAT(result1, AttachmentDataIs(Error::kTimeout));
  EXPECT_FALSE(completed2);
  EXPECT_EQ(stub_collector.active_bindings(), 1u);

  stub_collector.CompleteHeld(/*index=*/1, "payload2");
  RunLoopUntilIdle();
  EXPECT_TRUE(completed2);
  EXPECT_THAT(result2, AttachmentDataIs("payload2"));
  EXPECT_EQ(stub_collector.active_bindings(), 0u);
}

TEST_F(StarnixDumpTest, ReusingInFlightTicketChecks) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetHoldCompleter(true);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  ASSERT_DEATH(
      {
        const ::fpromise::promise<AttachmentDataMap> first = provider.Get(/*ticket=*/1);
        const ::fpromise::promise<AttachmentDataMap> second = provider.Get(/*ticket=*/1);
      },
      "Ticket used twice: ");
}

TEST_F(StarnixDumpTest, ProtocolNotAvailableReturnsNotAvailableInProduct) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetCloseOnConnect(ZX_ERR_NOT_FOUND);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  EXPECT_THAT(Collect(provider), AttachmentDataIs(Error::kNotAvailableInProduct));
}

TEST_F(StarnixDumpTest, TimedOutReturnsTimeout) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetCloseOnCollect(ZX_ERR_TIMED_OUT);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  EXPECT_THAT(Collect(provider), AttachmentDataIs(Error::kTimeout));
}

TEST_F(StarnixDumpTest, PeerClosedReturnsConnectionError) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetCloseOnCollect(ZX_ERR_PEER_CLOSED);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  EXPECT_THAT(Collect(provider), AttachmentDataIs(Error::kConnectionError));
}

struct CollectErrorCase {
  std::string name;
  CollectError collect_error;
  Error expected;
};

class StarnixDumpCollectErrorTest : public StarnixDumpTest,
                                    public ::testing::WithParamInterface<CollectErrorCase> {};

TEST_P(StarnixDumpCollectErrorTest, MapsCollectError) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetError(GetParam().collect_error);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  EXPECT_THAT(Collect(provider), AttachmentDataIs(GetParam().expected));
}

INSTANTIATE_TEST_SUITE_P(WithCollectErrors, StarnixDumpCollectErrorTest,
                         ::testing::Values(
                             CollectErrorCase{
                                 .name = "Timeout",
                                 .collect_error = CollectError::kTimeout,
                                 .expected = Error::kTimeout,
                             },
                             CollectErrorCase{
                                 .name = "TargetNotFound",
                                 .collect_error = CollectError::kTargetNotFound,
                                 .expected = Error::kMissingValue,
                             },
                             CollectErrorCase{
                                 .name = "Busy",
                                 .collect_error = CollectError::kBusy,
                                 .expected = Error::kMissingValue,
                             },
                             CollectErrorCase{
                                 .name = "OutputLimitExceeded",
                                 .collect_error = CollectError::kOutputLimitExceeded,
                                 .expected = Error::kBadValue,
                             },
                             CollectErrorCase{
                                 .name = "InvalidArgs",
                                 .collect_error = CollectError::kInvalidArgs,
                                 .expected = Error::kLogicError,
                             },
                             CollectErrorCase{
                                 .name = "Canceled",
                                 .collect_error = CollectError::kCanceled,
                                 .expected = Error::kConnectionError,
                             },
                             CollectErrorCase{
                                 .name = "InternalError",
                                 .collect_error = CollectError::kInternalError,
                                 .expected = Error::kMissingValue,
                             },
                             CollectErrorCase{
                                 .name = "Unknown",
                                 .collect_error = static_cast<CollectError>(999),
                                 .expected = Error::kMissingValue,
                             }),
                         [](const ::testing::TestParamInfo<CollectErrorCase>& info) {
                           return info.param.name;
                         });

TEST_F(StarnixDumpTest, EmptyVmoReturnsMissingValue) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetDumpData("");
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  EXPECT_THAT(Collect(provider), AttachmentDataIs(Error::kMissingValue));
}

TEST_F(StarnixDumpTest, MissingVmoReturnsBadValue) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetDumpData(std::nullopt);
  InjectServiceProvider(&stub_collector);

  StarnixDump provider(dispatcher(), services());
  EXPECT_THAT(Collect(provider), AttachmentDataIs(Error::kBadValue));
}

TEST_F(StarnixDumpTest, NullServiceDirectoryReturnsConnectionError) {
  StarnixDump provider(dispatcher(), /*services=*/nullptr);
  EXPECT_THAT(Collect(provider), AttachmentDataIs(Error::kConnectionError));
}

TEST_F(StarnixDumpTest, DestructionCancelsInFlightRequest) {
  stubs::ZxdumpCollector stub_collector;
  stub_collector.SetHoldCompleter(true);
  InjectServiceProvider(&stub_collector);

  auto provider = std::make_unique<StarnixDump>(dispatcher(), services());
  AttachmentData result(Error::kNotSet);
  bool completed = false;
  StartCollect(*provider, /*ticket=*/1, result, completed);
  RunLoopUntilIdle();
  EXPECT_EQ(stub_collector.active_bindings(), 1u);

  provider.reset();
  RunLoopUntilIdle();
  EXPECT_TRUE(completed);
  EXPECT_THAT(result, AttachmentDataIs(Error::kLogicError));
  EXPECT_EQ(stub_collector.active_bindings(), 0u);
}

}  // namespace
}  // namespace forensics::feedback
