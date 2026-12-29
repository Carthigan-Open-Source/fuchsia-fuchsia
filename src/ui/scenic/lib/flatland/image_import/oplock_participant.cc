// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/image_import/oplock_participant.h"

#include <lib/trace/event.h>
#include <zircon/errors.h>
#include <zircon/rights.h>

#include <utility>

namespace flatland {

zx::eventpair OplockParticipant::DuplicatePeer() {
  if (!peer_template_.is_valid()) {
    if (zx::eventpair::create(0, &revocation_token_, &peer_template_) != ZX_OK) {
      revocation_token_.reset();
      peer_template_.reset();
      return {};
    }
  }
  zx::eventpair dup;
  if (peer_template_.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup) != ZX_OK) {
    return {};
  }
  return dup;
}

template <typename Protocol>
void OplockParticipant::OptInImpl(fidl::UnownedClientEnd<Protocol> node,
                                  allocation::GlobalBufferCollectionId collection_id) {
  if (!node.is_valid()) {
    return;
  }
  zx::eventpair peer = DuplicatePeer();
  if (!peer.is_valid()) {
    return;
  }
  TRACE_DURATION("gfx", "fuchsia.sysmem2.Node::OptInToConstraintsOplock", "collection_id",
                 collection_id);
  fidl::Arena<128> arena;
  (void)fidl::WireCall(node)->OptInToConstraintsOplock(
      fuchsia_sysmem2::wire::NodeOptInToConstraintsOplockRequest::Builder(arena)
          .server_end(std::move(peer))
          .Build());
}

void OplockParticipant::OptIn(fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                              allocation::GlobalBufferCollectionId collection_id) {
  OptInImpl(token, collection_id);
}

void OplockParticipant::OptIn(
    fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionTokenGroup> group,
    allocation::GlobalBufferCollectionId collection_id) {
  OptInImpl(group, collection_id);
}

}  // namespace flatland
