// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.component/cpp/fidl.h>
#include <fidl/fuchsia.diagnostics.types/cpp/fidl.h>
#include <fidl/fuchsia.diagnostics/cpp/fidl.h>
#include <fidl/fuchsia.logger/cpp/fidl.h>
#include <fidl/fuchsia.memorypressure/cpp/fidl.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/dispatcher.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/diagnostics/reader/cpp/archive_reader.h>
#include <lib/diagnostics/reader/cpp/logs.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <lib/fpromise/promise.h>
#include <lib/fpromise/result.h>
#include <lib/stdcompat/string_view.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>
#include <lib/sys/component/cpp/testing/realm_builder_types.h>
#include <lib/syslog/cpp/log_level.h>
#include <lib/syslog/cpp/log_message_impl.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/result.h>
#include <zircon/errors.h>

#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <set>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <re2/re2.h>

#include "src/developer/forensics/utils/log_format.h"
#include "src/lib/diagnostics/fidl_log_message_parser/log_message.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/memory/legacy/monitor/tests/mock_pressure_provider.h"

namespace {

using component_testing::ChildRef;
using component_testing::Dictionary;
using component_testing::Directory;
using component_testing::LocalComponentImpl;
using component_testing::ParentRef;
using component_testing::Protocol;
using component_testing::RealmBuilder;
using component_testing::RealmRoot;
using component_testing::Route;
using diagnostics::fidl_log_message_parser::ConvertFormattedFxtToLogMessages;
using diagnostics::fidl_log_message_parser::LogBatchIterator;
using diagnostics::reader::LogsData;
using diagnostics::reader::LogsSubscription;
using monitor::test::MockPressureProvider;
using testing::ElementsAre;
using testing::HasSubstr;

constexpr char kMemoryMonitorChildName[] = "memory_monitor";
constexpr char kMemfsChildName[] = "memfs";
constexpr char kPressureProviderChildName[] = "pressure_provider";
constexpr char kMemoryMonitorTag[] = "memory_monitor";

// Packet size budget used to force Archivist to split an FXT snapshot across
// several VMOs. Archivist drops any item that does not fit in one packet, where
// an item is a log record preceded, for the first record of a component, by the
// manifest record carrying its moniker and URL. Dropping that first item would
// lose the attribution of every later record, so this budget must stay well
// above the largest memory_monitor item (a ~350 byte digest record plus the
// manifest) while staying below the total size of the logs the test emits.
constexpr uint64_t kSmallFxtPacketSizeBytes = 1024;

// Mirrors the regular expression that Fuchsia Snapshot Viewer (FSV) uses to
// extract bucket sizes from memory_monitor digest log lines.
constexpr char kFsvMemoryDigestRegex[] = R"((\w+|\w+\s+\w+): (?:\d*\.\d+|\d+)(?:M|K|B|G))";

// Matches Monitor::OnLevelChanged log output.
constexpr char kPressureTransitionRegex[] =
    R"(Memory pressure level changed from (UNSET|NORMAL|WARNING|CRITICAL|IMMINENT-OOM) to (NORMAL|WARNING|CRITICAL|IMMINENT-OOM))";

bool IsPressureTransitionMessage(std::string_view msg) {
  return cpp23::contains(msg, "Memory pressure level changed from ");
}

bool IsDigestMessage(std::string_view msg) {
  return cpp23::contains(msg, "Kernel:") && cpp23::contains(msg, "Free:");
}

void VerifyFsvFormattedMessage(const fuchsia_logger::LogMessage& message) {
  EXPECT_THAT(message.tags(), ElementsAre(kMemoryMonitorTag))
      << "Expected Archivist moniker attribution to populate tag 'memory_monitor' on msg: "
      << message.msg();
  EXPECT_EQ(message.severity(), FUCHSIA_LOG_INFO) << "msg: " << message.msg();

  const std::string formatted = forensics::Format(message);
  EXPECT_TRUE(forensics::ParseLogHeader(formatted).has_value())
      << "Formatted log line missing valid Forensics header: " << formatted;
  EXPECT_THAT(formatted, HasSubstr("[memory_monitor] INFO: "))
      << "Formatted log line missing FSV tag/severity prefix: " << formatted;

  if (IsDigestMessage(message.msg())) {
    EXPECT_TRUE(RE2::PartialMatch(message.msg(), kFsvMemoryDigestRegex))
        << "Digest message failed FSV _memoryRegExp: " << message.msg();
    EXPECT_THAT(message.msg(), HasSubstr("Kernel:"));
    EXPECT_THAT(message.msg(), HasSubstr("Free:"));
    EXPECT_THAT(message.msg(), HasSubstr("Undigested:"));
  } else if (IsPressureTransitionMessage(message.msg())) {
    EXPECT_TRUE(RE2::PartialMatch(message.msg(), kPressureTransitionRegex))
        << "Pressure transition message failed regex: " << message.msg();
  }
}

// Checks the attribution and the content of a memory_monitor log read from
// Archivist in JSON format.
void VerifyJsonLog(const LogsData& log) {
  EXPECT_TRUE(log.moniker() == kMemoryMonitorTag || log.moniker().ends_with("/memory_monitor"))
      << "Unexpected JSON moniker: " << log.moniker();
  EXPECT_EQ(log.metadata().severity, fuchsia_diagnostics_types::Severity::kInfo)
      << "msg: " << log.message();

  if (IsDigestMessage(log.message())) {
    EXPECT_TRUE(RE2::PartialMatch(log.message(), kFsvMemoryDigestRegex))
        << "JSON digest message failed FSV _memoryRegExp: " << log.message();
    EXPECT_THAT(log.message(), HasSubstr("Kernel:"));
    EXPECT_THAT(log.message(), HasSubstr("Free:"));
    EXPECT_THAT(log.message(), HasSubstr("Undigested:"));
  } else if (IsPressureTransitionMessage(log.message())) {
    EXPECT_TRUE(RE2::PartialMatch(log.message(), kPressureTransitionRegex))
        << "Unexpected pressure transition message: " << log.message();
  }
}

// Encodes a single legacy extended-attribution FXT record:
//   [standard FXT log record]
//   [u32 LE moniker_len][u32 LE url_len][u64 LE rolled_out_logs]
//   [moniker bytes padded to 8B][url bytes padded to 8B]
// matching `diagnostics_message::ffi::ffi_from_extended_record`.
std::vector<uint8_t> BuildLegacyExtendedFxtRecord(std::string_view moniker, std::string_view url,
                                                  std::string_view message) {
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg(message).Build();
  std::span<const uint8_t> record = buffer.EndRecord();
  std::vector<uint8_t> out(record.begin(), record.end());

  auto append_le32 = [&](uint32_t value) {
    for (int i = 0; i < 4; ++i) {
      out.push_back(static_cast<uint8_t>((value >> (8 * i)) & 0xff));
    }
  };
  auto append_le64 = [&](uint64_t value) {
    for (int i = 0; i < 8; ++i) {
      out.push_back(static_cast<uint8_t>((value >> (8 * i)) & 0xff));
    }
  };
  auto append_padded = [&](std::string_view str) {
    out.insert(out.end(), str.begin(), str.end());
    const size_t padded_len = (str.size() + 7) & ~size_t{7};
    out.resize(out.size() + (padded_len - str.size()), 0);
  };

  append_le32(static_cast<uint32_t>(moniker.size()));
  append_le32(static_cast<uint32_t>(url.size()));
  append_le64(/*rolled_out_logs=*/0);
  append_padded(moniker);
  append_padded(url);
  return out;
}

// Records terminal errors on a BatchIterator channel. LogBatchIterator reports
// those to its event handler instead of invoking the pending GetNext()
// callback, so the tests watch for them rather than waiting forever.
class BatchIteratorErrorObserver
    : public fidl::AsyncEventHandler<fuchsia_diagnostics::BatchIterator> {
 public:
  void on_fidl_error(fidl::UnbindInfo error) override { error_ = error.FormatDescription(); }
  void handle_unknown_event(
      fidl::UnknownEventMetadata<fuchsia_diagnostics::BatchIterator> /*metadata*/) override {}

  const std::optional<std::string>& error() const { return error_; }

 private:
  std::optional<std::string> error_;
};

// Bundles a LogBatchIterator decoding an FXT log stream with the observer that
// tracks the health of its channel.
struct FxtLogStream {
  FxtLogStream(fidl::ClientEnd<fuchsia_diagnostics::BatchIterator> client,
               async_dispatcher_t* dispatcher)
      : iterator(std::move(client), fuchsia_diagnostics::Format::kFxt, dispatcher, &observer) {}

  // Declared before |iterator| so that it outlives the client bound to it.
  BatchIteratorErrorObserver observer;
  LogBatchIterator iterator;
};

class MockPressureProviderComponent : public LocalComponentImpl {
 public:
  explicit MockPressureProviderComponent(MockPressureProvider* provider) : provider_(provider) {}

  void OnStart() override {
    FX_CHECK(outgoing()->AddProtocol<fuchsia_memorypressure::Provider>(
                 provider_->CreateHandler()) == ZX_OK);
  }

 private:
  MockPressureProvider* provider_;
};

class MemoryMonitorLogIntegrationTest : public gtest::RealLoopFixture {
 protected:
  void SetUp() override {
    gtest::RealLoopFixture::SetUp();
    pressure_provider_ = std::make_unique<MockPressureProvider>(dispatcher());

    zx::result accessor_client_end = component::Connect<fuchsia_diagnostics::ArchiveAccessor>();
    ASSERT_TRUE(accessor_client_end.is_ok()) << accessor_client_end.status_string();
    accessor_.Bind(std::move(*accessor_client_end));

    // Record PIDs already present in the static embedded Archivist before
    // starting this test's puppet so each TEST_F is isolated even across
    // repeated or shuffled runs.
    ASSERT_NO_FATAL_FAILURE(RecordExistingPids());

    auto builder = RealmBuilder::Create();
    builder.AddChild(kMemoryMonitorChildName, "#meta/memory_monitor_log_puppet.cm");
    builder.AddChild(kMemfsChildName, "#meta/memfs.cm");
    builder.AddLocalChild(kPressureProviderChildName, [this]() {
      return std::make_unique<MockPressureProviderComponent>(pressure_provider_.get());
    });

    builder.AddRoute(Route{
        .capabilities = {Dictionary{.name = "diagnostics"}},
        .source = ParentRef{},
        .targets = {ChildRef{kMemoryMonitorChildName}, ChildRef{kMemfsChildName}},
    });
    builder.AddRoute(Route{
        .capabilities = {Directory{.name = "memfs"}},
        .source = ChildRef{kMemfsChildName},
        .targets = {ChildRef{kMemoryMonitorChildName}},
    });
    builder.AddRoute(Route{
        .capabilities = {Protocol{
            .name = fidl::DiscoverableProtocolName<fuchsia_memorypressure::Provider>}},
        .source = ChildRef{kPressureProviderChildName},
        .targets = {ChildRef{kMemoryMonitorChildName}},
    });
    builder.AddRoute(Route{
        .capabilities = {Protocol{.name =
                                      fidl::DiscoverableProtocolName<fuchsia_component::Binder>}},
        .source = ChildRef{kMemoryMonitorChildName},
        .targets = {ParentRef{}},
    });

    realm_.emplace(builder.Build(dispatcher()));

    // Start the puppet eagerly via Binder and wait for it to register its
    // memory pressure watcher.
    zx::result binder = realm_->component().Connect<fuchsia_component::Binder>();
    ASSERT_TRUE(binder.is_ok()) << binder.status_string();
    binder_ = std::move(*binder);
    RunLoopUntil([this] { return pressure_provider_->has_watcher(); });
  }

  void TearDown() override {
    binder_.reset();
    if (realm_.has_value()) {
      bool torn_down = false;
      realm_->Teardown([&](fit::result<fuchsia::component::Error> result) {
        EXPECT_TRUE(result.is_ok());
        torn_down = true;
      });
      RunLoopUntil([&] { return torn_down; });
      realm_.reset();
    }
    pressure_provider_.reset();
    gtest::RealLoopFixture::TearDown();
  }

  fidl::ClientEnd<fuchsia_diagnostics::BatchIterator> OpenFxtLogStream(
      fuchsia_diagnostics::StreamMode mode,
      std::optional<uint64_t> max_aggregate_content_size_bytes = std::nullopt) {
    fuchsia_diagnostics::StreamParameters params;
    params.data_type(fuchsia_diagnostics::DataType::kLogs)
        .format(fuchsia_diagnostics::Format::kFxt)
        .stream_mode(mode)
        .client_selector_configuration(
            fuchsia_diagnostics::ClientSelectorConfiguration::WithSelectAll(true));
    if (max_aggregate_content_size_bytes.has_value()) {
      fuchsia_diagnostics::PerformanceConfiguration perf;
      perf.max_aggregate_content_size_bytes(*max_aggregate_content_size_bytes);
      params.performance_configuration(std::move(perf));
    }
    auto [iterator_client, iterator_server] =
        fidl::Endpoints<fuchsia_diagnostics::BatchIterator>::Create();
    fit::result stream_result = accessor_->StreamDiagnostics({{
        .stream_parameters = std::move(params),
        .result_stream = std::move(iterator_server),
    }});
    FX_CHECK(stream_result.is_ok()) << stream_result.error_value();
    return std::move(iterator_client);
  }

  void TriggerPressureChangeSync(fuchsia_memorypressure::Level level) {
    bool done = false;
    pressure_provider_->NotifyPressure(level, [&](MockPressureProvider::NotifyResult& result) {
      EXPECT_TRUE(result.is_ok()) << result.error_value();
      done = true;
    });
    RunLoopUntil([&] { return done; });
  }

  // Fetches and decodes the next batch of |stream| into |messages|. Raises a
  // fatal failure if the batch cannot be retrieved or decoded, so callers must
  // wrap this in ASSERT_NO_FATAL_FAILURE rather than keep polling.
  void GetNextFxtBatch(FxtLogStream& stream, std::vector<fuchsia_logger::LogMessage>* messages) {
    messages->clear();
    bool done = false;
    stream.iterator.GetNext(
        [&](fpromise::result<std::vector<fpromise::result<fuchsia_logger::LogMessage, std::string>>,
                             std::string>
                result) {
          // ASSERT_* returns from this lambda on failure, so make sure the loop
          // below is always released.
          auto set_done = fit::defer([&done] { done = true; });
          ASSERT_TRUE(result.is_ok()) << result.error();
          for (auto& entry : result.value()) {
            ASSERT_TRUE(entry.is_ok()) << entry.error();
            messages->push_back(std::move(entry.value()));
          }
        });
    RunLoopUntil([&] { return done || stream.observer.error().has_value(); });
    ASSERT_TRUE(done) << "BatchIterator closed before GetNext() completed: "
                      << stream.observer.error().value_or("unknown error");
  }

  // Waits for the next log of |subscription| and stores it in |log|, which is
  // left empty if the stream has ended. Raises a fatal failure if the log
  // cannot be retrieved, so callers must wrap this in ASSERT_NO_FATAL_FAILURE
  // rather than keep polling.
  void GetNextJsonLog(LogsSubscription& subscription, std::optional<LogsData>* log) {
    log->reset();
    fpromise::result<std::optional<LogsData>, std::string> result;
    async::Executor executor(dispatcher());
    executor.schedule_task(subscription.Next().then(
        [&result](fpromise::result<std::optional<LogsData>, std::string>& next) {
          result = std::move(next);
        }));
    RunLoopUntil([&result] { return !result.is_pending(); });
    ASSERT_TRUE(result.is_ok()) << result.error();
    *log = result.take_value();
  }

  // Counts the VMOs that Archivist emits for an FXT logs snapshot taken with
  // the given packet size budget.
  void CountFxtSnapshotVmos(uint64_t max_aggregate_content_size_bytes, size_t* vmo_count) {
    *vmo_count = 0;
    fidl::Client<fuchsia_diagnostics::BatchIterator> iterator(
        OpenFxtLogStream(fuchsia_diagnostics::StreamMode::kSnapshot,
                         max_aggregate_content_size_bytes),
        dispatcher());
    while (true) {
      size_t batch_size = 0;
      bool done = false;
      iterator->GetNext().Then(
          [&](fidl::Result<fuchsia_diagnostics::BatchIterator::GetNext>& result) {
            auto set_done = fit::defer([&done] { done = true; });
            ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
            for (const auto& content : result->batch()) {
              ASSERT_TRUE(content.fxt().has_value());
            }
            batch_size = result->batch().size();
          });
      RunLoopUntil([&done] { return done; });
      if (HasFatalFailure() || batch_size == 0) {
        break;
      }
      *vmo_count += batch_size;
    }
  }

  void RecordExistingPids() {
    FxtLogStream stream(OpenFxtLogStream(fuchsia_diagnostics::StreamMode::kSnapshot), dispatcher());
    while (true) {
      std::vector<fuchsia_logger::LogMessage> batch;
      ASSERT_NO_FATAL_FAILURE(GetNextFxtBatch(stream, &batch));
      if (batch.empty()) {
        break;
      }
      for (const auto& msg : batch) {
        prior_pids_.insert(msg.pid());
      }
    }
  }

  bool IsFromCurrentTest(uint64_t pid) const { return !prior_pids_.contains(pid); }

 private:
  fidl::SyncClient<fuchsia_diagnostics::ArchiveAccessor> accessor_;
  std::unique_ptr<MockPressureProvider> pressure_provider_;
  std::optional<RealmRoot> realm_;
  fidl::ClientEnd<fuchsia_component::Binder> binder_;
  std::set<uint64_t> prior_pids_;
};

// Primary regression test for https://fxbug.dev/508683746:
// Verifies that stateful manifest FXT preserves the "memory_monitor" moniker tag
// and FSV-parseable digest / pressure-transition formatting across multiple
// BatchIterator::GetNext() RPC batches without self-attribution tags.
TEST_F(MemoryMonitorLogIntegrationTest, FxtMultiBatchPreservesMemoryMonitorAttributionAndDigest) {
  FxtLogStream stream(OpenFxtLogStream(fuchsia_diagnostics::StreamMode::kSnapshotThenSubscribe),
                      dispatcher());

  size_t batches_with_memory_monitor_logs = 0;
  auto run_round = [&](fuchsia_memorypressure::Level level,
                       std::string_view expected_transition_substr) {
    TriggerPressureChangeSync(level);
    bool saw_transition = false;
    bool saw_digest = false;
    while (!saw_transition || !saw_digest) {
      std::vector<fuchsia_logger::LogMessage> batch;
      ASSERT_NO_FATAL_FAILURE(GetNextFxtBatch(stream, &batch));
      bool batch_had_monitor_log = false;
      for (const auto& msg : batch) {
        if (!IsFromCurrentTest(msg.pid())) {
          continue;
        }
        if (IsPressureTransitionMessage(msg.msg())) {
          VerifyFsvFormattedMessage(msg);
          batch_had_monitor_log = true;
          if (cpp23::contains(msg.msg(), expected_transition_substr)) {
            saw_transition = true;
          }
        } else if (IsDigestMessage(msg.msg())) {
          VerifyFsvFormattedMessage(msg);
          batch_had_monitor_log = true;
          saw_digest = true;
        }
      }
      if (batch_had_monitor_log) {
        batches_with_memory_monitor_logs++;
      }
    }
  };

  ASSERT_NO_FATAL_FAILURE(
      run_round(fuchsia_memorypressure::Level::kNormal, "from UNSET to NORMAL"));
  ASSERT_NO_FATAL_FAILURE(
      run_round(fuchsia_memorypressure::Level::kWarning, "from NORMAL to WARNING"));
  ASSERT_NO_FATAL_FAILURE(
      run_round(fuchsia_memorypressure::Level::kCritical, "from WARNING to CRITICAL"));

  EXPECT_GE(batches_with_memory_monitor_logs, 3u)
      << "Expected memory_monitor logs across at least 3 distinct GetNext() batches";
}

// Verifies that multi-VMO FXT snapshots (forced via a small
// max_aggregate_content_size_bytes) preserve "memory_monitor" attribution and
// FSV formatting across all packets in the snapshot. Only the first packet
// carries the manifest record that attributes the component, so every later
// packet relies on the decoder state built from it.
TEST_F(MemoryMonitorLogIntegrationTest, FxtSnapshotMultiVmoPreservesAttribution) {
  // First use a subscribe stream to wait until all 4 pressure transitions and
  // their corresponding digests have reached Archivist's ring buffer.
  {
    FxtLogStream sync_stream(
        OpenFxtLogStream(fuchsia_diagnostics::StreamMode::kSnapshotThenSubscribe), dispatcher());
    auto trigger_and_wait = [&](fuchsia_memorypressure::Level level,
                                std::string_view expected_transition) {
      TriggerPressureChangeSync(level);
      bool saw_transition = false;
      bool saw_digest = false;
      while (!saw_transition || !saw_digest) {
        std::vector<fuchsia_logger::LogMessage> batch;
        ASSERT_NO_FATAL_FAILURE(GetNextFxtBatch(sync_stream, &batch));
        for (const auto& msg : batch) {
          if (!IsFromCurrentTest(msg.pid())) {
            continue;
          }
          if (IsPressureTransitionMessage(msg.msg()) &&
              cpp23::contains(msg.msg(), expected_transition)) {
            saw_transition = true;
          } else if (IsDigestMessage(msg.msg())) {
            saw_digest = true;
          }
        }
      }
    };

    ASSERT_NO_FATAL_FAILURE(
        trigger_and_wait(fuchsia_memorypressure::Level::kNormal, "from UNSET to NORMAL"));
    ASSERT_NO_FATAL_FAILURE(
        trigger_and_wait(fuchsia_memorypressure::Level::kWarning, "from NORMAL to WARNING"));
    ASSERT_NO_FATAL_FAILURE(
        trigger_and_wait(fuchsia_memorypressure::Level::kCritical, "from WARNING to CRITICAL"));
    ASSERT_NO_FATAL_FAILURE(
        trigger_and_wait(fuchsia_memorypressure::Level::kNormal, "from CRITICAL to NORMAL"));
  }

  // Confirm that the small packet size budget really makes Archivist split the
  // snapshot across multiple VMOs.
  size_t vmo_count = 0;
  ASSERT_NO_FATAL_FAILURE(CountFxtSnapshotVmos(kSmallFxtPacketSizeBytes, &vmo_count));
  EXPECT_GT(vmo_count, 1u) << "Expected the FXT snapshot to span multiple VMOs";

  // Decode a snapshot taken with the same budget.
  FxtLogStream snapshot_stream(
      OpenFxtLogStream(fuchsia_diagnostics::StreamMode::kSnapshot, kSmallFxtPacketSizeBytes),
      dispatcher());

  size_t transitions_seen = 0;
  size_t digests_seen = 0;
  bool saw_critical_to_normal = false;
  while (true) {
    std::vector<fuchsia_logger::LogMessage> batch;
    ASSERT_NO_FATAL_FAILURE(GetNextFxtBatch(snapshot_stream, &batch));
    if (batch.empty()) {
      break;
    }
    for (const auto& msg : batch) {
      if (!IsFromCurrentTest(msg.pid())) {
        continue;
      }
      if (IsPressureTransitionMessage(msg.msg())) {
        VerifyFsvFormattedMessage(msg);
        transitions_seen++;
        if (cpp23::contains(msg.msg(), "from CRITICAL to NORMAL")) {
          saw_critical_to_normal = true;
        }
      } else if (IsDigestMessage(msg.msg())) {
        VerifyFsvFormattedMessage(msg);
        digests_seen++;
      }
    }
  }

  EXPECT_GE(transitions_seen, 4u);
  EXPECT_GE(digests_seen, 4u);
  EXPECT_TRUE(saw_critical_to_normal);
}

// Verifies JSON ArchiveAccessor format preserves memory_monitor moniker
// attribution and digest/pressure payload across multiple GetNext() batches.
// The logs of a round only exist once the logs of the previous round have been
// read, so every round is served by a later GetNext() batch than the previous
// one.
TEST_F(MemoryMonitorLogIntegrationTest, JsonMultiBatchPreservesMemoryMonitorAttributionAndDigest) {
  zx::result accessor_client_end = component::Connect<fuchsia_diagnostics::ArchiveAccessor>();
  ASSERT_TRUE(accessor_client_end.is_ok()) << accessor_client_end.status_string();
  diagnostics::reader::ArchiveReader reader(dispatcher(), {}, std::move(*accessor_client_end));
  LogsSubscription subscription =
      reader.GetLogs(fuchsia_diagnostics::StreamMode::kSnapshotThenSubscribe);

  auto run_round = [&](fuchsia_memorypressure::Level level,
                       std::string_view expected_transition_substr) {
    TriggerPressureChangeSync(level);
    bool saw_transition = false;
    bool saw_digest = false;
    while (!saw_transition || !saw_digest) {
      std::optional<LogsData> log;
      ASSERT_NO_FATAL_FAILURE(GetNextJsonLog(subscription, &log));
      ASSERT_TRUE(log.has_value()) << "JSON log stream ended before all the logs were seen";
      if (!IsFromCurrentTest(log->metadata().pid.value_or(0))) {
        continue;
      }
      if (IsPressureTransitionMessage(log->message())) {
        VerifyJsonLog(*log);
        if (cpp23::contains(log->message(), expected_transition_substr)) {
          saw_transition = true;
        }
      } else if (IsDigestMessage(log->message())) {
        VerifyJsonLog(*log);
        saw_digest = true;
      }
    }
  };

  ASSERT_NO_FATAL_FAILURE(
      run_round(fuchsia_memorypressure::Level::kNormal, "from UNSET to NORMAL"));
  ASSERT_NO_FATAL_FAILURE(
      run_round(fuchsia_memorypressure::Level::kWarning, "from NORMAL to WARNING"));
  ASSERT_NO_FATAL_FAILURE(
      run_round(fuchsia_memorypressure::Level::kCritical, "from WARNING to CRITICAL"));
}

// Archivist's ArchiveAccessor at HEAD only emits stateful manifest FXT
// (fxt_v2 = true). This test guards the remaining client-side legacy stateless
// extended-attribution FXT decoder path across multiple sequential buffers.
TEST(MemoryMonitorLegacyFxtDecoderTest, LegacyFxtDecoderMultiBatchPreservesAttribution) {
  constexpr char kMoniker[] = "core/memory_monitor";
  constexpr char kUrl[] = "fuchsia-pkg://fuchsia.com/memory_monitor#meta/memory_monitor.cm";

  auto build_batch = [&](std::string_view transition_msg, std::string_view digest_msg) {
    auto rec1 = BuildLegacyExtendedFxtRecord(kMoniker, kUrl, transition_msg);
    auto rec2 = BuildLegacyExtendedFxtRecord(kMoniker, kUrl, digest_msg);
    rec1.insert(rec1.end(), rec2.begin(), rec2.end());
    return rec1;
  };

  const std::vector<uint8_t> batch1 =
      build_batch("Memory pressure level changed from UNSET to NORMAL",
                  "Kernel: 512K Free: 1M Undigested: 0B ");
  const std::vector<uint8_t> batch2 =
      build_batch("Memory pressure level changed from NORMAL to WARNING",
                  "Kernel: 512K Free: 512K Undigested: 0B ");

  for (const auto& batch : {batch1, batch2}) {
    auto result = ConvertFormattedFxtToLogMessages(batch, /*expect_extended_attribution=*/true);
    ASSERT_TRUE(result.is_ok()) << result.error();
    ASSERT_EQ(result.value().size(), 2u);
    for (const auto& entry : result.value()) {
      ASSERT_TRUE(entry.is_ok()) << entry.error();
      VerifyFsvFormattedMessage(entry.value());
    }
    EXPECT_TRUE(IsPressureTransitionMessage(result.value()[0].value().msg()));
    EXPECT_TRUE(IsDigestMessage(result.value()[1].value().msg()));
  }
}

}  // namespace
