// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_ATTACHMENTS_ZXDUMP_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_ATTACHMENTS_ZXDUMP_H_

#include <fidl/fuchsia.debugger.internal/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/sys/cpp/service_directory.h>

#include <cstdint>
#include <map>
#include <memory>

#include "src/developer/forensics/feedback/attachments/provider.h"
#include "src/developer/forensics/feedback/attachments/types.h"

namespace forensics::feedback {

// Collects a bounded stack-only Starnix zxdump on demand via ZxdumpCollector.
// Connects per request so channel closure cancels active server work.
class StarnixDump : public AttachmentProvider {
 public:
  StarnixDump(async_dispatcher_t* dispatcher, std::shared_ptr<sys::ServiceDirectory> services);

  AttachmentKeys GetKeys() const override;

  ::fpromise::promise<AttachmentDataMap> Get(uint64_t ticket) override;

  void ForceCompletion(uint64_t ticket, Error error) override;

 private:
  struct ActiveRequest {
    ::fpromise::completer<AttachmentDataMap> completer;
    fidl::Client<fuchsia_debugger_internal::ZxdumpCollector> client;
  };

  void Complete(uint64_t ticket, AttachmentData data);

  async_dispatcher_t* dispatcher_;
  std::shared_ptr<sys::ServiceDirectory> services_;
  std::map<uint64_t, ActiveRequest> requests_;
};

}  // namespace forensics::feedback

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_ATTACHMENTS_ZXDUMP_H_
