// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_FORENSICS_FEEDBACK_ATTACHMENTS_ATTACHMENT_MANAGER_H_
#define SRC_DEVELOPER_FORENSICS_FEEDBACK_ATTACHMENTS_ATTACHMENT_MANAGER_H_

#include <lib/async/dispatcher.h>
#include <lib/fpromise/promise.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <set>
#include <string>
#include <vector>

#include "src/developer/forensics/feedback/attachments/provider.h"
#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/lib/timekeeper/clock.h"

namespace forensics::feedback {

// Responsible for the storage and collection of attachments.
class AttachmentManager {
 public:
  // |allowlist| entries may be exact attachment keys or patterns containing '*' (matches zero or
  // more characters); all other characters (including '.' and '?') are matched literally. Exact
  // entries must match exactly one provider, while patterns may match zero or more provider keys.
  //
  // |GetAttachments| invokes |providers| in the order given.
  explicit AttachmentManager(async_dispatcher_t* dispatcher, timekeeper::Clock* clock,
                             const std::set<std::string>& allowlist,
                             const std::vector<AttachmentProvider*>& providers = {},
                             const std::vector<AttachmentProvider*>& opt_in_providers = {});

  // Returns the concrete attachment keys matched by |allowlist|.
  const AttachmentKeys& Allowlist() const { return allowlist_; }

  ::fpromise::promise<Attachments> GetAttachments(zx::duration timeout,
                                                  const AttachmentKeys& opt_in_keys = {});

 private:
  struct ActiveProvider {
    AttachmentKeys keys;
    AttachmentProvider* provider;
  };

  async_dispatcher_t* dispatcher_;
  timekeeper::Clock* clock_;

  AttachmentKeys allowlist_;
  std::vector<ActiveProvider> providers_;
  std::vector<ActiveProvider> opt_in_providers_;
  uint64_t next_ticket_{0};
  fxl::WeakPtrFactory<AttachmentManager> weak_factory_{this};
};

}  // namespace forensics::feedback

#endif  // SRC_DEVELOPER_FORENSICS_FEEDBACK_ATTACHMENTS_ATTACHMENT_MANAGER_H_
