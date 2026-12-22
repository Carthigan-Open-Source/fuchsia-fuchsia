// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachment_providers.h"

#include <fidl/fuchsia.boot/cpp/fidl.h>
#include <fidl/fuchsia.feedback.internal/cpp/fidl.h>
#include <lib/async/cpp/executor.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fpromise/promise.h>
#include <lib/inspect/cpp/vmo/types.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/vfs/cpp/service.h>
#include <lib/zx/channel.h>
#include <lib/zx/job.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback/config.h"
#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback/previous_boot_logs/multi_previous_boot_logs.h"
#include "src/developer/forensics/feedback/previous_boot_logs/single_previous_boot_logs.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/inspect_data_budget.h"
#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/stubs/zxdump_collector.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/cobalt/logger.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/developer/forensics/utils/inspect_node_manager.h"
#include "src/developer/forensics/utils/redact/redactor.h"
#include "src/developer/forensics/utils/storage_size.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::IsEmpty;
using ::testing::IsSupersetOf;
using ::testing::Pair;
using ::testing::UnorderedElementsAre;
using ::testing::UnorderedElementsAreArray;

class CallbackAttachmentProvider : public AttachmentProvider {
 public:
  CallbackAttachmentProvider(AttachmentKey key, ::fit::function<void()> on_get)
      : key_(std::move(key)), on_get_(std::move(on_get)) {}

  AttachmentKeys GetKeys() const override { return {key_}; }

  ::fpromise::promise<AttachmentDataMap> Get(uint64_t ticket) override {
    on_get_();
    return ::fpromise::make_ok_promise(MakeAttachmentDataMap(key_, AttachmentData("value")));
  }

  void ForceCompletion(uint64_t ticket, Error error) override {}

 private:
  AttachmentKey key_;
  ::fit::function<void()> on_get_;
};

bool HasPendingMessage(const zx::channel& channel) {
  zx_signals_t observed = 0;
  return channel.is_valid() &&
         channel.wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), &observed) == ZX_OK &&
         (observed & ZX_CHANNEL_READABLE) != 0;
}

class AttachmentProvidersTest : public UnitTestFixture {
 public:
  AttachmentProvidersTest()
      : executor_(dispatcher()),
        cobalt_(dispatcher(), services(), &clock_),
        redactor_(inspect::BoolProperty{}),
        inspect_node_manager_(&InspectRoot()),
        inspect_data_budget_(/*limit_data=*/false, &inspect_node_manager_, &cobalt_) {}

 protected:
  AttachmentProviders MakeMultiBootProviders(const size_t max_previous_boots,
                                             const std::set<std::string>& allowlist) {
    auto previous_boot_logs = std::make_unique<MultiPreviousBootLogs>(
        dispatcher(), &clock_, /*persisted_logs_total_size=*/StorageSize::Kilobytes(512),
        max_previous_boots, /*max_previous_boot_age_uptime=*/zx::hour(24), temp_dir_.path());
    return MakeProviders(std::move(previous_boot_logs), allowlist,
                         /*system_log_recorder_services=*/nullptr);
  }

  AttachmentProviders MakeSingleBootProviders(const std::set<std::string>& allowlist) {
    auto previous_boot_logs = std::make_unique<SinglePreviousBootLogs>(
        dispatcher(), &clock_, /*max_previous_boot_age_uptime=*/zx::hour(24),
        files::JoinPath(temp_dir_.path(), "previous_boot_log.txt"),
        /*utc_boot_difference=*/std::nullopt);
    return MakeProviders(std::move(previous_boot_logs), allowlist,
                         /*system_log_recorder_services=*/nullptr);
  }

  AttachmentProviders MakeProviders(
      std::unique_ptr<AttachmentProvider> previous_boot_logs,
      const std::set<std::string>& allowlist,
      std::shared_ptr<sys::ServiceDirectory> system_log_recorder_services) {
    return AttachmentProviders(dispatcher(), services(), std::move(system_log_recorder_services),
                               std::move(previous_boot_logs), &clock_, &redactor_,
                               &inspect_data_budget_, allowlist, &cobalt_, zx::job());
  }

  Attachments Run(::fpromise::promise<Attachments> promise) {
    Attachments attachments;
    bool completed = false;
    executor_.schedule_task(promise
                                .and_then([&attachments, &completed](Attachments& result) {
                                  attachments = std::move(result);
                                  completed = true;
                                })
                                .or_else([] { FX_LOGS(FATAL) << "Unreachable branch"; }));
    RunLoopUntilIdle();
    FX_CHECK(completed);
    return attachments;
  }

  Attachments Collect(AttachmentProviders& providers) {
    return Run(providers.GetAttachmentManager()->GetAttachments(zx::duration::infinite()));
  }

  timekeeper::TestClock& Clock() { return clock_; }
  const std::string& TempDirPath() { return temp_dir_.path(); }

 private:
  async::Executor executor_;
  timekeeper::TestClock clock_;
  cobalt::Logger cobalt_;
  IdentityRedactor redactor_;
  InspectNodeManager inspect_node_manager_;
  feedback_data::InspectDataBudget inspect_data_budget_;
  files::ScopedTempDir temp_dir_;
};

TEST_F(AttachmentProvidersTest, DoesNotExpandExactPreviousBootLogsKey) {
  AttachmentProviders providers = MakeMultiBootProviders(
      /*max_previous_boots=*/2, {feedback_data::kAttachmentLogSystemPrevious});

  EXPECT_THAT(providers.Allowlist(),
              UnorderedElementsAre(feedback_data::kAttachmentLogSystemPrevious));

  EXPECT_THAT(Collect(providers),
              UnorderedElementsAre(Pair(feedback_data::kAttachmentLogSystemPrevious,
                                        AttachmentValueIs(Error::kMissingValue))));
}

TEST_F(AttachmentProvidersTest, MatchesPreviousBootPatternsWithMultiBootLogs) {
  AttachmentProviders providers = MakeMultiBootProviders(
      /*max_previous_boots=*/2, {
                                    feedback_data::kAttachmentLogSystemPrevious,
                                    "log.system.previous_boot_*.txt",
                                    "annotations.previous_boot*.json",
                                    feedback_data::kAttachmentProcessTree,
                                });

  EXPECT_THAT(providers.Allowlist(),
              UnorderedElementsAre(
                  feedback_data::kAttachmentLogSystemPrevious, "log.system.previous_boot_2.txt",
                  feedback_data::kAttachmentAnnotationsPreviousBoot,
                  "annotations.previous_boot_2.json", feedback_data::kAttachmentProcessTree));

  EXPECT_THAT(
      Collect(providers),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious,
               AttachmentValueIs(Error::kMissingValue)),
          Pair("log.system.previous_boot_2.txt", AttachmentValueIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentValueIs(Error::kMissingValue)),
          Pair("annotations.previous_boot_2.json", AttachmentValueIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentProcessTree, AttachmentValueIs(Error::kMissingValue))));
}

TEST_F(AttachmentProvidersTest, MatchesPreviousBootPatternsWithSingleBootLogs) {
  ASSERT_TRUE(
      files::WriteFile(files::JoinPath(TempDirPath(), "previous_boot_log.txt"), "previous log"));

  AttachmentProviders providers = MakeSingleBootProviders({
      feedback_data::kAttachmentLogSystemPrevious,
      "log.system.previous_boot_*.txt",
      "annotations.previous_boot*.json",
  });

  EXPECT_THAT(providers.Allowlist(),
              UnorderedElementsAre(feedback_data::kAttachmentLogSystemPrevious));

  EXPECT_THAT(Collect(providers),
              UnorderedElementsAre(Pair(feedback_data::kAttachmentLogSystemPrevious,
                                        AttachmentValueIs("previous log"))));
}

TEST_F(AttachmentProvidersTest, DefaultSnapshotConfigMatchesAllMultiPreviousBootLogsKeys) {
  const std::optional<SnapshotConfig> config =
      GetSnapshotConfig("/pkg/data/snapshot/configs/default.json");
  ASSERT_TRUE(config.has_value());

  auto previous_boot_logs = std::make_unique<MultiPreviousBootLogs>(
      dispatcher(), &Clock(), /*persisted_logs_total_size=*/StorageSize::Kilobytes(512),
      /*max_previous_boots=*/10, /*max_previous_boot_age_uptime=*/zx::hour(24), TempDirPath());
  const AttachmentKeys previous_boot_keys = previous_boot_logs->GetKeys();
  ASSERT_EQ(previous_boot_keys.size(), 20u);

  AttachmentProviders providers =
      MakeProviders(std::move(previous_boot_logs), config->attachment_allowlist,
                    /*system_log_recorder_services=*/nullptr);

  EXPECT_THAT(providers.Allowlist(), IsSupersetOf(previous_boot_keys));

  AttachmentKeys expected_allowlist = {
      feedback_data::kAttachmentKernelBootOptions,   feedback_data::kAttachmentInspect,
      feedback_data::kAttachmentInspectPreviousBoot, feedback_data::kAttachmentLogKernelPrevious,
      feedback_data::kAttachmentLogKernel,           feedback_data::kAttachmentLogSerialPrevious,
      feedback_data::kAttachmentLogSystem,           feedback_data::kAttachmentProcessTree,
  };
  expected_allowlist.insert(previous_boot_keys.begin(), previous_boot_keys.end());
  EXPECT_THAT(providers.Allowlist(), UnorderedElementsAreArray(expected_allowlist));
}

TEST_F(AttachmentProvidersTest, DefaultSnapshotConfigWithSinglePreviousBootLogs) {
  const std::optional<SnapshotConfig> config =
      GetSnapshotConfig("/pkg/data/snapshot/configs/default.json");
  ASSERT_TRUE(config.has_value());

  AttachmentProviders providers = MakeSingleBootProviders(config->attachment_allowlist);

  EXPECT_THAT(
      providers.Allowlist(),
      UnorderedElementsAre(
          feedback_data::kAttachmentKernelBootOptions, feedback_data::kAttachmentInspect,
          feedback_data::kAttachmentInspectPreviousBoot,
          feedback_data::kAttachmentLogKernelPrevious, feedback_data::kAttachmentLogKernel,
          feedback_data::kAttachmentLogSerialPrevious, feedback_data::kAttachmentLogSystemPrevious,
          feedback_data::kAttachmentLogSystem, feedback_data::kAttachmentProcessTree));
}

TEST_F(AttachmentProvidersTest, StartsAsyncProvidersBeforePreviousBootLogs) {
  zx::channel kernel_log_channel;
  zx::channel system_log_channel;
  zx::channel inspect_channel;

  InjectServiceProvider(std::make_unique<vfs::Service>([&kernel_log_channel](zx::channel channel) {
                          kernel_log_channel = std::move(channel);
                        }),
                        fidl::DiscoverableProtocolName<fuchsia_boot::ReadOnlyLog>);
  InjectServiceProvider(std::make_unique<vfs::Service>([&system_log_channel](zx::channel channel) {
                          system_log_channel = std::move(channel);
                        }),
                        fuchsia_feedback_internal::SystemLogRecorder::kDiscoverableName);
  InjectServiceProvider(std::make_unique<vfs::Service>([&inspect_channel](zx::channel channel) {
                          inspect_channel = std::move(channel);
                        }),
                        feedback_data::kArchiveAccessorName);

  bool previous_boot_logs_called = false;
  bool kernel_log_started = false;
  bool system_log_started = false;
  bool inspect_started = false;

  auto previous_boot_logs = std::make_unique<CallbackAttachmentProvider>(
      feedback_data::kAttachmentLogSystemPrevious, [&] {
        previous_boot_logs_called = true;
        kernel_log_started = HasPendingMessage(kernel_log_channel);
        system_log_started = HasPendingMessage(system_log_channel);
        inspect_started = HasPendingMessage(inspect_channel);
      });

  AttachmentProviders providers = MakeProviders(std::move(previous_boot_logs),
                                                {
                                                    feedback_data::kAttachmentLogKernel,
                                                    feedback_data::kAttachmentLogSystem,
                                                    feedback_data::kAttachmentInspect,
                                                    feedback_data::kAttachmentLogSystemPrevious,
                                                },
                                                services());

  // Deliver the service connections opened by the async providers' constructors.
  RunLoopUntilIdle();
  ASSERT_TRUE(kernel_log_channel.is_valid());
  ASSERT_TRUE(system_log_channel.is_valid());
  ASSERT_TRUE(inspect_channel.is_valid());
  ASSERT_FALSE(HasPendingMessage(kernel_log_channel));
  ASSERT_FALSE(HasPendingMessage(system_log_channel));
  ASSERT_FALSE(HasPendingMessage(inspect_channel));

  ::fpromise::promise<Attachments> promise =
      providers.GetAttachmentManager()->GetAttachments(zx::duration::infinite());

  EXPECT_TRUE(previous_boot_logs_called);
  EXPECT_TRUE(kernel_log_started);
  EXPECT_TRUE(system_log_started);
  EXPECT_TRUE(inspect_started);

  // Close the server channels so the pending FIDL calls complete cleanly with connection errors.
  kernel_log_channel.reset();
  system_log_channel.reset();
  inspect_channel.reset();
  Run(std::move(promise));
}

TEST_F(AttachmentProvidersTest, RunsPreviousBootLogsBeforeSmallerSyncProviders) {
  auto cleanup =
      ::fit::defer([] { files::DeletePath(kPreviousBootInspectPath, /*recursive=*/false); });
  ASSERT_TRUE(files::WriteFile(kPreviousBootInspectPath, "[]"));

  auto previous_boot_logs = std::make_unique<CallbackAttachmentProvider>(
      feedback_data::kAttachmentLogSystemPrevious,
      [this] { Clock().SetMonotonic(Clock().MonotonicNow() + zx::sec(5)); });

  AttachmentProviders providers = MakeProviders(std::move(previous_boot_logs),
                                                {
                                                    feedback_data::kAttachmentLogSystemPrevious,
                                                    feedback_data::kAttachmentInspectPreviousBoot,
                                                    feedback_data::kAttachmentLogKernelPrevious,
                                                    feedback_data::kAttachmentLogSerialPrevious,
                                                    feedback_data::kAttachmentKernelBootOptions,
                                                    feedback_data::kAttachmentProcessTree,
                                                },
                                                /*system_log_recorder_services=*/nullptr);

  const Attachments attachments = Collect(providers);

  EXPECT_EQ(attachments.at(feedback_data::kAttachmentLogSystemPrevious).CollectionDuration(),
            zx::sec(5));
  EXPECT_THAT(attachments.at(feedback_data::kAttachmentInspectPreviousBoot),
              AttachmentValueIs("[]"));
  EXPECT_EQ(attachments.at(feedback_data::kAttachmentInspectPreviousBoot).CollectionDuration(),
            zx::sec(0));
  EXPECT_EQ(attachments.at(feedback_data::kAttachmentLogKernelPrevious).CollectionDuration(),
            zx::sec(0));
  EXPECT_EQ(attachments.at(feedback_data::kAttachmentLogSerialPrevious).CollectionDuration(),
            zx::sec(0));
  EXPECT_EQ(attachments.at(feedback_data::kAttachmentKernelBootOptions).CollectionDuration(),
            zx::sec(0));
  EXPECT_EQ(attachments.at(feedback_data::kAttachmentProcessTree).CollectionDuration(), zx::sec(0));
}

TEST_F(AttachmentProvidersTest, CollectsStarnixDumpOnlyWhenRequested) {
  const std::string payload("\x28\xb5\x2f\xfd\x00\x01\xff\xfe", 8);
  stubs::ZxdumpCollector collector;
  collector.SetDumpData(payload);
  InjectServiceProvider(&collector);

  AttachmentProviders providers =
      MakeMultiBootProviders(/*max_previous_boots=*/0, /*allowlist=*/{});
  EXPECT_THAT(providers.Allowlist(), IsEmpty());

  EXPECT_THAT(Collect(providers), IsEmpty());
  EXPECT_EQ(collector.connections(), 0u);
  EXPECT_EQ(collector.collect_calls(), 0u);

  const Attachments attachments = Run(providers.GetAttachmentManager()->GetAttachments(
      zx::duration::infinite(), {feedback_data::kAttachmentStarnixZxdump}));
  EXPECT_THAT(attachments, UnorderedElementsAre(Pair(feedback_data::kAttachmentStarnixZxdump,
                                                     AttachmentValueIs(payload))));
  EXPECT_EQ(collector.connections(), 1u);
  EXPECT_EQ(collector.collect_calls(), 1u);
}

}  // namespace
}  // namespace forensics::feedback
