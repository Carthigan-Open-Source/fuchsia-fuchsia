// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachments/previous_boot_inspect.h"

#include <lib/async/cpp/task.h>
#include <lib/fdio/fd.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>
#include <unistd.h>

#include <utility>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/lib/files/file.h"

namespace forensics::feedback {

PreviousBootInspect::PreviousBootInspect(async_dispatcher_t* dispatcher,
                                         std::shared_ptr<sys::ServiceDirectory> services,
                                         std::unique_ptr<backoff::Backoff> backoff,
                                         RedactorBase* redactor, std::string path)
    : dispatcher_(dispatcher),
      services_(std::move(services)),
      backoff_(std::move(backoff)),
      redactor_(redactor),
      path_(std::move(path)) {
  // Don't fetch previous boot Inspect if it has already been written to path_.
  if (files::IsFile(path_)) {
    return;
  }

  WatchPreviousBootData();
}

void PreviousBootInspect::on_fidl_error(const fidl::UnbindInfo error) {
  FX_PLOGS(WARNING, error.status())
      << "Lost connection to fuchsia.diagnostics.persistence.PreviousBootDataProvider";
  data_provider_ = fidl::Client<fuchsia_diagnostics_persistence::PreviousBootDataProvider>();

  async::PostDelayedTask(
      dispatcher_,
      [self = ptr_factory_.GetWeakPtr()] {
        if (self) {
          self->WatchPreviousBootData();
        }
      },
      backoff_->GetNext());
}

void PreviousBootInspect::handle_unknown_event(
    const fidl::UnknownEventMetadata<fuchsia_diagnostics_persistence::PreviousBootDataProvider>
        metadata) {
  FX_LOGS(WARNING) << "Unexpected event ordinal: " << metadata.event_ordinal;
}

void PreviousBootInspect::WatchPreviousBootData() {
  auto [client, server] =
      fidl::Endpoints<fuchsia_diagnostics_persistence::PreviousBootDataProvider>::Create();
  services_->Connect(
      fidl::DiscoverableProtocolName<fuchsia_diagnostics_persistence::PreviousBootDataProvider>,
      server.TakeChannel());
  data_provider_ = fidl::Client(std::move(client), dispatcher_, this);

  fuchsia_diagnostics_persistence::PreviousBootDataProviderOptions options;
  options.format(fuchsia_diagnostics_persistence::InspectFormat::kJson);

  data_provider_->WatchPreviousBootData({{.options = std::move(options)}})
      .Then(
          [this](fidl::Result<
                 fuchsia_diagnostics_persistence::PreviousBootDataProvider::WatchPreviousBootData>&
                     result) {
            // Errors other than kUnknownMethod unbind |data_provider_|, and on_fidl_error()
            // handles reconnecting.
            if (result.is_ok()) {
              OnDataReceived(std::move(result->data()));
            } else if (result.error_value().reason() == fidl::Reason::kUnknownMethod) {
              OnError();
            }
          });
}

void PreviousBootInspect::OnError() {
  FX_LOGS(WARNING) << "Failed to watch previous boot inspect data";
  error_ = Error::kMissingValue;
  data_provider_ = fidl::Client<fuchsia_diagnostics_persistence::PreviousBootDataProvider>();
  auto completers = std::move(completers_);
  for (auto& [ticket, completer] : completers) {
    if (completer != nullptr) {
      completer(AttachmentData(Error::kMissingValue));
    }
  }
}

void PreviousBootInspect::OnDataReceived(fuchsia_diagnostics_persistence::PreviousBootData data) {
  if (!data.inspect().has_value() || !data.inspect()->is_valid()) {
    FX_LOGS(WARNING) << "Previous boot inspect data is missing or invalid";
    error_ = Error::kMissingValue;
  } else {
    zx::channel channel = data.inspect()->TakeChannel();
    int fd = -1;
    if (const zx_status_t status = fdio_fd_create(channel.release(), &fd); status != ZX_OK) {
      FX_PLOGS(WARNING, status) << "Failed to create fd from previous boot inspect file";
      error_ = Error::kFileReadFailure;
    } else {
      std::string inspect_json;
      if (!files::ReadFileDescriptorToString(fd, &inspect_json) || inspect_json.empty()) {
        FX_LOGS(WARNING) << "Failed to read previous boot inspect file content";
        error_ = Error::kMissingValue;
      } else {
        redactor_->RedactJson(inspect_json);
        if (!files::WriteFile(path_, inspect_json)) {
          FX_LOGS(WARNING) << "Failed to write previous boot inspect to file: " << path_;
          error_ = Error::kFileWriteFailure;
        }
      }
      close(fd);
    }
  }

  data_provider_ = fidl::Client<fuchsia_diagnostics_persistence::PreviousBootDataProvider>();

  auto completers = std::move(completers_);
  for (auto& [ticket, completer] : completers) {
    if (completer != nullptr) {
      completer(error_.has_value() ? AttachmentData(*error_) : ReadAttachmentData());
    }
  }
}

AttachmentData PreviousBootInspect::ReadAttachmentData() const {
  std::string inspect_json;
  if (!files::ReadFileToString(path_, &inspect_json)) {
    FX_LOGS(WARNING) << "Failed to read previous boot inspect file: " << path_;
    return AttachmentData(Error::kFileReadFailure);
  }

  if (inspect_json.empty()) {
    FX_LOGS(WARNING) << "Previous boot inspect file was empty: " << path_;
    return AttachmentData(Error::kMissingValue);
  }

  return AttachmentData(std::move(inspect_json));
}

::fpromise::promise<AttachmentData> PreviousBootInspect::Get(const uint64_t ticket) {
  FX_CHECK(!completers_.contains(ticket)) << "Ticket used twice: " << ticket;

  if (files::IsFile(path_)) {
    return ::fpromise::make_ok_promise(ReadAttachmentData());
  }

  if (error_.has_value()) {
    return ::fpromise::make_ok_promise(AttachmentData(*error_));
  }

  ::fpromise::bridge<AttachmentData, void> bridge;
  completers_[ticket] = [completer = std::move(bridge.completer)](AttachmentData value) mutable {
    completer.complete_ok(std::move(value));
  };

  return bridge.consumer.promise_or(::fpromise::ok(AttachmentData(Error::kLogicError)));
}

void PreviousBootInspect::ForceCompletion(const uint64_t ticket, const Error error) {
  if (completers_.contains(ticket) && completers_[ticket] != nullptr) {
    auto completer = std::move(completers_[ticket]);
    completers_.erase(ticket);
    completer(AttachmentData(error));
  }
}

}  // namespace forensics::feedback
