// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback_data/data_provider.h"

#include <fidl/fuchsia.feedback/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/fidl.h>
#include <lib/async/cpp/task.h>
#include <lib/fpromise/result.h>
#include <lib/inspect/cpp/vmo/types.h>
#include <lib/stdcompat/string_view.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <vector>

#include <contrib/minizip/unzip.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/annotations/annotation_manager.h"
#include "src/developer/forensics/feedback/annotations/constants.h"
#include "src/developer/forensics/feedback/annotations/types.h"
#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/tests/stub_attachment_provider.h"
#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/stubs/cobalt_logger_factory.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/archive.h"
#include "src/lib/files/file.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/lib/timekeeper/test_clock.h"
#include "src/lib/uuid/uuid.h"
#include "third_party/rapidjson/include/rapidjson/document.h"
#include "third_party/rapidjson/include/rapidjson/schema.h"

namespace forensics {
namespace feedback_data {
namespace {

using fuchsia_feedback::Annotation;
using fuchsia_feedback::Snapshot;
using testing::UnorderedElementsAreArray;

const std::set<std::string> kDefaultAnnotations = {
    feedback::kBuildBoardKey, feedback::kBuildLatestCommitDateKey, feedback::kBuildProductKey,
    feedback::kDeviceBoardNameKey};

constexpr zx::duration kDefaultSnapshotFlowDuration = zx::usec(5);

// Timeout for a single asynchronous piece of data, e.g., syslog collection, if the client didn't
// specify one.
//
// 30s seems reasonable to collect everything.
constexpr zx::duration kDefaultDataTimeout = zx::sec(30);

// Unit-tests the implementation of the fuchsia.feedback.DataProvider FIDL interface.
class DataProviderTest : public UnitTestFixture {
 public:
  void SetUp() override {
    cobalt_ = std::make_unique<cobalt::Logger>(dispatcher(), services(), &clock_);
    SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

    inspect_node_manager_ = std::make_unique<InspectNodeManager>(&InspectRoot());
    inspect_data_budget_ = std::make_unique<InspectDataBudget>(
        "non-existent_path", inspect_node_manager_.get(), cobalt_.get());
  }

 protected:
  void SetUpDataProvider(
      const std::set<std::string>& default_snapshot_annotations = kDefaultAnnotations,
      const feedback::AttachmentKeys& attachment_allowlist = {},
      const std::map<std::string, ErrorOrString>& startup_annotations = {},
      const std::vector<feedback::AttachmentProvider*>& attachment_providers = {},
      const std::vector<feedback::AttachmentProvider*>& opt_in_attachment_providers = {}) {
    std::set<std::string> allowlist;
    for (const auto& [k, v] : startup_annotations) {
      allowlist.insert(k);
    }
    annotation_manager_ =
        std::make_unique<feedback::AnnotationManager>(dispatcher(), allowlist, startup_annotations);
    attachment_manager_ = std::make_unique<feedback::AttachmentManager>(
        dispatcher(), &clock_, attachment_allowlist, attachment_providers,
        opt_in_attachment_providers);
    data_provider_ = std::make_unique<DataProvider>(
        dispatcher(), services(), &clock_, &redactor_, default_snapshot_annotations,
        attachment_manager_->Allowlist(), cobalt_.get(), annotation_manager_.get(),
        attachment_manager_.get(), inspect_data_budget_.get());
  }

  Snapshot GetSnapshot(std::optional<zx::channel> channel = std::nullopt,
                       zx::duration snapshot_flow_duration = kDefaultSnapshotFlowDuration) {
    FX_CHECK(data_provider_);

    zx::result endpoints = fidl::CreateEndpoints<fuchsia_feedback::DataProvider>();
    FX_CHECK(endpoints.is_ok());

    fidl::ServerBinding<fuchsia_feedback::DataProvider> binding(
        dispatcher(), std::move(endpoints->server), data_provider_.get(),
        fidl::kIgnoreBindingClosure);
    fidl::Client client(std::move(endpoints->client), dispatcher());

    Snapshot snapshot;

    // We can set |clock_|'s start and end times because the call to start the timer happens
    // before the posted task that advances |clock_|, while the call to end it happens in a task
    // that is posted on the loop after that.
    clock_.SetMonotonic(zx::time_monotonic(0));
    fuchsia_feedback::GetSnapshotParameters params;
    if (channel) {
      params.response_channel(*std::move(channel));
    }
    client->GetSnapshot(std::move(params))
        .Then([&snapshot](fidl::Result<fuchsia_feedback::DataProvider::GetSnapshot>& result) {
          if (result.is_ok()) {
            snapshot = std::move(result->snapshot());
          }
        });
    async::PostTask(dispatcher(), [this, snapshot_flow_duration]() {
      clock_.SetMonotonic(zx::time_monotonic(0) + snapshot_flow_duration);
    });
    RunLoopUntilIdle();
    return snapshot;
  }

  std::pair<feedback::Annotations, fuchsia_feedback::Attachment> GetSnapshotInternal(
      const std::string& uuid = uuid::Generate(),
      zx::duration snapshot_flow_duration = kDefaultSnapshotFlowDuration) {
    FX_CHECK(data_provider_);

    feedback::Annotations annotations;
    fuchsia_feedback::Attachment archive;

    // We can set |clock_|'s start and end times because the call to start the timer happens
    // independently of the loop while the call to end it happens in a task that is posted on the
    // loop. So, as long the end time is set before the loop is run, a non-zero duration will be
    // recorded.
    clock_.SetMonotonic(zx::time_monotonic(0));
    data_provider_->GetSnapshotInternal(
        kDefaultDataTimeout, uuid,
        [&annotations, &archive](feedback::Annotations resultAnnotations,
                                 fuchsia_feedback::Attachment resultArchive) {
          annotations = std::move(resultAnnotations);
          archive = std::move(resultArchive);
        });
    clock_.SetMonotonic(zx::time_monotonic(0) + snapshot_flow_duration);
    RunLoopUntilIdle();
    return {std::move(annotations), std::move(archive)};
  }

  size_t NumCurrentServedArchives() { return data_provider_->NumCurrentServedArchives(); }

  std::map<std::string, std::string> UnpackSnapshot(const Snapshot& snapshot) {
    FX_CHECK(snapshot.archive().has_value());
    FX_CHECK(snapshot.archive()->key() == kSnapshotFilename);
    return UnpackArchive(*snapshot.archive());
  }

  std::map<std::string, std::string> UnpackArchive(const fuchsia_feedback::Attachment& archive) {
    std::map<std::string, std::string> unpacked_attachments;
    FX_CHECK(Unpack(archive.value(), &unpacked_attachments));
    return unpacked_attachments;
  }

 private:
  timekeeper::TestClock clock_;
  std::unique_ptr<feedback::AnnotationManager> annotation_manager_;
  std::unique_ptr<cobalt::Logger> cobalt_;
  IdentityRedactor redactor_{inspect::BoolProperty()};
  std::unique_ptr<feedback::AttachmentManager> attachment_manager_;

 protected:
  std::unique_ptr<DataProvider> data_provider_;

 private:
  std::unique_ptr<InspectNodeManager> inspect_node_manager_;
  std::unique_ptr<InspectDataBudget> inspect_data_budget_;
};

TEST_F(DataProviderTest, GetSnapshot_SmokeTest) {
  SetUpDataProvider();

  Snapshot snapshot = GetSnapshot();

  // There will always be a "manifest.json" so there will always be an archive.

  ASSERT_TRUE(snapshot.archive().has_value());

  const uint64_t archive_size = snapshot.archive()->value().size();
  ASSERT_TRUE(archive_size > 0);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::SnapshotGenerationFlow::kSuccess,
                                kDefaultSnapshotFlowDuration.to_usecs()),
                  cobalt::Event(cobalt::SnapshotVersion::kV_01, archive_size),
              }));
}

TEST_F(DataProviderTest, GetSnapshotInvalidChannel) {
  SetUpDataProvider();

  zx::channel server_end;

  ASSERT_EQ(NumCurrentServedArchives(), 0u);
  GetSnapshot(std::optional<zx::channel>(std::move(server_end)));

  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 0u);
}

TEST_F(DataProviderTest, GetSnapshotViaChannel) {
  SetUpDataProvider();

  zx::channel server_end, client_end;
  ZX_ASSERT(zx::channel::create(0, &client_end, &server_end) == ZX_OK);

  ASSERT_EQ(NumCurrentServedArchives(), 0u);
  Snapshot snapshot = GetSnapshot(std::optional<zx::channel>(std::move(server_end)));

  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 1u);

  {
    // Archive sent through channel, so no archive here in snapshot.
    ASSERT_FALSE(snapshot.archive().has_value());

    fidl::Client<fuchsia_io::File> archive(fidl::ClientEnd<fuchsia_io::File>(std::move(client_end)),
                                           dispatcher());
    ASSERT_TRUE(archive.is_valid());

    // Get archive attributes.
    uint64_t archive_size{};
    archive->GetAttributes({fuchsia_io::NodeAttributesQuery::kContentSize})
        .Then([&archive_size](fidl::Result<fuchsia_io::File::GetAttributes>& result) {
          ASSERT_TRUE(result.is_ok());
          if (result->immutable_attributes().content_size().has_value()) {
            archive_size = *result->immutable_attributes().content_size();
          }
        });

    RunLoopUntilIdle();
    ASSERT_TRUE(archive_size > 0);

    uint64_t read_count = 0;
    uint64_t increment = 0;
    do {
      // Reset so a failed read ends the loop instead of reusing the previous size.
      increment = 0;
      archive->Read({fuchsia_io::kMaxBuf})
          .Then([&increment](fidl::Result<fuchsia_io::File::Read>& result) {
            ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
            increment = result->data().size();
          });
      RunLoopUntilIdle();
      read_count += increment;
    } while (increment);

    ASSERT_EQ(archive_size, read_count);

    EXPECT_THAT(ReceivedCobaltEvents(),
                UnorderedElementsAreArray({
                    cobalt::Event(cobalt::SnapshotGenerationFlow::kSuccess,
                                  kDefaultSnapshotFlowDuration.to_usecs()),
                    cobalt::Event(cobalt::SnapshotVersion::kV_01, archive_size),
                }));
  }

  // The channel went out of scope
  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 0u);
}

TEST_F(DataProviderTest, GetMultipleSnapshotViaChannel) {
  SetUpDataProvider();

  zx::channel server_end_1, client_end_1;
  zx::channel server_end_2, client_end_2;
  zx::channel server_end_3, client_end_3;
  ZX_ASSERT(zx::channel::create(0, &client_end_1, &server_end_1) == ZX_OK);
  ZX_ASSERT(zx::channel::create(0, &client_end_2, &server_end_2) == ZX_OK);
  ZX_ASSERT(zx::channel::create(0, &client_end_3, &server_end_3) == ZX_OK);

  ASSERT_EQ(NumCurrentServedArchives(), 0u);

  // Serve clients.
  GetSnapshot(std::optional<zx::channel>(std::move(server_end_1)));
  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 1u);

  GetSnapshot(std::optional<zx::channel>(std::move(server_end_2)));
  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 2u);

  GetSnapshot(std::optional<zx::channel>(std::move(server_end_3)));
  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 3u);

  // Close clients.
  client_end_2.reset();
  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 2u);

  client_end_1.reset();
  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 1u);

  client_end_3.reset();
  RunLoopUntilIdle();
  ASSERT_EQ(NumCurrentServedArchives(), 0u);
}

TEST_F(DataProviderTest, GetSnapshot_AnnotationsAsAttachment) {
  SetUpDataProvider();

  Snapshot snapshot = GetSnapshot();
  std::map<std::string, std::string> unpacked_attachments = UnpackSnapshot(snapshot);

  // There should be an "annotations.json" attachment present in the snapshot.
  ASSERT_NE(unpacked_attachments.find(kAttachmentAnnotations), unpacked_attachments.end());
  const std::string annotations_json = unpacked_attachments[kAttachmentAnnotations];
  ASSERT_FALSE(annotations_json.empty());

  // JSON verification.
  // We check that the output is a valid JSON and that it matches the schema.
  rapidjson::Document json;
  ASSERT_FALSE(json.Parse(annotations_json.c_str()).HasParseError());
  rapidjson::Document schema_json;
  ASSERT_FALSE(schema_json
                   .Parse(fxl::StringPrintf(
                       R"({
  "type": "object",
 "properties": {
    "%s": {
      "type": "string"
    },
    "%s": {
      "type": "string"
    },
    "%s": {
      "type": "string"
    },
    "%s": {
      "type": "string"
    }
  },
  "additionalProperties": false
})",
                       feedback::kBuildBoardKey, feedback::kBuildLatestCommitDateKey,
                       feedback::kBuildProductKey, feedback::kDeviceBoardNameKey))
                   .HasParseError());
  rapidjson::SchemaDocument schema(schema_json);
  rapidjson::SchemaValidator validator(schema);
  EXPECT_TRUE(json.Accept(validator));
}

TEST_F(DataProviderTest, GetSnapshot_ManifestAsAttachment) {
  SetUpDataProvider();

  Snapshot snapshot = GetSnapshot();
  const std::map<std::string, std::string> unpacked_attachments = UnpackSnapshot(snapshot);

  // There should be a "metadata.json" attachment present in the snapshot.
  ASSERT_NE(unpacked_attachments.find(kAttachmentMetadata), unpacked_attachments.end());
}

TEST_F(DataProviderTest, GetSnapshot_SingleAttachmentOnEmptyAttachmentAllowlist) {
  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/{});

  Snapshot snapshot = GetSnapshot();
  const std::map<std::string, std::string> unpacked_attachments = UnpackSnapshot(snapshot);
  EXPECT_EQ(unpacked_attachments.count(kAttachmentAnnotations), 1u);
}

TEST_F(DataProviderTest, GetSnapshotAnnotationsInFidl) {
  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/{},
                    {{"annotation1", ErrorOrString("value1")}});

  Snapshot snapshot = GetSnapshot();

  const std::vector<Annotation> expected_annotations = {
      Annotation{{.key = "annotation1", .value = "value1"}}};

  ASSERT_TRUE(snapshot.annotations2().has_value());
  EXPECT_EQ(*snapshot.annotations2(), expected_annotations);
}

TEST_F(DataProviderTest, GetSnapshotUnfilteredAnnotations_DoesNotFilterMissingAnnotations) {
  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/{},
                    {{"annotation1", ErrorOrString(Error::kMissingValue)}});

  auto [annotations, archive] = GetSnapshotInternal();
  EXPECT_EQ(annotations.size(), 1u);
  EXPECT_TRUE(annotations.contains("annotation1"));
}

TEST_F(DataProviderTest, GetSnapshotUnfilteredAnnotations_ReturnsFilledArchive) {
  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/{});

  auto [annotations, archive] = GetSnapshotInternal();
  EXPECT_TRUE(archive.value().size() > 0u);
}

TEST_F(DataProviderTest, GetSnapshot_Timeout) {
  const std::string kSuccessFile = "success.txt";
  const std::string kTimeoutFile = "timeout.txt";
  const std::string kSuccessValue = "success value";
  const std::string kTimeoutValue = "timeout value";

  StubAttachmentProvider provider_successful(kSuccessFile, kTimeoutValue);
  StubAttachmentProvider provider_timeout(kTimeoutFile, kTimeoutValue);

  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/
                    {
                        kSuccessFile,
                        kTimeoutFile,
                    },
                    /*startup_annotations=*/{},
                    /*attachment_providers=*/
                    {
                        &provider_successful,
                        &provider_timeout,
                    });

  feedback::Annotations annotations;
  fuchsia_feedback::Attachment archive;

  data_provider_->GetSnapshotInternal(
      zx::sec(1), uuid::Generate(),
      [&annotations, &archive](feedback::Annotations result_annotations,
                               fuchsia_feedback::Attachment result_archive) {
        annotations = std::move(result_annotations);
        archive = std::move(result_archive);
      });

  provider_successful.CompleteSuccessfully(kSuccessValue);
  RunLoopFor(zx::sec(5));

  ASSERT_TRUE(archive.value().size() > 0u);

  std::map<std::string, std::string> unpacked_attachments = UnpackArchive(archive);

  // There should be |kAttachmentMetadata|, |kSuccessFile| and |kTimeoutFile| attachments present in
  // the snapshot.
  EXPECT_NE(unpacked_attachments.find(kAttachmentMetadata), unpacked_attachments.end());
  ASSERT_NE(unpacked_attachments.find(kSuccessFile), unpacked_attachments.end());
  ASSERT_NE(unpacked_attachments.find(kTimeoutFile), unpacked_attachments.end());

  EXPECT_EQ(unpacked_attachments[kSuccessFile], kSuccessValue);
  EXPECT_EQ(unpacked_attachments[kTimeoutFile], kTimeoutValue);
}

TEST_F(DataProviderTest, GetSnapshotInternalUsesUuid) {
  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/{});
  const auto [annotations, archive] = GetSnapshotInternal("test-uuid");

  ASSERT_TRUE(archive.value().size() > 0u);

  std::map<std::string, std::string> unpacked_attachments = UnpackArchive(archive);

  EXPECT_NE(unpacked_attachments.find(kAttachmentMetadata), unpacked_attachments.end());
  EXPECT_TRUE(cpp23::contains(unpacked_attachments[kAttachmentMetadata],
                              R"("snapshot_uuid": "test-uuid")"));
}

uLong GetZipCompressionMethod(const fuchsia_mem::Buffer& archive, const std::string& filename) {
  std::vector<uint8_t> bytes(archive.size());
  FX_CHECK(archive.vmo().read(bytes.data(), 0, bytes.size()) == ZX_OK);

  files::ScopedTempDir tmp_dir;
  std::string archive_path;
  FX_CHECK(tmp_dir.NewTempFile(&archive_path));
  FX_CHECK(
      files::WriteFile(archive_path, reinterpret_cast<const char*>(bytes.data()), bytes.size()));

  unzFile uf = unzOpen64(archive_path.c_str());
  FX_CHECK(uf != nullptr);
  FX_CHECK(unzLocateFile(uf, filename.c_str(), /*iCaseSensitivity=*/1) == UNZ_OK);

  unz_file_info64 file_info;
  FX_CHECK(unzGetCurrentFileInfo64(uf, &file_info, nullptr, 0, nullptr, 0, nullptr, 0) == UNZ_OK);
  FX_CHECK(unzClose(uf) == UNZ_OK);
  return file_info.compression_method;
}

TEST_F(DataProviderTest, GetSnapshotIncludesStarnixZxdumpWhenRequested) {
  const std::string binary_zxdump("\x28\xb5\x2f\xfd\x00\x01\xff\xfe", 8);
  StubAttachmentProvider zxdump_provider(kAttachmentStarnixZxdump, "timed_out");

  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/{},
                    /*startup_annotations=*/{}, /*attachment_providers=*/{},
                    /*opt_in_attachment_providers=*/{&zxdump_provider});

  zx::result endpoints = fidl::CreateEndpoints<fuchsia_feedback::DataProvider>();
  ASSERT_TRUE(endpoints.is_ok());
  fidl::ServerBinding<fuchsia_feedback::DataProvider> binding(
      dispatcher(), std::move(endpoints->server), data_provider_.get(),
      fidl::kIgnoreBindingClosure);
  fidl::Client client(std::move(endpoints->client), dispatcher());

  Snapshot snapshot;
  fuchsia_feedback::GetSnapshotParameters params;
  params.include_starnix_zxdump(true);
  client->GetSnapshot(std::move(params))
      .Then([&snapshot](fidl::Result<fuchsia_feedback::DataProvider::GetSnapshot>& result) {
        ASSERT_TRUE(result.is_ok());
        snapshot = std::move(result->snapshot());
      });

  RunLoopUntilIdle();
  zxdump_provider.CompleteSuccessfully(binary_zxdump);
  RunLoopUntilIdle();

  ASSERT_TRUE(snapshot.archive().has_value());
  // ZIP compression method 0 is STORE.
  EXPECT_EQ(GetZipCompressionMethod(snapshot.archive()->value(), kAttachmentStarnixZxdump), 0ul);
  EXPECT_EQ(GetZipCompressionMethod(snapshot.archive()->value(), kAttachmentMetadata),
            static_cast<uLong>(Z_DEFLATED));

  const std::map<std::string, std::string> unpacked = UnpackSnapshot(snapshot);
  ASSERT_TRUE(unpacked.contains(kAttachmentStarnixZxdump));
  EXPECT_EQ(unpacked.at(kAttachmentStarnixZxdump), binary_zxdump);

  rapidjson::Document metadata;
  ASSERT_FALSE(metadata.Parse(unpacked.at(kAttachmentMetadata).c_str()).HasParseError());
  ASSERT_TRUE(metadata["files"].HasMember(kAttachmentStarnixZxdump));
  EXPECT_STREQ(metadata["files"][kAttachmentStarnixZxdump]["state"].GetString(), "complete");
}

TEST_F(DataProviderTest, GetSnapshotOmitsStarnixZxdumpWhenNotRequested) {
  StubAttachmentProvider zxdump_provider(kAttachmentStarnixZxdump, "unexpected");

  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/{},
                    /*startup_annotations=*/{}, /*attachment_providers=*/{},
                    /*opt_in_attachment_providers=*/{&zxdump_provider});

  const Snapshot snapshot = GetSnapshot();
  const std::map<std::string, std::string> unpacked = UnpackSnapshot(snapshot);
  EXPECT_FALSE(unpacked.contains(kAttachmentStarnixZxdump));

  rapidjson::Document metadata;
  ASSERT_FALSE(metadata.Parse(unpacked.at(kAttachmentMetadata).c_str()).HasParseError());
  EXPECT_FALSE(metadata["files"].HasMember(kAttachmentStarnixZxdump));
}

TEST_F(DataProviderTest, GetSnapshotPatternAllowlistUsesConcreteKeysInMetadata) {
  constexpr char kMatchedKey[] = "log.system.previous_boot_2.txt";
  constexpr char kMatchedPattern[] = "log.system.previous_boot_*.txt";
  constexpr char kUnmatchedPattern[] = "annotations.previous_boot*.json";

  StubAttachmentProvider previous_boot_provider(kMatchedKey, "timed_out");
  SetUpDataProvider(kDefaultAnnotations, /*attachment_allowlist=*/
                    {
                        kMatchedPattern,
                        kUnmatchedPattern,
                    },
                    /*startup_annotations=*/{}, /*attachment_providers=*/{&previous_boot_provider});

  feedback::Annotations annotations;
  fuchsia_feedback::Attachment archive;
  data_provider_->GetSnapshotInternal(
      zx::sec(1), uuid::Generate(),
      [&annotations, &archive](feedback::Annotations result_annotations,
                               fuchsia_feedback::Attachment result_archive) {
        annotations = std::move(result_annotations);
        archive = std::move(result_archive);
      });

  previous_boot_provider.CompleteSuccessfully("previous boot 2 logs");
  RunLoopUntilIdle();

  const std::map<std::string, std::string> unpacked = UnpackArchive(archive);
  ASSERT_TRUE(unpacked.contains(kMatchedKey));
  EXPECT_EQ(unpacked.at(kMatchedKey), "previous boot 2 logs");
  EXPECT_FALSE(unpacked.contains(kMatchedPattern));
  EXPECT_FALSE(unpacked.contains(kUnmatchedPattern));

  rapidjson::Document metadata;
  ASSERT_FALSE(metadata.Parse(unpacked.at(kAttachmentMetadata).c_str()).HasParseError());
  ASSERT_TRUE(metadata["files"].HasMember(kMatchedKey));
  EXPECT_STREQ(metadata["files"][kMatchedKey]["state"].GetString(), "complete");
  EXPECT_FALSE(metadata["files"].HasMember(kMatchedPattern));
  EXPECT_FALSE(metadata["files"].HasMember(kUnmatchedPattern));
}

}  // namespace
}  // namespace feedback_data
}  // namespace forensics
