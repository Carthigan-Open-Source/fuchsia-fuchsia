// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachment_providers.h"

#include <lib/syslog/cpp/macros.h>

#include <utility>

#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/lib/backoff/exponential_backoff.h"

namespace forensics::feedback {
namespace {

// TODO(https://fxbug.dev/594380879): Support patterns in the snapshot attachment allowlist instead
// of expanding log.system.previous_boot.txt to all keys returned by previous_boot_logs. This
// currently also pulls in log.system.previous_boot_*.txt and annotations.previous_boot*.json.
std::set<std::string> AddPreviousBootAttachmentKeys(const AttachmentProvider* previous_boot_logs,
                                                    std::set<std::string> allowlist) {
  FX_CHECK(previous_boot_logs != nullptr);
  if (allowlist.contains(feedback_data::kAttachmentLogSystemPrevious)) {
    allowlist.merge(previous_boot_logs->GetKeys());
  }
  return allowlist;
}

}  // namespace

AttachmentProviders::AttachmentProviders(
    async_dispatcher_t* dispatcher, std::shared_ptr<sys::ServiceDirectory> services,
    std::shared_ptr<sys::ServiceDirectory> system_log_recorder_services,
    std::unique_ptr<AttachmentProvider> previous_boot_logs, timekeeper::Clock* clock,
    RedactorBase* redactor, feedback_data::InspectDataBudget* inspect_data_budget,
    std::set<std::string> allowlist, cobalt::Logger* cobalt, zx::job root_job)
    : kernel_log_(dispatcher, services, AttachmentProviderBackoff(), redactor),
      system_log_(dispatcher, std::move(system_log_recorder_services),
                  std::make_unique<backoff::ExponentialBackoff>(zx::sec(1), 2u, zx::min(5)),
                  redactor, cobalt),
      inspect_(dispatcher, services, AttachmentProviderBackoff(), inspect_data_budget, redactor),
      previous_boot_inspect_(dispatcher, services, AttachmentProviderBackoff(), redactor,
                             kPreviousBootInspectPath),
      previous_boot_logs_(std::move(previous_boot_logs)),
      previous_boot_kernel_log_(feedback_data::kAttachmentLogKernelPrevious,
                                forensics::feedback::kPreviousBootKernelLogPath,
                                /*warn_if_unavailable=*/false),
      previous_boot_serial_log_(feedback_data::kAttachmentLogSerialPrevious,
                                forensics::feedback::kPreviousBootSerialLogPath,
                                /*warn_if_unavailable=*/false),
      kernel_boot_options_(feedback_data::kAttachmentKernelBootOptions, kKernelBootOptionsPath),
      process_tree_(std::move(root_job)),
      allowlist_(AddPreviousBootAttachmentKeys(previous_boot_logs_.get(), std::move(allowlist))),
      attachment_manager_(dispatcher, clock, allowlist_,
                          {
                              &kernel_log_,
                              &previous_boot_kernel_log_,
                              &previous_boot_serial_log_,
                              &system_log_,
                              previous_boot_logs_.get(),
                              &inspect_,
                              &previous_boot_inspect_,
                              &kernel_boot_options_,
                              &process_tree_,
                          }) {
  if (allowlist_.empty()) {
    FX_LOGS(WARNING)
        << "Attachment allowlist is empty, no platform attachments will be collected or returned";
  }
}

std::unique_ptr<backoff::Backoff> AttachmentProviders::AttachmentProviderBackoff() {
  return std::unique_ptr<backoff::Backoff>(
      new backoff::ExponentialBackoff(zx::min(1), 2u, zx::hour(1)));
}

}  // namespace forensics::feedback
