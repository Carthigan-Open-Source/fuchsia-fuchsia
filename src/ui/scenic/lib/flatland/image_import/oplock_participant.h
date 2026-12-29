// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_OPLOCK_PARTICIPANT_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_OPLOCK_PARTICIPANT_H_

#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/zx/eventpair.h>

#include "src/ui/scenic/lib/allocation/id.h"

namespace flatland {

// Main-thread-only owner of a single sysmem constraints-oplock revocation eventpair.
//
// Each `OptIn()` call duplicates `peer_template_` and passes it to
// `fuchsia.sysmem2.Node/OptInToConstraintsOplock` with zero per-registration channels, heap
// allocations, or main-thread `PEER_CLOSED` wakeups. Calling `Reset()` (or destroying this object)
// closes `revocation_token_`, signaling `ZX_EVENTPAIR_PEER_CLOSED` to sysmem on every peer handed
// out through this instance.
class OplockParticipant final {
 public:
  OplockParticipant() = default;
  ~OplockParticipant() = default;
  OplockParticipant(const OplockParticipant&) = delete;
  OplockParticipant& operator=(const OplockParticipant&) = delete;
  OplockParticipant(OplockParticipant&&) = delete;
  OplockParticipant& operator=(OplockParticipant&&) = delete;

  void OptIn(fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
             allocation::GlobalBufferCollectionId collection_id);
  void OptIn(fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionTokenGroup> group,
             allocation::GlobalBufferCollectionId collection_id);

  // Closes the revocation token and peer template, revoking all opted-in oplocks.
  void Reset() {
    revocation_token_.reset();
    peer_template_.reset();
  }

  bool is_active() const { return revocation_token_.is_valid(); }

 private:
  template <typename Protocol>
  void OptInImpl(fidl::UnownedClientEnd<Protocol> node,
                 allocation::GlobalBufferCollectionId collection_id);
  zx::eventpair DuplicatePeer();

  zx::eventpair revocation_token_;
  zx::eventpair peer_template_;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_OPLOCK_PARTICIPANT_H_
