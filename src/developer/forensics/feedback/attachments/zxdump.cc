// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachments/zxdump.h"

#include <lib/fpromise/bridge.h>
#include <lib/syslog/cpp/macros.h>

#include <string>
#include <utility>

#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/developer/forensics/utils/vmo.h"

namespace forensics::feedback {
namespace {

using fuchsia_debugger_internal::CollectError;
using fuchsia_debugger_internal::CollectOptions;
using fuchsia_debugger_internal::DumpMode;
using fuchsia_debugger_internal::DumpTarget;
using fuchsia_debugger_internal::StarnixTarget;
using fuchsia_debugger_internal::ZxdumpCollector;
using fuchsia_debugger_internal::ZxdumpCollectorCollectRequest;

Error CollectErrorToForensicsError(const CollectError error) {
  switch (error) {
    case CollectError::kTimeout:
      return Error::kTimeout;
    case CollectError::kTargetNotFound:
    case CollectError::kBusy:
    case CollectError::kInternalError:
      return Error::kMissingValue;
    case CollectError::kOutputLimitExceeded:
      return Error::kBadValue;
    case CollectError::kInvalidArgs:
      return Error::kLogicError;
    case CollectError::kCanceled:
      return Error::kConnectionError;
    default:
      return Error::kMissingValue;
  }
}

}  // namespace

StarnixDump::StarnixDump(async_dispatcher_t* dispatcher,
                         std::shared_ptr<sys::ServiceDirectory> services)
    : dispatcher_(dispatcher), services_(std::move(services)) {}

AttachmentKeys StarnixDump::GetKeys() const { return {feedback_data::kAttachmentStarnixZxdump}; }

::fpromise::promise<AttachmentDataMap> StarnixDump::Get(const uint64_t ticket) {
  FX_CHECK(!requests_.contains(ticket)) << "Ticket used twice: " << ticket;

  if (services_ == nullptr) {
    FX_LOGS(WARNING) << "Service directory is null, cannot connect to ZxdumpCollector";
    return ::fpromise::make_ok_promise(MakeAttachmentDataMap(
        feedback_data::kAttachmentStarnixZxdump, AttachmentData(Error::kConnectionError)));
  }

  zx::result endpoints = fidl::CreateEndpoints<ZxdumpCollector>();
  if (endpoints.is_error()) {
    FX_PLOGS(ERROR, endpoints.status_value()) << "Failed to create ZxdumpCollector endpoints";
    return ::fpromise::make_ok_promise(MakeAttachmentDataMap(
        feedback_data::kAttachmentStarnixZxdump, AttachmentData(Error::kConnectionError)));
  }

  services_->Connect(fidl::DiscoverableProtocolName<ZxdumpCollector>,
                     endpoints->server.TakeChannel());

  ::fpromise::bridge<AttachmentDataMap> bridge;
  auto [it, inserted] = requests_.emplace(
      ticket,
      ActiveRequest{
          .completer = std::move(bridge.completer),
          .client = fidl::Client<ZxdumpCollector>(std::move(endpoints->client), dispatcher_),
      });
  FX_CHECK(inserted);

  ZxdumpCollectorCollectRequest request;
  request.target(DumpTarget::WithStarnix(StarnixTarget{}));
  CollectOptions options;
  options.mode(DumpMode::kStacksOnly);
  request.options(std::move(options));

  it->second.client->Collect(request).Then([this, ticket](
                                               fidl::Result<ZxdumpCollector::Collect>& result) {
    if (result.is_error()) {
      FX_LOGS(WARNING) << "ZxdumpCollector.Collect failed: "
                       << result.error_value().FormatDescription();
      const Error error = result.error_value().is_framework_error()
                              ? FidlErrorToForensicsError(result.error_value().framework_error())
                              : CollectErrorToForensicsError(result.error_value().domain_error());
      Complete(ticket, AttachmentData(error));
      return;
    }

    if (!result->dump().has_value() || !result->dump()->is_valid()) {
      FX_LOGS(WARNING) << "ZxdumpCollector.Collect returned missing or invalid VMO";
      Complete(ticket, AttachmentData(Error::kBadValue));
      return;
    }

    zx::result<std::string> contents = StringFromVmo(*result->dump());
    if (contents.is_error()) {
      Complete(ticket, AttachmentData(Error::kBadValue));
      return;
    }

    if (contents->empty()) {
      Complete(ticket, AttachmentData(Error::kMissingValue));
      return;
    }

    Complete(ticket, AttachmentData(std::move(*contents)));
  });

  return bridge.consumer.promise_or(::fpromise::ok(MakeAttachmentDataMap(
      feedback_data::kAttachmentStarnixZxdump, AttachmentData(Error::kLogicError))));
}

void StarnixDump::ForceCompletion(const uint64_t ticket, const Error error) {
  Complete(ticket, AttachmentData(error));
}

void StarnixDump::Complete(const uint64_t ticket, AttachmentData data) {
  ::fpromise::completer<AttachmentDataMap> completer;
  {
    auto node = requests_.extract(ticket);
    if (!node) {
      return;
    }

    // Close the FIDL client first so channel closure cancels server work.
    completer = std::move(node.mapped().completer);
  }

  if (completer) {
    completer.complete_ok(
        MakeAttachmentDataMap(feedback_data::kAttachmentStarnixZxdump, std::move(data)));
  }
}

}  // namespace forensics::feedback
