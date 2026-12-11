// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_INTERACTIVE_GUEST_INTERACTIVE_GUEST_IMPL_H_
#define SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_INTERACTIVE_GUEST_INTERACTIVE_GUEST_IMPL_H_

#include <fidl/fuchsia.virtualization.guest.interaction/cpp/fidl.h>
#include <fidl/fuchsia.virtualization/cpp/fidl.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>

#include <optional>

#include <fbl/unique_fd.h>

#include "src/virtualization/lib/guest_interaction/interactive_guest/running_guest.h"

namespace interactive_guest {

// Total time to wait for the guest interaction daemon to connect over vsock.
constexpr zx::duration kInteractionBringupDeadline = zx::sec(90);

// Waits for the guest interaction daemon to dial `acceptor_server` and wraps the accepted host end
// of the resulting Zircon stream socket in a file descriptor.
zx::result<fbl::unique_fd> WaitForGuestVsock(
    const char* guest_name,
    fidl::ServerEnd<fuchsia_virtualization::HostVsockAcceptor> acceptor_server,
    zx::duration timeout = kInteractionBringupDeadline);

class InteractiveGuestImpl
    : public fidl::Server<fuchsia_virtualization_guest_interaction::InteractiveGuest> {
 public:
  InteractiveGuestImpl() = default;
  ~InteractiveGuestImpl();

  // Implements `fuchsia_virtualization_guest_interaction::InteractiveGuest`.
  void Start(StartRequest& request, StartCompleter::Sync& completer) override;
  // Implements `fuchsia_virtualization_guest_interaction::InteractiveGuest`.
  void Shutdown(ShutdownCompleter::Sync& completer) override;
  // Implements `fuchsia_virtualization::Interaction`.
  void PutFile(PutFileRequest& request, PutFileCompleter::Sync& completer) override;
  // Implements `fuchsia_virtualization::Interaction`.
  void GetFile(GetFileRequest& request, GetFileCompleter::Sync& completer) override;
  // Implements `fuchsia_virtualization::Interaction`.
  void ExecuteCommand(ExecuteCommandRequest& request,
                      ExecuteCommandCompleter::Sync& completer) override;

  // Idempotently shuts down any running guest and resets the guest manager connection so that
  // subsequent `Start` requests can be served.
  void DoShutdown();

 private:
  fidl::SyncClient<fuchsia_virtualization::GuestManager> guest_manager_sync_;
  std::optional<RunningGuest> running_guest_;
};

}  // namespace interactive_guest

#endif  // SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_INTERACTIVE_GUEST_INTERACTIVE_GUEST_IMPL_H_
