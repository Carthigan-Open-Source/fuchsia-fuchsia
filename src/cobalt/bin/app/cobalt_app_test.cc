// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/cobalt/bin/app/cobalt_app.h"

#include <fidl/fuchsia.net.reachability/cpp/fidl.h>
#include <fuchsia/cobalt/cpp/fidl.h>
#include <fuchsia/metrics/cpp/fidl.h>
#include <fuchsia/process/lifecycle/cpp/fidl.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/sys/cpp/testing/component_context_provider.h>
#include <lib/sys/cpp/testing/service_directory_provider.h>
#include <lib/syslog/cpp/macros.h>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/cobalt/bin/app/diagnostics_impl.h"
#include "src/cobalt/bin/app/fake_network_reachability.h"
#include "src/cobalt/bin/app/internal_metrics_registry.cb.h"
#include "src/cobalt/bin/app/key_fetcher.h"
#include "src/cobalt/bin/app/testapp_metrics_registry.cb.h"
#include "src/cobalt/bin/app/utils.h"
#include "src/cobalt/bin/testing/fake_clock.h"
#include "src/cobalt/bin/testing/fake_http_loader.h"
#include "src/lib/cobalt/cpp/metric_event_builder.h"
#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/public/cobalt_config.h"
#include "third_party/cobalt/src/lib/util/dynamic_encrypted_message_maker.h"
#include "third_party/cobalt/src/pb/cobalt_public_keys.pb.h"
#include "third_party/cobalt/src/pb/key.pb.h"
#include "third_party/cobalt/src/public/testing/fake_cobalt_service.h"

namespace cobalt {
namespace {

const char kTestDir[] = "/tmp/cobalt_app_test";
constexpr char kTestPublicKeysUrl[] = "https://example.com/cobalt/public_keys.pb";

bool WriteFile(const std::string& file, const std::string& to_write) {
  return files::WriteFile(files::JoinPath(kTestDir, file), to_write.c_str(), to_write.length());
}

class StubHTTPClient : public lib::HTTPClient {
 public:
  StubHTTPClient(int64_t http_code, Status status, std::string response_body)
      : http_code_(http_code),
        status_(std::move(status)),
        response_body_(std::move(response_body)) {}

  lib::statusor::StatusOr<lib::HTTPResponse> PostSync(
      lib::HTTPRequest request, std::chrono::steady_clock::time_point deadline) override {
    return MakeResponse();
  }

  lib::statusor::StatusOr<lib::HTTPResponse> GetSync(
      lib::HTTPRequest request, std::chrono::steady_clock::time_point deadline) override {
    return MakeResponse();
  }

 private:
  lib::HTTPResponse MakeResponse() const {
    lib::HTTPResponse response;
    response.http_code = http_code_;
    response.status = status_;
    response.response = response_body_;
    return response;
  }

  int64_t http_code_;
  Status status_;
  std::string response_body_;
};

[[nodiscard]] zx_status_t BindReachabilityMonitor(
    async_dispatcher_t* dispatcher, sys::testing::ComponentContextProvider* context_provider,
    FakeReachabilityMonitor* reachability_monitor) {
  return context_provider->service_directory_provider()
      ->AddService<fuchsia_net_reachability::Monitor>(
          [dispatcher, reachability_monitor](
              fidl::InterfaceRequest<fuchsia_net_reachability::Monitor> request) {
            reachability_monitor->Bind(
                dispatcher,
                fidl::ServerEnd<fuchsia_net_reachability::Monitor>(request.TakeChannel()));
          },
          fidl::DiscoverableProtocolName<fuchsia_net_reachability::Monitor>);
}

class FakeCountingKeyFetchLogger : public logger::testing::FakeLogger {
 public:
  explicit FakeCountingKeyFetchLogger(uint32_t* occurrence_calls)
      : occurrence_calls_(occurrence_calls) {}

  Status LogOccurrence(uint32_t metric_id, uint64_t count,
                       const std::vector<uint32_t>& event_codes) override {
    ++(*occurrence_calls_);
    return FakeLogger::LogOccurrence(metric_id, count, event_codes);
  }

 private:
  uint32_t* const occurrence_calls_;
};

}  // namespace

class CreateCobaltConfigTest : public gtest::TestLoopFixture {
 public:
  CreateCobaltConfigTest() : ::gtest::TestLoopFixture(), clock_(dispatcher(), inspect::Node()) {}

 protected:
  void SetUp() override {
    ASSERT_TRUE(files::DeletePath(kTestDir, true));
    ASSERT_TRUE(files::CreateDirectory(kTestDir));

    loader_ = std::make_unique<FakeHTTPLoader>(dispatcher());
    service_directory_provider_.AddService(loader_->GetHandler());
  }

  CobaltConfig CreateCobaltConfig(
      const std::string& metrics_registry_path, const FuchsiaConfigurationData& configuration_data,
      std::chrono::seconds target_interval, std::chrono::seconds min_interval,
      std::chrono::seconds initial_interval, float jitter, size_t event_aggregator_backfill_days,
      bool use_memory_observation_store, size_t max_bytes_per_observation_store,
      const std::string& product_name, const std::string& board_name, const std::string& version) {
    return CobaltApp::CreateCobaltConfig(
        dispatcher(), metrics_registry_path, configuration_data, &clock_,
        [this] {
          fuchsia::net::http::LoaderSyncPtr loader_sync;
          service_directory_provider_.service_directory()->Connect(loader_sync.NewRequest());
          return loader_sync;
        },
        UploadScheduleConfig{target_interval, min_interval, initial_interval, jitter},
        event_aggregator_backfill_days, /*test_dont_backfill_empty_reports=*/false,
        use_memory_observation_store, max_bytes_per_observation_store,
        cobalt::kDefaultStorageQuotas, product_name, board_name, version,
        std::make_unique<DiagnosticsImpl>(inspect::Node()));
  }

  std::unique_ptr<KeyFetcher> ConfigureKeyRotation(TargetPipelineInterface* target_pipeline,
                                                   util::SystemClockInterface* encryption_clock,
                                                   DiagnosticsImpl* diagnostics) {
    return ConfigureKeyRotation(target_pipeline, std::make_unique<lib::EmptyHTTPClient>(),
                                encryption_clock, diagnostics);
  }

  std::unique_ptr<KeyFetcher> ConfigureKeyRotation(TargetPipelineInterface* target_pipeline,
                                                   std::unique_ptr<lib::HTTPClient> http_client,
                                                   util::SystemClockInterface* encryption_clock,
                                                   DiagnosticsImpl* diagnostics) {
    return CobaltApp::ConfigureKeyRotation(dispatcher(), target_pipeline, std::move(http_client),
                                           encryption_clock, diagnostics, kTestDir,
                                           kTestPublicKeysUrl);
  }

  static std::unique_ptr<logger::LoggerInterface> CreateKeyFetchLogger(
      CobaltServiceInterface* cobalt_service) {
    return CobaltApp::CreateKeyFetchLogger(cobalt_service);
  }

  sys::testing::ServiceDirectoryProvider service_directory_provider_;
  std::unique_ptr<FakeHTTPLoader> loader_;

  sys::testing::ComponentContextProvider context_provider_;
  FuchsiaSystemClock clock_;
};

TEST_F(CreateCobaltConfigTest, Devel) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"DEBUG\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  EXPECT_EQ(config.target_pipeline->environment(), system_data::Environment::DEVEL);
  EXPECT_EQ(config.release_stage, ReleaseStage::DEBUG);
}

TEST_F(CreateCobaltConfigTest, Local) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "LOCAL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"DEBUG\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  EXPECT_EQ(config.target_pipeline->environment(), system_data::Environment::LOCAL);
  EXPECT_EQ(config.release_stage, ReleaseStage::DEBUG);
}

TEST_F(CreateCobaltConfigTest, GA) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"GA\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  EXPECT_EQ(config.target_pipeline->environment(), system_data::Environment::DEVEL);
  EXPECT_EQ(config.release_stage, ReleaseStage::GA);
}

TEST_F(CreateCobaltConfigTest, ConfigFields) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"GA\"}"));
  float test_jitter = .3;
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         test_jitter, 4, true, 1048000, "core", "x64", "0.1.2");
  EXPECT_EQ(config.upload_schedule_cfg.jitter, test_jitter);
  EXPECT_TRUE(config.defer_observation_encryption);
}

TEST_F(CreateCobaltConfigTest, BuildTypeUser) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("type", "user\n"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  EXPECT_EQ(config.build_type, SystemProfile::USER);
}

TEST_F(CreateCobaltConfigTest, UnknownBuildType) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  EXPECT_EQ(config.build_type, SystemProfile::UNKNOWN_TYPE);
}

TEST_F(CreateCobaltConfigTest, InvalidBuildType) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("type", "invalid"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  EXPECT_EQ(config.build_type, SystemProfile::OTHER_TYPE);
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationNullTargetPipelineReturnsNull) {
  util::SystemClock encryption_clock;
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  EXPECT_EQ(ConfigureKeyRotation(/*target_pipeline=*/nullptr, &encryption_clock, &diagnostics),
            nullptr);
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationLocalReturnsNull) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "LOCAL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"DEBUG\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  util::SystemClock encryption_clock;
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(config.target_pipeline.get(), &encryption_clock, &diagnostics);
  EXPECT_EQ(key_fetcher, nullptr);
  EXPECT_EQ(config.target_pipeline->TakeShufflerEncryptedMessageMaker(), nullptr);
  EXPECT_EQ(config.target_pipeline->TakeAnalyzerEncryptedMessageMaker(), nullptr);
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationDevelAttachesDynamicMakers) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"DEBUG\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  util::SystemClock encryption_clock;
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<util::EncryptedMessageMaker> shuffler_maker;
  std::unique_ptr<util::EncryptedMessageMaker> analyzer_maker;
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(config.target_pipeline.get(), &encryption_clock, &diagnostics);
  ASSERT_NE(key_fetcher, nullptr);
  shuffler_maker = config.target_pipeline->TakeShufflerEncryptedMessageMaker();
  analyzer_maker = config.target_pipeline->TakeAnalyzerEncryptedMessageMaker();
  ASSERT_NE(shuffler_maker, nullptr);
  ASSERT_NE(analyzer_maker, nullptr);

  Observation obs;
  obs.set_random_id("devel-bundled-check");
  EncryptedMessage encrypted;
  EXPECT_TRUE(analyzer_maker->Encrypt(obs, &encrypted));
  EXPECT_GT(encrypted.key_index(), 0u);
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationBundledKeysPopulatesInspect) {
  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"DEBUG\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  util::SystemClock encryption_clock;
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(config.target_pipeline.get(), &encryption_clock, &diagnostics);
  ASSERT_NE(key_fetcher, nullptr);

  fpromise::result<inspect::Hierarchy> hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo());
  ASSERT_TRUE(hierarchy.is_ok());
  const inspect::Hierarchy* core_node = hierarchy.value().GetByPath({"core", "key_rotation"});
  ASSERT_NE(core_node, nullptr);
  const auto* shuffler_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("shuffler_key_state");
  ASSERT_NE(shuffler_key_state, nullptr);
  EXPECT_EQ(shuffler_key_state->value(), "bundled_fallback");
  const auto* analyzer_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("analyzer_key_state");
  ASSERT_NE(analyzer_key_state, nullptr);
  EXPECT_EQ(analyzer_key_state->value(), "bundled_fallback");
  CobaltEncryptionKey bundled_shuffler;
  ASSERT_TRUE(
      bundled_shuffler.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/shuffler_devel_public")));
  CobaltEncryptionKey bundled_analyzer;
  ASSERT_TRUE(
      bundled_analyzer.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/analyzer_devel_public")));
  const auto* shuffler_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("shuffler_key_index");
  ASSERT_NE(shuffler_idx, nullptr);
  EXPECT_EQ(shuffler_idx->value(), bundled_shuffler.key_index());
  const auto* analyzer_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("analyzer_key_index");
  ASSERT_NE(analyzer_idx, nullptr);
  EXPECT_EQ(analyzer_idx->value(), bundled_analyzer.key_index());
  const auto* expiration =
      core_node->node().get_property<inspect::IntPropertyValue>("expiration_time_utc");
  ASSERT_NE(expiration, nullptr);
  EXPECT_EQ(expiration->value(), 0);
  const auto* last_status =
      core_node->node().get_property<inspect::StringPropertyValue>("last_fetch_status");
  ASSERT_NE(last_status, nullptr);
  EXPECT_EQ(last_status->value(), "Uninitialized");

  const inspect::Hierarchy* status_counts_node =
      hierarchy.value().GetByPath({"core", "internal_metrics", "key_fetch_status"});
  ASSERT_NE(status_counts_node, nullptr);
  EXPECT_TRUE(status_counts_node->node().properties().empty());
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationValidCachedKeysPopulatesInspect) {
  constexpr uint32_t kCachedShufflerKeyIndex = 100;
  constexpr uint32_t kCachedAnalyzerKeyIndex = 101;
  constexpr int64_t kInitialTimeSecs = 1000;
  constexpr int64_t kValidExpirationSecs = 2000;

  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"DEBUG\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  CobaltEncryptionKey bundled_key;
  ASSERT_TRUE(
      bundled_key.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/shuffler_devel_public")));
  CobaltPublicKeys cached_keys;
  cached_keys.mutable_dev_shuffler_key()->set_public_tink_keyset(bundled_key.serialized_key());
  cached_keys.mutable_dev_shuffler_key()->set_key_index(kCachedShufflerKeyIndex);
  cached_keys.mutable_dev_shuffler_key()->set_expiration_timestamp_secs(kValidExpirationSecs);
  cached_keys.mutable_dev_analyzer_key()->set_public_tink_keyset(bundled_key.serialized_key());
  cached_keys.mutable_dev_analyzer_key()->set_key_index(kCachedAnalyzerKeyIndex);
  cached_keys.mutable_dev_analyzer_key()->set_expiration_timestamp_secs(kValidExpirationSecs);
  ASSERT_TRUE(WriteFile("public_keys.pb", cached_keys.SerializeAsString()));

  FakeSystemClock encryption_clock(kInitialTimeSecs);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(config.target_pipeline.get(), &encryption_clock, &diagnostics);
  ASSERT_NE(key_fetcher, nullptr);

  fpromise::result<inspect::Hierarchy> hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo());
  ASSERT_TRUE(hierarchy.is_ok());
  const inspect::Hierarchy* core_node = hierarchy.value().GetByPath({"core", "key_rotation"});
  ASSERT_NE(core_node, nullptr);
  const auto* shuffler_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("shuffler_key_state");
  ASSERT_NE(shuffler_key_state, nullptr);
  EXPECT_EQ(shuffler_key_state->value(), "valid");
  const auto* analyzer_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("analyzer_key_state");
  ASSERT_NE(analyzer_key_state, nullptr);
  EXPECT_EQ(analyzer_key_state->value(), "valid");
  const auto* shuffler_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("shuffler_key_index");
  ASSERT_NE(shuffler_idx, nullptr);
  EXPECT_EQ(shuffler_idx->value(), kCachedShufflerKeyIndex);
  const auto* analyzer_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("analyzer_key_index");
  ASSERT_NE(analyzer_idx, nullptr);
  EXPECT_EQ(analyzer_idx->value(), kCachedAnalyzerKeyIndex);
  const auto* expiration =
      core_node->node().get_property<inspect::IntPropertyValue>("expiration_time_utc");
  ASSERT_NE(expiration, nullptr);
  EXPECT_EQ(expiration->value(), kValidExpirationSecs);
  const auto* last_status =
      core_node->node().get_property<inspect::StringPropertyValue>("last_fetch_status");
  ASSERT_NE(last_status, nullptr);
  EXPECT_EQ(last_status->value(), "Uninitialized");

  const inspect::Hierarchy* status_counts_node =
      hierarchy.value().GetByPath({"core", "internal_metrics", "key_fetch_status"});
  ASSERT_NE(status_counts_node, nullptr);
  EXPECT_TRUE(status_counts_node->node().properties().empty());
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationExpiredCachedKeysPopulatesInspect) {
  constexpr uint32_t kCachedShufflerKeyIndex = 100;
  constexpr uint32_t kCachedAnalyzerKeyIndex = 101;
  constexpr int64_t kInitialTimeSecs = 1000;
  constexpr int64_t kExpiredExpirationSecs = 500;

  ASSERT_TRUE(WriteFile("cobalt_environment", "DEVEL"));
  ASSERT_TRUE(WriteFile("config.json", "{\"release_stage\": \"DEBUG\"}"));
  FuchsiaConfigurationData configuration_data(kTestDir, kTestDir);
  CobaltEncryptionKey bundled_key;
  ASSERT_TRUE(
      bundled_key.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/shuffler_devel_public")));
  CobaltPublicKeys cached_keys;
  cached_keys.mutable_dev_shuffler_key()->set_public_tink_keyset(bundled_key.serialized_key());
  cached_keys.mutable_dev_shuffler_key()->set_key_index(kCachedShufflerKeyIndex);
  cached_keys.mutable_dev_shuffler_key()->set_expiration_timestamp_secs(kExpiredExpirationSecs);
  cached_keys.mutable_dev_analyzer_key()->set_public_tink_keyset(bundled_key.serialized_key());
  cached_keys.mutable_dev_analyzer_key()->set_key_index(kCachedAnalyzerKeyIndex);
  cached_keys.mutable_dev_analyzer_key()->set_expiration_timestamp_secs(kExpiredExpirationSecs);
  ASSERT_TRUE(WriteFile("public_keys.pb", cached_keys.SerializeAsString()));

  FakeSystemClock encryption_clock(kInitialTimeSecs);
  CobaltConfig config =
      CreateCobaltConfig("/pkg/data/testapp_metrics_registry.pb", configuration_data,
                         std::chrono::seconds(1), std::chrono::seconds(2), std::chrono::seconds(3),
                         0, 4, true, 1048000, "core", "x64", "0.1.2");
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(config.target_pipeline.get(), &encryption_clock, &diagnostics);
  ASSERT_NE(key_fetcher, nullptr);

  fpromise::result<inspect::Hierarchy> hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo());
  ASSERT_TRUE(hierarchy.is_ok());
  const inspect::Hierarchy* core_node = hierarchy.value().GetByPath({"core", "key_rotation"});
  ASSERT_NE(core_node, nullptr);
  const auto* shuffler_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("shuffler_key_state");
  ASSERT_NE(shuffler_key_state, nullptr);
  EXPECT_EQ(shuffler_key_state->value(), "expired");
  const auto* analyzer_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("analyzer_key_state");
  ASSERT_NE(analyzer_key_state, nullptr);
  EXPECT_EQ(analyzer_key_state->value(), "expired");
  const auto* shuffler_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("shuffler_key_index");
  ASSERT_NE(shuffler_idx, nullptr);
  EXPECT_EQ(shuffler_idx->value(), kCachedShufflerKeyIndex);
  const auto* analyzer_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("analyzer_key_index");
  ASSERT_NE(analyzer_idx, nullptr);
  EXPECT_EQ(analyzer_idx->value(), kCachedAnalyzerKeyIndex);
  const auto* expiration =
      core_node->node().get_property<inspect::IntPropertyValue>("expiration_time_utc");
  ASSERT_NE(expiration, nullptr);
  EXPECT_EQ(expiration->value(), kExpiredExpirationSecs);
  const auto* last_status =
      core_node->node().get_property<inspect::StringPropertyValue>("last_fetch_status");
  ASSERT_NE(last_status, nullptr);
  EXPECT_EQ(last_status->value(), "Uninitialized");

  const inspect::Hierarchy* status_counts_node =
      hierarchy.value().GetByPath({"core", "internal_metrics", "key_fetch_status"});
  ASSERT_NE(status_counts_node, nullptr);
  EXPECT_TRUE(status_counts_node->node().properties().empty());
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationInvalidBundledKeyLeavesMakersUninitialized) {
  util::SystemClock encryption_clock;
  TargetPipeline target_pipeline(system_data::Environment::PROD, "not-a-valid-key-proto",
                                 /*analyzer_encryption_key_bytes=*/"",
                                 std::make_unique<lib::EmptyHTTPClient>(),
                                 /*clearcut_max_retries=*/1);
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<util::EncryptedMessageMaker> shuffler_maker;
  std::unique_ptr<util::EncryptedMessageMaker> analyzer_maker;
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(&target_pipeline, &encryption_clock, &diagnostics);
  ASSERT_NE(key_fetcher, nullptr);
  shuffler_maker = target_pipeline.TakeShufflerEncryptedMessageMaker();
  analyzer_maker = target_pipeline.TakeAnalyzerEncryptedMessageMaker();
  ASSERT_NE(shuffler_maker, nullptr);
  ASSERT_NE(analyzer_maker, nullptr);

  Observation obs;
  obs.set_random_id("uninitialized-fallback-check");
  EncryptedMessage encrypted;
  EXPECT_FALSE(analyzer_maker->Encrypt(obs, &encrypted));
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationScheduledFetchFailureUpdatesInspect) {
  util::SystemClock encryption_clock;
  TargetPipeline target_pipeline(system_data::Environment::PROD, "not-a-valid-key-proto",
                                 /*analyzer_encryption_key_bytes=*/"",
                                 std::make_unique<lib::EmptyHTTPClient>(),
                                 /*clearcut_max_retries=*/1);
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(&target_pipeline, &encryption_clock, &diagnostics);
  ASSERT_NE(key_fetcher, nullptr);

  key_fetcher->OnSystemClockBecomesAccurate();
  RunLoopUntilIdle();
  EXPECT_EQ(key_fetcher->last_fetch_status(), KeyFetchStatus::kNetworkError);

  fpromise::result<inspect::Hierarchy> hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo());
  ASSERT_TRUE(hierarchy.is_ok());
  const inspect::Hierarchy* core_node = hierarchy.value().GetByPath({"core", "key_rotation"});
  ASSERT_NE(core_node, nullptr);
  const auto* shuffler_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("shuffler_key_state");
  ASSERT_NE(shuffler_key_state, nullptr);
  EXPECT_EQ(shuffler_key_state->value(), "uninitialized");
  const auto* analyzer_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("analyzer_key_state");
  ASSERT_NE(analyzer_key_state, nullptr);
  EXPECT_EQ(analyzer_key_state->value(), "uninitialized");
  const auto* expiration =
      core_node->node().get_property<inspect::IntPropertyValue>("expiration_time_utc");
  ASSERT_NE(expiration, nullptr);
  EXPECT_EQ(expiration->value(), 0);
  const auto* last_status =
      core_node->node().get_property<inspect::StringPropertyValue>("last_fetch_status");
  ASSERT_NE(last_status, nullptr);
  EXPECT_EQ(last_status->value(), "NetworkError");
  const auto* failures =
      core_node->node().get_property<inspect::UintPropertyValue>("consecutive_fetch_failures");
  ASSERT_NE(failures, nullptr);
  EXPECT_EQ(failures->value(), 1u);

  const inspect::Hierarchy* status_counts_node =
      hierarchy.value().GetByPath({"core", "internal_metrics", "key_fetch_status"});
  ASSERT_NE(status_counts_node, nullptr);
  const auto* network_error_count =
      status_counts_node->node().get_property<inspect::UintPropertyValue>("NetworkError");
  ASSERT_NE(network_error_count, nullptr);
  EXPECT_EQ(network_error_count->value(), 1u);
}

TEST_F(CreateCobaltConfigTest, ConfigureKeyRotationScheduledFetchSuccessUpdatesInspect) {
  constexpr uint32_t kFetchedShufflerKeyIndex = 9;
  constexpr uint32_t kFetchedAnalyzerKeyIndex = 10;
  constexpr int64_t kInitialTimeSecs = 1000;
  constexpr int64_t kFetchedExpirationSecs = 2000;

  CobaltEncryptionKey bundled_shuffler;
  ASSERT_TRUE(
      bundled_shuffler.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/shuffler_devel_public")));
  CobaltEncryptionKey bundled_analyzer;
  ASSERT_TRUE(
      bundled_analyzer.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/analyzer_devel_public")));

  CobaltPublicKeys fetched_keys;
  fetched_keys.mutable_dev_shuffler_key()->set_public_tink_keyset(
      bundled_shuffler.serialized_key());
  fetched_keys.mutable_dev_shuffler_key()->set_key_index(kFetchedShufflerKeyIndex);
  fetched_keys.mutable_dev_shuffler_key()->set_expiration_timestamp_secs(kFetchedExpirationSecs);
  fetched_keys.mutable_dev_analyzer_key()->set_public_tink_keyset(
      bundled_analyzer.serialized_key());
  fetched_keys.mutable_dev_analyzer_key()->set_key_index(kFetchedAnalyzerKeyIndex);
  fetched_keys.mutable_dev_analyzer_key()->set_expiration_timestamp_secs(kFetchedExpirationSecs);

  FakeSystemClock encryption_clock(kInitialTimeSecs);
  // Invalid bundled keys leave both makers uninitialized, so the first fetch
  // runs immediately instead of after the randomized initial delay, which is
  // measured on the real boot clock that the test loop does not advance.
  TargetPipeline target_pipeline(system_data::Environment::DEVEL, "not-a-valid-key-proto",
                                 /*analyzer_encryption_key_bytes=*/"",
                                 std::make_unique<lib::EmptyHTTPClient>(),
                                 /*clearcut_max_retries=*/1);
  inspect::Inspector inspector;
  DiagnosticsImpl diagnostics(inspector.GetRoot().CreateChild("core"));
  std::unique_ptr<KeyFetcher> key_fetcher =
      ConfigureKeyRotation(&target_pipeline,
                           std::make_unique<StubHTTPClient>(/*http_code=*/200, Status::OkStatus(),
                                                            fetched_keys.SerializeAsString()),
                           &encryption_clock, &diagnostics);
  ASSERT_NE(key_fetcher, nullptr);

  key_fetcher->OnSystemClockBecomesAccurate();
  RunLoopUntilIdle();
  ASSERT_EQ(key_fetcher->last_fetch_status(), KeyFetchStatus::kSuccess);

  fpromise::result<inspect::Hierarchy> hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo());
  ASSERT_TRUE(hierarchy.is_ok());
  const inspect::Hierarchy* core_node = hierarchy.value().GetByPath({"core", "key_rotation"});
  ASSERT_NE(core_node, nullptr);
  const auto* shuffler_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("shuffler_key_state");
  ASSERT_NE(shuffler_key_state, nullptr);
  EXPECT_EQ(shuffler_key_state->value(), "valid");
  const auto* analyzer_key_state =
      core_node->node().get_property<inspect::StringPropertyValue>("analyzer_key_state");
  ASSERT_NE(analyzer_key_state, nullptr);
  EXPECT_EQ(analyzer_key_state->value(), "valid");
  const auto* shuffler_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("shuffler_key_index");
  ASSERT_NE(shuffler_idx, nullptr);
  EXPECT_EQ(shuffler_idx->value(), kFetchedShufflerKeyIndex);
  const auto* analyzer_idx =
      core_node->node().get_property<inspect::UintPropertyValue>("analyzer_key_index");
  ASSERT_NE(analyzer_idx, nullptr);
  EXPECT_EQ(analyzer_idx->value(), kFetchedAnalyzerKeyIndex);
  const auto* expiration =
      core_node->node().get_property<inspect::IntPropertyValue>("expiration_time_utc");
  ASSERT_NE(expiration, nullptr);
  EXPECT_EQ(expiration->value(), kFetchedExpirationSecs);
  const auto* last_attempt =
      core_node->node().get_property<inspect::IntPropertyValue>("last_fetch_attempt_time");
  ASSERT_NE(last_attempt, nullptr);
  EXPECT_EQ(last_attempt->value(), kInitialTimeSecs);
  const auto* last_status =
      core_node->node().get_property<inspect::StringPropertyValue>("last_fetch_status");
  ASSERT_NE(last_status, nullptr);
  EXPECT_EQ(last_status->value(), "Success");
  const auto* failures =
      core_node->node().get_property<inspect::UintPropertyValue>("consecutive_fetch_failures");
  ASSERT_NE(failures, nullptr);
  EXPECT_EQ(failures->value(), 0u);

  const inspect::Hierarchy* status_counts_node =
      hierarchy.value().GetByPath({"core", "internal_metrics", "key_fetch_status"});
  ASSERT_NE(status_counts_node, nullptr);
  const auto* success_count =
      status_counts_node->node().get_property<inspect::UintPropertyValue>("Success");
  ASSERT_NE(success_count, nullptr);
  EXPECT_EQ(success_count->value(), 1u);
}

TEST_F(CreateCobaltConfigTest, CreateKeyFetchLoggerReturnsPausedLogger) {
  class FakeRecordingCobaltService : public testing::FakeCobaltService {
   public:
    std::unique_ptr<logger::LoggerInterface> NewLogger(uint32_t customer_id,
                                                       uint32_t project_id) override {
      last_customer_id_ = customer_id;
      last_project_id_ = project_id;
      return testing::FakeCobaltService::NewLogger(customer_id, project_id);
    }

    uint32_t last_customer_id() const { return last_customer_id_; }
    uint32_t last_project_id() const { return last_project_id_; }

   private:
    uint32_t last_customer_id_ = 0;
    uint32_t last_project_id_ = 0;
  };

  FakeRecordingCobaltService fake_service;
  std::unique_ptr<logger::LoggerInterface> logger = CreateKeyFetchLogger(&fake_service);
  ASSERT_NE(logger, nullptr);
  ASSERT_NE(fake_service.last_logger_created(), nullptr);
  EXPECT_EQ(fake_service.last_customer_id(), cobalt_internal_registry::kCustomerId);
  EXPECT_EQ(fake_service.last_project_id(), cobalt_internal_registry::kProjectId);

  logger->RecordLoggerCall(
      logger::LoggerCallsMadeMigratedMetricDimensionLoggerMethod::LogOccurrence);
  EXPECT_TRUE(fake_service.last_logger_created()->internal_logger_calls().empty());
}

TEST_F(CreateCobaltConfigTest, CreateKeyFetchLoggerMissingInternalProjectReturnsNull) {
  testing::FakeCobaltService fake_service;
  fake_service.FailNextNewLogger();
  EXPECT_EQ(CreateKeyFetchLogger(&fake_service), nullptr);
}

using inspect::testing::ChildrenMatch;
using inspect::testing::NameMatches;
using inspect::testing::NodeMatches;
using ::testing::UnorderedElementsAre;

class CobaltAppTest : public gtest::TestLoopFixture {
 public:
  CobaltAppTest()
      : ::gtest::TestLoopFixture(),
        clock_(new FakeFuchsiaSystemClock(dispatcher())),
        fake_service_(new testing::FakeCobaltService()),
        shuffler_maker_(&test_encryption_clock_),
        analyzer_maker_(&test_encryption_clock_),
        key_fetcher_(new KeyFetcher(dispatcher(), std::make_unique<lib::EmptyHTTPClient>(),
                                    &shuffler_maker_, &analyzer_maker_, &test_encryption_clock_,
                                    system_data::Environment::DEVEL, kTestDir, kTestPublicKeysUrl,
                                    KeyFetcher::ScheduleOptions{
                                        .max_initial_jitter = zx::sec(0),
                                        .steady_state_interval = zx::hour(24),
                                        .steady_state_jitter = zx::hour(2),
                                        .poll_interval = zx::hour(1),
                                        .boot_clock = zx::clock::get_boot,
                                        .urgent_expiry_threshold = zx::hour(int64_t{24} * 7),
                                        .urgent_poll_interval = zx::hour(1),
                                        .urgent_poll_jitter = zx::min(10),
                                    })),
        cobalt_app_(
            context_provider_.TakeContext(), dispatcher(), lifecycle_.NewRequest(dispatcher()),
            []() { /* Stub shutdown callback */ }, inspector_.GetRoot().CreateChild("cobalt_app"),
            inspect::Node(), std::unique_ptr<testing::FakeCobaltService>(fake_service_),
            std::unique_ptr<FakeFuchsiaSystemClock>(clock_), true,
            /*test_dont_backfill_empty_reports=*/false, false,
            std::make_unique<util::SystemClock>(), std::unique_ptr<KeyFetcher>(key_fetcher_),
            /*key_fetch_logger=*/nullptr) {}

 protected:
  void SetUp() override {
    ASSERT_TRUE(files::DeletePath(kTestDir, /*recursive=*/true));
    ASSERT_TRUE(files::CreateDirectory(kTestDir));
    ASSERT_EQ(
        BindReachabilityMonitor(dispatcher(), &context_provider_, &fake_reachability_monitor_),
        ZX_OK);
    context_provider_.ConnectToPublicService(metric_event_logger_factory_.NewRequest());
    ASSERT_NE(metric_event_logger_factory_.get(), nullptr);
  }

  // Call the MetricEventLoggerFactory to create a Logger connection.
  //
  // If experiments are provided, uses CreateMetricEventLoggerWithExperiments
  // instead.
  fuchsia::metrics::MetricEventLoggerPtr GetMetricEventLogger(
      int project_id = testapp_registry::kProjectId, std::vector<uint32_t> experiment_ids = {}) {
    fpromise::result<void, fuchsia::metrics::Error> result;
    fuchsia::metrics::ProjectSpec project;
    project.set_customer_id(1);
    project.set_project_id(project_id);
    fuchsia::metrics::MetricEventLoggerPtr logger;
    if (experiment_ids.empty()) {
      metric_event_logger_factory_->CreateMetricEventLogger(
          std::move(project), logger.NewRequest(),
          [&](auto result_) { result = std::move(result_); });
    } else {
      metric_event_logger_factory_->CreateMetricEventLoggerWithExperiments(
          std::move(project), std::move(experiment_ids), logger.NewRequest(),
          [&](auto result_) { result = std::move(result_); });
    }
    RunLoopUntilIdle();
    EXPECT_TRUE(result.is_ok());
    EXPECT_NE(logger.get(), nullptr);
    return logger;
  }

  fuchsia::cobalt::Controller* GetCobaltController() { return cobalt_app_.controller_impl_.get(); }
  FakeReachabilityMonitor& fake_reachability_monitor() { return fake_reachability_monitor_; }

 private:
  FakeReachabilityMonitor fake_reachability_monitor_;

 protected:
  fuchsia::process::lifecycle::LifecyclePtr lifecycle_;
  sys::testing::ComponentContextProvider context_provider_;
  FakeFuchsiaSystemClock* clock_;
  testing::FakeCobaltService* fake_service_;
  util::SystemClock test_encryption_clock_;
  util::DynamicEncryptedMessageMaker shuffler_maker_;
  util::DynamicEncryptedMessageMaker analyzer_maker_;
  KeyFetcher* key_fetcher_;
  inspect::Inspector inspector_;
  CobaltApp cobalt_app_;
  fuchsia::metrics::MetricEventLoggerFactoryPtr metric_event_logger_factory_;
};

TEST_F(CobaltAppTest, SystemClockIsAccurate) {
  bool callback_invoked = false;
  GetCobaltController()->ListenForInitialized([&callback_invoked]() { callback_invoked = true; });
  EXPECT_FALSE(callback_invoked);
  EXPECT_EQ(key_fetcher_->last_fetch_status(), KeyFetchStatus::kUninitialized);

  // Give the clock time to become accurate.
  RunLoopUntilIdle();
  EXPECT_EQ(fake_service_->system_clock_is_accurate(), true);
  EXPECT_TRUE(callback_invoked);
  EXPECT_EQ(key_fetcher_->last_fetch_status(), KeyFetchStatus::kNetworkError);
}

TEST_F(CobaltAppTest, NetworkReconnectTriggersKeyFetchAfterFailure) {
  RunLoopUntilIdle();
  ASSERT_EQ(key_fetcher_->last_fetch_status(), KeyFetchStatus::kNetworkError);
  ASSERT_EQ(key_fetcher_->consecutive_fetch_failures(), 1u);

  // Simulate HTTP reachability becoming active; CobaltApp's NetworkReachabilityWatcher notifies
  // KeyFetcher::OnNetworkReconnect() and triggers an immediate retry without waiting for the
  // 5-minute failure backoff.
  fuchsia_net_reachability::Snapshot online_snapshot;
  online_snapshot.http_active(true);
  fake_reachability_monitor().EnqueueSnapshot(std::move(online_snapshot));
  RunLoopUntilIdle();

  EXPECT_EQ(key_fetcher_->consecutive_fetch_failures(), 2u);
}

TEST_F(CobaltAppTest, InspectData) {
  fpromise::result<inspect::Hierarchy> result = inspect::ReadFromVmo(inspector_.DuplicateVmo());
  ASSERT_TRUE(result.is_ok());
  EXPECT_THAT(
      result.take_value(),
      AllOf(NodeMatches(NameMatches("root")),
            ChildrenMatch(UnorderedElementsAre(AllOf(
                NodeMatches(NameMatches("cobalt_app")),
                ChildrenMatch(UnorderedElementsAre(NodeMatches(NameMatches("system_data")))))))));
}

TEST_F(CobaltAppTest, CreateMetricEventLogger) {
  logger::testing::FakeLogger* fake_logger = fake_service_->last_logger_created();
  EXPECT_EQ(fake_logger, nullptr);
  fuchsia::metrics::MetricEventLoggerPtr logger = GetMetricEventLogger();
  fake_logger = fake_service_->last_logger_created();
  EXPECT_NE(fake_logger, nullptr);
  EXPECT_EQ(fake_logger->call_count(), 0);
}

TEST_F(CobaltAppTest, CreateMetricEventLoggerWithExperiments) {
  logger::testing::FakeLogger* fake_logger = fake_service_->last_logger_created();
  EXPECT_EQ(fake_logger, nullptr);
  std::vector<uint32_t> test_experiments = {123456789, 987654321};
  fuchsia::metrics::MetricEventLoggerPtr logger =
      GetMetricEventLogger(testapp_registry::kProjectId, test_experiments);
  fake_logger = fake_service_->last_logger_created();
  EXPECT_NE(fake_logger, nullptr);
  EXPECT_EQ(fake_logger->call_count(), 0);
}

TEST_F(CobaltAppTest, CreateMetricEventLoggerNoValidLogger) {
  // Make sure that the CobaltService returns nullptr for the next call to NewLogger().
  fake_service_->FailNextNewLogger();

  fpromise::result<void, fuchsia::metrics::Error> result;
  fuchsia::metrics::ProjectSpec project;
  project.set_customer_id(1);
  project.set_project_id(987654321);
  fuchsia::metrics::MetricEventLoggerPtr logger;
  metric_event_logger_factory_->CreateMetricEventLogger(
      std::move(project), logger.NewRequest(), [&](auto result_) { result = std::move(result_); });
  RunLoopUntilIdle();
  EXPECT_TRUE(result.is_error());
  EXPECT_EQ(result.error(), fuchsia::metrics::Error::INVALID_ARGUMENTS);
}

TEST_F(CobaltAppTest, LogOccurrence) {
  fuchsia::metrics::MetricEventLoggerPtr logger = GetMetricEventLogger();
  logger::testing::FakeLogger* fake_logger = fake_service_->last_logger_created();
  ASSERT_NE(fake_logger, nullptr);
  EXPECT_EQ(fake_logger->call_count(), 0);

  fpromise::result<void, fuchsia::metrics::Error> result;
  logger->LogOccurrence(testapp_registry::kErrorOccurredNewMetricId, /*count=*/1,
                        /*event_codes=*/{2}, [&](auto result_) { result = std::move(result_); });
  RunLoopUntilIdle();
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(fake_logger->call_count(), 1);
  auto event = fake_logger->last_event_logged();
  EXPECT_EQ(event.metric_id(), testapp_registry::kErrorOccurredNewMetricId);
  EXPECT_EQ(event.occurrence_event().count(), 1);
  EXPECT_THAT(event.occurrence_event().event_code(), ::testing::ElementsAre(2));
}

TEST_F(CobaltAppTest, LogInteger) {
  fuchsia::metrics::MetricEventLoggerPtr logger = GetMetricEventLogger();
  logger::testing::FakeLogger* fake_logger = fake_service_->last_logger_created();
  ASSERT_NE(fake_logger, nullptr);
  EXPECT_EQ(fake_logger->call_count(), 0);

  fpromise::result<void, fuchsia::metrics::Error> result;
  logger->LogInteger(testapp_registry::kUpdateDurationNewMetricId, /*value=*/-42,
                     /*event_codes=*/{3}, [&](auto result_) { result = std::move(result_); });
  RunLoopUntilIdle();
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(fake_logger->call_count(), 1);
  auto event = fake_logger->last_event_logged();
  EXPECT_EQ(event.metric_id(), testapp_registry::kUpdateDurationNewMetricId);
  EXPECT_EQ(event.integer_event().value(), -42);
  EXPECT_THAT(event.integer_event().event_code(), ::testing::ElementsAre(3));
}

TEST_F(CobaltAppTest, LogIntegerHistogram) {
  fuchsia::metrics::MetricEventLoggerPtr logger = GetMetricEventLogger();
  logger::testing::FakeLogger* fake_logger = fake_service_->last_logger_created();
  ASSERT_NE(fake_logger, nullptr);
  EXPECT_EQ(fake_logger->call_count(), 0);

  fpromise::result<void, fuchsia::metrics::Error> result;
  std::vector<fuchsia::metrics::HistogramBucket> histogram;
  fuchsia::metrics::HistogramBucket entry;
  entry.index = 1;
  entry.count = 42;
  histogram.push_back(entry);
  logger->LogIntegerHistogram(testapp_registry::kBandwidthUsageNewMetricId, std::move(histogram),
                              /*event_codes=*/{4, 5},
                              [&](auto result_) { result = std::move(result_); });
  RunLoopUntilIdle();
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(fake_logger->call_count(), 1);
  auto event = fake_logger->last_event_logged();
  EXPECT_EQ(event.metric_id(), testapp_registry::kBandwidthUsageNewMetricId);
  EXPECT_EQ(event.integer_histogram_event().buckets().size(), 1);
  EXPECT_EQ(event.integer_histogram_event().buckets(0).index(), 1);
  EXPECT_EQ(event.integer_histogram_event().buckets(0).count(), 42);
  EXPECT_THAT(event.integer_histogram_event().event_code(), ::testing::ElementsAre(4, 5));
}

TEST_F(CobaltAppTest, LogString) {
  fuchsia::metrics::MetricEventLoggerPtr logger = GetMetricEventLogger();
  logger::testing::FakeLogger* fake_logger = fake_service_->last_logger_created();
  ASSERT_NE(fake_logger, nullptr);
  EXPECT_EQ(fake_logger->call_count(), 0);

  fpromise::result<void, fuchsia::metrics::Error> result;
  logger->LogString(testapp_registry::kErrorOccurredComponentsMetricId,
                    /*string_value=*/"component", /*event_codes=*/{3},
                    [&](auto result_) { result = std::move(result_); });
  RunLoopUntilIdle();
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(fake_logger->call_count(), 1);
  auto event = fake_logger->last_event_logged();
  EXPECT_EQ(event.metric_id(), testapp_registry::kErrorOccurredComponentsMetricId);
  EXPECT_EQ(event.string_event().string_value(), "component");
  EXPECT_THAT(event.string_event().event_code(), ::testing::ElementsAre(3));
}

TEST_F(CobaltAppTest, LogMetricEvents) {
  FX_LOGS(INFO) << "A logging statement";
  fuchsia::metrics::MetricEventLoggerPtr logger = GetMetricEventLogger();
  logger::testing::FakeLogger* fake_logger = fake_service_->last_logger_created();
  ASSERT_NE(fake_logger, nullptr);
  EXPECT_EQ(fake_logger->call_count(), 0);

  fpromise::result<void, fuchsia::metrics::Error> result;
  std::vector<fuchsia::metrics::MetricEvent> events;
  events.push_back(MetricEventBuilder(testapp_registry::kErrorOccurredNewMetricId)
                       .with_event_code(2)
                       .as_occurrence(1));
  events.push_back(MetricEventBuilder(testapp_registry::kErrorOccurredNewMetricId)
                       .with_event_code(2)
                       .as_occurrence(2));
  events.push_back(MetricEventBuilder(testapp_registry::kErrorOccurredNewMetricId)
                       .with_event_code(2)
                       .as_occurrence(3));
  events.push_back(MetricEventBuilder(testapp_registry::kErrorOccurredNewMetricId)
                       .with_event_code(2)
                       .as_occurrence(4));
  events.push_back(MetricEventBuilder(testapp_registry::kErrorOccurredNewMetricId)
                       .with_event_code(2)
                       .as_occurrence(5));
  logger->LogMetricEvents(std::move(events), [&](auto result_) { result = std::move(result_); });
  RunLoopUntilIdle();
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(fake_logger->call_count(), 5);
  auto event = fake_logger->last_event_logged();
  EXPECT_EQ(event.metric_id(), testapp_registry::kErrorOccurredNewMetricId);
  EXPECT_EQ(event.occurrence_event().count(), 5);
  EXPECT_THAT(event.occurrence_event().event_code(), ::testing::ElementsAre(2));
}

TEST_F(CobaltAppTest, ShutDown) {
  EXPECT_EQ(fake_service_->is_shut_down(), false);

  fuchsia::metrics::MetricEventLoggerPtr metric_logger = GetMetricEventLogger();
  EXPECT_TRUE(metric_logger.is_bound());

  lifecycle_->Stop();
  RunLoopUntilIdle();
  EXPECT_EQ(fake_service_->is_shut_down(), true);
  EXPECT_FALSE(metric_logger.is_bound());
  EXPECT_FALSE(lifecycle_.is_bound());
}

TEST_F(CobaltAppTest, NoNewLoggersAfterShutDown) {
  lifecycle_->Stop();
  RunLoopUntilIdle();

  fuchsia::metrics::MetricEventLoggerPtr metric_logger = nullptr;
  fuchsia::metrics::MetricEventLoggerFactory_CreateMetricEventLogger_Result metrics_result;
  fuchsia::metrics::ProjectSpec project;
  project.set_customer_id(1);
  project.set_project_id(testapp_registry::kProjectId);

  metric_event_logger_factory_->CreateMetricEventLogger(
      std::move(project), metric_logger.NewRequest(),
      [&](fuchsia::metrics::MetricEventLoggerFactory_CreateMetricEventLogger_Result result) {
        metrics_result = std::move(result);
      });
  RunLoopUntilIdle();
  EXPECT_TRUE(metrics_result.is_err());
  EXPECT_EQ(metrics_result.err(), fuchsia::metrics::Error::SHUT_DOWN);
  EXPECT_FALSE(metric_logger.is_bound());
}

class CobaltAppKeyFetchTelemetryTest : public gtest::TestLoopFixture {
 protected:
  void SetUp() override {
    ASSERT_TRUE(files::DeletePath(kTestDir, /*recursive=*/true));
    ASSERT_TRUE(files::CreateDirectory(kTestDir));
    ASSERT_EQ(BindReachabilityMonitor(dispatcher(), &context_provider_, &reachability_monitor_),
              ZX_OK);
  }

  static KeyFetcher::ScheduleOptions ImmediateScheduleOptions() {
    return KeyFetcher::ScheduleOptions{
        .max_initial_jitter = zx::sec(0),
        .steady_state_interval = zx::hour(24),
        .steady_state_jitter = zx::sec(0),
        .poll_interval = zx::hour(1),
        .boot_clock = zx::clock::get_boot,
        .urgent_expiry_threshold = zx::hour(int64_t{24} * 7),
        .urgent_poll_interval = zx::hour(1),
        .urgent_poll_jitter = zx::sec(0),
    };
  }

  std::unique_ptr<CobaltApp> CreateApp(
      fidl::InterfaceRequest<fuchsia::process::lifecycle::Lifecycle> lifecycle_handle,
      fit::callback<void()> shutdown, std::unique_ptr<KeyFetcher> key_fetcher,
      std::unique_ptr<logger::LoggerInterface> key_fetch_logger) {
    return std::unique_ptr<CobaltApp>(new CobaltApp(
        context_provider_.TakeContext(), dispatcher(), std::move(lifecycle_handle),
        std::move(shutdown), inspect::Node(), inspect::Node(),
        std::make_unique<testing::FakeCobaltService>(),
        std::make_unique<FakeFuchsiaSystemClock>(dispatcher()),
        /*start_event_aggregator_worker=*/true, /*test_dont_backfill_empty_reports=*/false,
        /*watch_for_user_consent=*/false, std::make_unique<util::SystemClock>(),
        std::move(key_fetcher), std::move(key_fetch_logger)));
  }

  struct KeyFetchLogResult {
    uint32_t call_count = 0;
    Event last_event;
  };

  static std::string BuildPublicKeysBody(const std::string& shuffler_keyset,
                                         const std::string& analyzer_keyset,
                                         int64_t expiration_secs) {
    constexpr uint32_t kShufflerKeyIndex = 9;
    constexpr uint32_t kAnalyzerKeyIndex = 10;
    CobaltPublicKeys keys;
    keys.mutable_dev_shuffler_key()->set_public_tink_keyset(shuffler_keyset);
    keys.mutable_dev_shuffler_key()->set_key_index(kShufflerKeyIndex);
    keys.mutable_dev_shuffler_key()->set_expiration_timestamp_secs(expiration_secs);
    keys.mutable_dev_analyzer_key()->set_public_tink_keyset(analyzer_keyset);
    keys.mutable_dev_analyzer_key()->set_key_index(kAnalyzerKeyIndex);
    keys.mutable_dev_analyzer_key()->set_expiration_timestamp_secs(expiration_secs);
    std::string serialized;
    FX_CHECK(keys.SerializeToString(&serialized));
    return serialized;
  }

  // TODO(https://fxbug.dev/539564173): Replace reading bundled devel public keys with an embedded
  // test Tink public keyset once legacy bundled static keys are removed.
  static std::string BuildBundledPublicKeysBody(int64_t expiration_secs) {
    CobaltEncryptionKey bundled_shuffler;
    FX_CHECK(
        bundled_shuffler.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/shuffler_devel_public")));
    CobaltEncryptionKey bundled_analyzer;
    FX_CHECK(
        bundled_analyzer.ParseFromString(ReadPublicKeyPem("/pkg/data/keys/analyzer_devel_public")));
    return BuildPublicKeysBody(bundled_shuffler.serialized_key(), bundled_analyzer.serialized_key(),
                               expiration_secs);
  }

  KeyFetchLogResult RunInitialKeyFetch(int64_t now_secs, int64_t http_code, std::string body) {
    FakeSystemClock clock(now_secs);
    util::DynamicEncryptedMessageMaker shuffler_maker(&clock);
    util::DynamicEncryptedMessageMaker analyzer_maker(&clock);
    auto key_fetcher = std::make_unique<KeyFetcher>(
        dispatcher(),
        std::make_unique<StubHTTPClient>(http_code, Status::OkStatus(), std::move(body)),
        &shuffler_maker, &analyzer_maker, &clock, system_data::Environment::DEVEL, kTestDir,
        kTestPublicKeysUrl, ImmediateScheduleOptions());
    auto fake_logger = std::make_unique<logger::testing::FakeLogger>();
    logger::testing::FakeLogger* logger_ptr = fake_logger.get();

    fuchsia::process::lifecycle::LifecyclePtr lifecycle;
    std::unique_ptr<CobaltApp> app = CreateApp(
        lifecycle.NewRequest(dispatcher()), [] {}, std::move(key_fetcher), std::move(fake_logger));

    RunLoopUntilIdle();
    return {
        .call_count = logger_ptr->call_count(),
        .last_event = logger_ptr->last_event_logged(),
    };
  }

  static void ExpectSingleKeyFetchStatusEvent(
      const KeyFetchLogResult& result,
      cobalt_internal_registry::KeyFetchStatusMetricDimensionResult expected_result) {
    ASSERT_EQ(result.call_count, 1u);
    EXPECT_EQ(result.last_event.metric_id(), cobalt_internal_registry::kKeyFetchStatusMetricId);
    ASSERT_TRUE(result.last_event.has_occurrence_event());
    EXPECT_EQ(result.last_event.occurrence_event().count(), 1u);
    EXPECT_THAT(result.last_event.occurrence_event().event_code(),
                ::testing::ElementsAre(static_cast<uint32_t>(expected_result)));
  }

  static void LogKeyFetchStatus(CobaltApp* app, KeyFetchStatus status) {
    app->LogKeyFetchStatus(status);
  }

  sys::testing::ComponentContextProvider context_provider_;
  FakeReachabilityMonitor reachability_monitor_;
};

TEST_F(CobaltAppKeyFetchTelemetryTest, NoKeyFetchStatusLoggedBeforeClockSync) {
  FakeSystemClock clock(/*now_secs=*/1000);
  util::DynamicEncryptedMessageMaker shuffler_maker(&clock);
  util::DynamicEncryptedMessageMaker analyzer_maker(&clock);
  auto key_fetcher = std::make_unique<KeyFetcher>(
      dispatcher(), std::make_unique<lib::EmptyHTTPClient>(), &shuffler_maker, &analyzer_maker,
      &clock, system_data::Environment::DEVEL, kTestDir, kTestPublicKeysUrl,
      ImmediateScheduleOptions());
  KeyFetcher* key_fetcher_ptr = key_fetcher.get();
  auto fake_logger = std::make_unique<logger::testing::FakeLogger>();
  logger::testing::FakeLogger* logger_ptr = fake_logger.get();

  fuchsia::process::lifecycle::LifecyclePtr lifecycle;
  std::unique_ptr<CobaltApp> app = CreateApp(
      lifecycle.NewRequest(dispatcher()), [] {}, std::move(key_fetcher), std::move(fake_logger));

  // Even if a network reconnect arrives before the system clock synchronizes,
  // no key fetch attempt occurs and no status is logged.
  key_fetcher_ptr->OnNetworkReconnect();
  EXPECT_EQ(logger_ptr->call_count(), 0u);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, LogKeyFetchStatusIgnoresUninitialized) {
  auto fake_logger = std::make_unique<logger::testing::FakeLogger>();
  logger::testing::FakeLogger* logger_ptr = fake_logger.get();

  fuchsia::process::lifecycle::LifecyclePtr lifecycle;
  std::unique_ptr<CobaltApp> app = CreateApp(
      lifecycle.NewRequest(dispatcher()), [] {}, /*key_fetcher=*/nullptr, std::move(fake_logger));

  LogKeyFetchStatus(app.get(), KeyFetchStatus::kUninitialized);
  EXPECT_EQ(logger_ptr->call_count(), 0u);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, LogsNetworkErrorOnHttpFailure) {
  const KeyFetchLogResult result =
      RunInitialKeyFetch(/*now_secs=*/1000, /*http_code=*/503, /*body=*/"service unavailable");

  ExpectSingleKeyFetchStatusEvent(
      result, cobalt_internal_registry::KeyFetchStatusMetricDimensionResult::NetworkError);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, LogsParseErrorOnCorruptProto) {
  const KeyFetchLogResult result =
      RunInitialKeyFetch(/*now_secs=*/1000, /*http_code=*/200, /*body=*/"not-a-valid-proto");

  ExpectSingleKeyFetchStatusEvent(
      result, cobalt_internal_registry::KeyFetchStatusMetricDimensionResult::ParseError);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, LogsInvalidTinkKeysetOnMalformedKeyset) {
  const std::string body =
      BuildPublicKeysBody("invalid-tink-bytes", "invalid-tink-bytes", /*expiration_secs=*/2000);

  const KeyFetchLogResult result = RunInitialKeyFetch(/*now_secs=*/1000, /*http_code=*/200, body);

  ExpectSingleKeyFetchStatusEvent(
      result, cobalt_internal_registry::KeyFetchStatusMetricDimensionResult::InvalidTinkKeyset);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, LogsExpiredKeyOnExpiredPublicKeys) {
  const std::string body = BuildBundledPublicKeysBody(/*expiration_secs=*/500);

  const KeyFetchLogResult result = RunInitialKeyFetch(/*now_secs=*/1000, /*http_code=*/200, body);

  ExpectSingleKeyFetchStatusEvent(
      result, cobalt_internal_registry::KeyFetchStatusMetricDimensionResult::ExpiredKey);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, LogsSuccessOnValidPublicKeys) {
  const std::string body = BuildBundledPublicKeysBody(/*expiration_secs=*/2000);

  const KeyFetchLogResult result = RunInitialKeyFetch(/*now_secs=*/1000, /*http_code=*/200, body);

  ExpectSingleKeyFetchStatusEvent(
      result, cobalt_internal_registry::KeyFetchStatusMetricDimensionResult::Success);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, KeyFetchStatusNotLoggedAfterLifecycleStop) {
  uint32_t occurrence_calls = 0;
  bool shutdown_called = false;
  FakeSystemClock clock(/*now_secs=*/1000);
  util::DynamicEncryptedMessageMaker shuffler_maker(&clock);
  util::DynamicEncryptedMessageMaker analyzer_maker(&clock);
  auto key_fetcher = std::make_unique<KeyFetcher>(
      dispatcher(), std::make_unique<lib::EmptyHTTPClient>(), &shuffler_maker, &analyzer_maker,
      &clock, system_data::Environment::DEVEL, kTestDir, kTestPublicKeysUrl,
      ImmediateScheduleOptions());
  KeyFetcher* key_fetcher_ptr = key_fetcher.get();

  fuchsia::process::lifecycle::LifecyclePtr lifecycle;
  std::unique_ptr<CobaltApp> app = CreateApp(
      lifecycle.NewRequest(dispatcher()), [&shutdown_called] { shutdown_called = true; },
      std::move(key_fetcher), std::make_unique<FakeCountingKeyFetchLogger>(&occurrence_calls));

  RunLoopUntilIdle();
  ASSERT_EQ(occurrence_calls, 1u);
  ASSERT_EQ(key_fetcher_ptr->consecutive_fetch_failures(), 1u);

  lifecycle->Stop();
  RunLoopUntilIdle();
  EXPECT_TRUE(shutdown_called);

  key_fetcher_ptr->OnNetworkReconnect();
  EXPECT_EQ(key_fetcher_ptr->consecutive_fetch_failures(), 2u);
  EXPECT_EQ(occurrence_calls, 1u);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, KeyFetchStatusNotLoggedAfterAggregateAndUpload) {
  uint32_t occurrence_calls = 0;
  FakeSystemClock clock(/*now_secs=*/1000);
  util::DynamicEncryptedMessageMaker shuffler_maker(&clock);
  util::DynamicEncryptedMessageMaker analyzer_maker(&clock);
  auto key_fetcher = std::make_unique<KeyFetcher>(
      dispatcher(), std::make_unique<lib::EmptyHTTPClient>(), &shuffler_maker, &analyzer_maker,
      &clock, system_data::Environment::DEVEL, kTestDir, kTestPublicKeysUrl,
      ImmediateScheduleOptions());
  KeyFetcher* key_fetcher_ptr = key_fetcher.get();

  fuchsia::process::lifecycle::LifecyclePtr lifecycle;
  std::unique_ptr<CobaltApp> app = CreateApp(
      lifecycle.NewRequest(dispatcher()), [] {}, std::move(key_fetcher),
      std::make_unique<FakeCountingKeyFetchLogger>(&occurrence_calls));

  RunLoopUntilIdle();
  ASSERT_EQ(occurrence_calls, 1u);
  ASSERT_EQ(key_fetcher_ptr->consecutive_fetch_failures(), 1u);

  fuchsia::cobalt::AggregateAndUploadPtr aggregate_and_upload;
  context_provider_.ConnectToPublicService(aggregate_and_upload.NewRequest());
  bool aggregate_complete = false;
  aggregate_and_upload->AggregateAndUploadMetricEvents(
      [&aggregate_complete] { aggregate_complete = true; });
  RunLoopUntilIdle();
  ASSERT_TRUE(aggregate_complete);

  key_fetcher_ptr->OnNetworkReconnect();
  EXPECT_EQ(key_fetcher_ptr->consecutive_fetch_failures(), 2u);
  EXPECT_EQ(occurrence_calls, 1u);
}

TEST_F(CobaltAppKeyFetchTelemetryTest, KeyFetchStatusLogFailureStillLogsNextStatus) {
  class StubFailingKeyFetchLogger : public logger::testing::FakeLogger {
   public:
    StubFailingKeyFetchLogger(Status error_status, uint32_t* occurrence_calls)
        : error_status_(std::move(error_status)), occurrence_calls_(occurrence_calls) {}

    Status LogOccurrence(uint32_t metric_id, uint64_t count,
                         const std::vector<uint32_t>& event_codes) override {
      ++(*occurrence_calls_);
      FakeLogger::LogOccurrence(metric_id, count, event_codes).IgnoreError();
      return error_status_;
    }

   private:
    const Status error_status_;
    uint32_t* occurrence_calls_;
  };

  uint32_t occurrence_calls = 0;
  FakeSystemClock clock(/*now_secs=*/1000);
  util::DynamicEncryptedMessageMaker shuffler_maker(&clock);
  util::DynamicEncryptedMessageMaker analyzer_maker(&clock);
  auto key_fetcher = std::make_unique<KeyFetcher>(
      dispatcher(), std::make_unique<lib::EmptyHTTPClient>(), &shuffler_maker, &analyzer_maker,
      &clock, system_data::Environment::DEVEL, kTestDir, kTestPublicKeysUrl,
      ImmediateScheduleOptions());
  KeyFetcher* key_fetcher_ptr = key_fetcher.get();
  auto failing_logger = std::make_unique<StubFailingKeyFetchLogger>(
      Status(StatusCode::RESOURCE_EXHAUSTED, "quota exceeded"), &occurrence_calls);

  fuchsia::process::lifecycle::LifecyclePtr lifecycle;
  std::unique_ptr<CobaltApp> app = CreateApp(
      lifecycle.NewRequest(dispatcher()), [] {}, std::move(key_fetcher), std::move(failing_logger));

  RunLoopUntilIdle();
  ASSERT_EQ(occurrence_calls, 1u);

  key_fetcher_ptr->OnNetworkReconnect();
  EXPECT_EQ(occurrence_calls, 2u);
}

}  // namespace cobalt
