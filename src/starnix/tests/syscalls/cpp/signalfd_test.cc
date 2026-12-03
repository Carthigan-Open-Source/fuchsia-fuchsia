// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <poll.h>
#include <signal.h>
#include <sys/signalfd.h>
#include <unistd.h>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

TEST(Signalfd, SignalDoesNotTriggerSpuriousWakeup) {
  // Block SIGCHLD, SIGTERM, and SIGINT to ensure they are caught by the signalfd.
  test_helper::SignalMaskHelper sigmask_helper;
  sigmask_helper.blockSignal(SIGCHLD);
  sigmask_helper.blockSignal(SIGTERM);
  sigmask_helper.blockSignal(SIGINT);

  // Create a signalfd for termination signals (SIGTERM, SIGINT).
  sigset_t term_mask;
  sigemptyset(&term_mask);
  sigaddset(&term_mask, SIGTERM);
  sigaddset(&term_mask, SIGINT);
  fbl::unique_fd sfd_term(signalfd(-1, &term_mask, 0));
  ASSERT_THAT(sfd_term.get(), SyscallSucceeds());

  // Create a signalfd for the child signal (SIGCHLD).
  sigset_t chld_mask;
  sigemptyset(&chld_mask);
  sigaddset(&chld_mask, SIGCHLD);
  fbl::unique_fd sfd_chld(signalfd(-1, &chld_mask, 0));
  ASSERT_THAT(sfd_chld.get(), SyscallSucceeds());

  // Create a simple child process that exits immediately and therefore generates a SIGCHLD.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {});

  // Parent process can poll both fds for events using an arbitrary timeout.
  struct pollfd fds[2] = {
      {.fd = sfd_term.get(), .events = POLLIN, .revents = 0},
      {.fd = sfd_chld.get(), .events = POLLIN, .revents = 0},
  };
  ASSERT_THAT(poll(fds, 2, 1000), SyscallSucceedsWithValue(1));

  // The SIGTERM/SIGINT signalfd should have no `revents`.
  EXPECT_EQ(fds[0].revents, 0);
  // The SIGCHLD should have `revents` for POLLIN as the signal was received.
  EXPECT_EQ(fds[1].revents, POLLIN);

  // Read from the signalfd to confirm it was SIGCHLD.
  struct signalfd_siginfo ssi = {};
  ASSERT_THAT(read(sfd_chld.get(), &ssi, sizeof(ssi)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(ssi))));
  EXPECT_EQ(ssi.ssi_signo, static_cast<uint32_t>(SIGCHLD));

  EXPECT_TRUE(helper.WaitForChildren());
}

}  // namespace
