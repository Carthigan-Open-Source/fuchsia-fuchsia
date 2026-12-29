// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_DATA_PROVIDER_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_DATA_PROVIDER_H_

#include <fidl/fuchsia.feedback/cpp/fidl.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/dispatcher.h>
#include <lib/fpromise/promise.h>
#include <lib/sys/cpp/service_directory.h>
#include <lib/vfs/cpp/vmo_file.h>

#include <functional>
#include <map>
#include <memory>

#include "src/developer/forensics/feedback/annotations/annotation_manager.h"
#include "src/developer/forensics/feedback/annotations/metrics.h"
#include "src/developer/forensics/feedback/attachments/attachment_manager.h"
#include "src/developer/forensics/feedback/attachments/metrics.h"
#include "src/developer/forensics/feedback_data/inspect_data_budget.h"
#include "src/developer/forensics/feedback_data/metadata.h"
#include "src/developer/forensics/utils/cobalt/logger.h"
#include "src/developer/forensics/utils/redact/redactor.h"
#include "src/developer/forensics/utils/utc_clock_ready_watcher.h"
#include "src/lib/fsl/vmo/sized_vmo.h"
#include "src/lib/timekeeper/clock.h"

namespace forensics {
namespace feedback_data {

// Serves snapshot archive through a channel using |fuchsia.io.File|
class ServedArchive {
 public:
  explicit ServedArchive(fsl::SizedVmo archive);
  bool Serve(fidl::ServerEnd<fuchsia_io::File> file_server, async_dispatcher_t* dispatcher,
             std::function<void()> completed);

 private:
  vfs::VmoFile file_;
  std::unique_ptr<async::WaitOnce> channel_closed_observer_ = nullptr;
};

// Internal-only class for collecting snapshots that avoids converting data to FIDL domain objects.
// Should be used by Feedback itself because the conversion to FIDL is lossy and information on why
// data is missing, like annotations, is dropped.
class DataProviderInternal {
 public:
  virtual ~DataProviderInternal() = default;

  using GetSnapshotInternalCallback =
      fit::callback<void(feedback::Annotations, fuchsia_feedback::Attachment)>;
  virtual void GetSnapshotInternal(zx::duration timeout, const std::string& uuid,
                                   GetSnapshotInternalCallback callback) = 0;
};

// Provides data useful to attach in feedback reports (crash, user feedback or bug reports).
class DataProvider : public fidl::Server<fuchsia_feedback::DataProvider>,
                     public DataProviderInternal {
 public:
  DataProvider(async_dispatcher_t* dispatcher, std::shared_ptr<sys::ServiceDirectory> services,
               timekeeper::Clock* clock, RedactorBase* redactor,
               const std::set<std::string>& default_snapshot_annotations,
               const feedback::AttachmentKeys& attachment_allowlist, cobalt::Logger* cobalt,
               feedback::AnnotationManager* annotation_manager,
               feedback::AttachmentManager* attachment_manager,
               InspectDataBudget* inspect_data_budget);

  // |fuchsia_feedback::DataProvider|
  void GetAnnotations(GetAnnotationsRequest& request,
                      GetAnnotationsCompleter::Sync& completer) override;
  void GetSnapshot(GetSnapshotRequest& request, GetSnapshotCompleter::Sync& completer) override;
  void GetSnapshotInternal(zx::duration timeout, const std::string& uuid,
                           GetSnapshotInternalCallback callback) override;

  size_t NumCurrentServedArchives() { return served_archives_.size(); }

 private:
  ::fpromise::promise<feedback::Annotations> GetAnnotations(const zx::duration timeout);
  ::fpromise::promise<feedback::Attachments> GetAttachments(
      const zx::duration timeout, const feedback::AttachmentKeys& opt_in_attachments = {});
  void GetSnapshotInternal(zx::duration timeout, const std::string& uuid,
                           fit::callback<void(feedback::Annotations, fsl::SizedVmo)> callback,
                           const feedback::AttachmentKeys& opt_in_attachments = {});

  bool ServeArchive(fsl::SizedVmo archive, fidl::ServerEnd<fuchsia_io::File> file_server);

  async_dispatcher_t* dispatcher_;
  std::shared_ptr<sys::ServiceDirectory> services_;
  UtcClockReadyWatcher utc_clock_ready_watcher_;
  Metadata metadata_;
  cobalt::Logger* cobalt_;

  feedback::AnnotationManager* annotation_manager_;
  feedback::AnnotationMetrics annotation_metrics_;

  feedback::AttachmentManager* attachment_manager_;
  feedback::AttachmentMetrics attachment_metrics_;

  async::Executor executor_;

  InspectDataBudget* inspect_data_budget_;

  std::map<size_t, std::unique_ptr<ServedArchive>> served_archives_;
  size_t next_served_archive_index_ = 0;
};

}  // namespace feedback_data
}  // namespace forensics

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_DATA_DATA_PROVIDER_H_
