// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr char kInitialDomainContext[] = "test_u:test_r:test_invalidated_sid_initial_domain_t:s0";
constexpr char kUnlabeledContext[] = "unlabeled_u:unlabeled_r:unlabeled_t:s0";

enum class HandshakeMessage : uint8_t {
  kConnected = 1,
  kReloaded = 2,
  kVerified = 3,
};

}  // namespace

constexpr char kAbstractSocketName[] = "\0invalidated_sid_test_socket";
constexpr socklen_t kAbstractSocketAddressLength =
    offsetof(struct sockaddr_un, sun_path) + sizeof(kAbstractSocketName) - 1;

// The abstract UNIX domain stream socket serves a dual purpose in this test:
// 1. It acts as the IPC coordination channel to sequence events between the
//    parent and child processes (connection, policy reload, and verification).
// 2. The connected endpoint (`accepted_socket_`) is retained across the policy
//    reload so that `SO_PEERSEC` queries on it can be verified before and after.
class InvalidatedSidTestSuite : public ::testing::Test {
 public:
  static void SetUpTestSuite() {
    sockaddr_un addr{.sun_family = AF_UNIX};
    memcpy(addr.sun_path, kAbstractSocketName, sizeof(kAbstractSocketName));

    // 1. Create listening abstract UNIX domain stream socket.
    fbl::unique_fd listen_fd(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_THAT(listen_fd.get(), SyscallSucceeds());

    ASSERT_THAT(bind(listen_fd.get(), reinterpret_cast<const sockaddr*>(&addr),
                     kAbstractSocketAddressLength),
                SyscallSucceeds());
    ASSERT_THAT(listen(listen_fd.get(), 1), SyscallSucceeds());

    // 2. Fork child process under the initial domain.
    fork_helper_.OnlyWaitForForkedChildren();
    child_pid_ = RunInForkedProcessWithLabel(fork_helper_, kInitialDomainContext, [addr]() {
      // Step A: Create socket and connect to parent.
      fbl::unique_fd client_socket(socket(AF_UNIX, SOCK_STREAM, 0));
      EXPECT_THAT(client_socket.get(), SyscallSucceeds());

      EXPECT_THAT(connect(client_socket.get(), reinterpret_cast<const sockaddr*>(&addr),
                          kAbstractSocketAddressLength),
                  SyscallSucceeds());

      // Step B: Signal parent that connection is established.
      HandshakeMessage msg = HandshakeMessage::kConnected;
      EXPECT_THAT(write(client_socket.get(), &msg, sizeof(msg)),
                  SyscallSucceedsWithValue(sizeof(msg)));

      // Step C: Wait for parent to reload policy.
      EXPECT_THAT(read(client_socket.get(), &msg, sizeof(msg)),
                  SyscallSucceedsWithValue(sizeof(msg)));
      EXPECT_EQ(msg, HandshakeMessage::kReloaded);

      // Step D: Verify our own task context fell back to unlabeled.
      EXPECT_THAT(ReadTaskAttr("current"), SyscallResultIsOk(kUnlabeledContext));

      // Step E: Signal parent that verification succeeded.
      msg = HandshakeMessage::kVerified;
      EXPECT_THAT(write(client_socket.get(), &msg, sizeof(msg)),
                  SyscallSucceedsWithValue(sizeof(msg)));

      // Step F: Wait for parent to close the socket without issuing any SELinux-checked syscalls
      // after Step E that could race past SENTINEL_START into the first test.
      struct pollfd pfd = {.fd = client_socket.get(), .events = 0, .revents = 0};
      EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, -1)), SyscallSucceedsWithValue(1));
      EXPECT_EQ(pfd.revents, POLLHUP);
    });

    // 3. Accept connection from child and verify initial peer security context.
    accepted_socket_.reset(accept(listen_fd.get(), nullptr, nullptr));
    ASSERT_THAT(accepted_socket_.get(), SyscallSucceeds());

    HandshakeMessage msg;
    ASSERT_THAT(read(accepted_socket_.get(), &msg, sizeof(msg)),
                SyscallSucceedsWithValue(sizeof(msg)));
    ASSERT_EQ(msg, HandshakeMessage::kConnected);
    EXPECT_THAT(GetPeerSec(accepted_socket_.get()), SyscallResultIsOk(kInitialDomainContext));
    EXPECT_THAT(ReadTaskAttr(child_pid_, "current"), SyscallResultIsOk(kInitialDomainContext));

    // 4. Reload policy (which omits test_invalidated_sid_initial_domain_t).
    ASSERT_NO_FATAL_FAILURE(LoadPolicy("invalidated_sid_reloaded_policy"));

    // 5. Signal child that policy has been reloaded and wait for child verification.
    msg = HandshakeMessage::kReloaded;
    ASSERT_THAT(write(accepted_socket_.get(), &msg, sizeof(msg)),
                SyscallSucceedsWithValue(sizeof(msg)));

    ASSERT_THAT(read(accepted_socket_.get(), &msg, sizeof(msg)),
                SyscallSucceedsWithValue(sizeof(msg)));
    ASSERT_EQ(msg, HandshakeMessage::kVerified);
  }

  static void TearDownTestSuite() {
    accepted_socket_.reset();
    EXPECT_TRUE(fork_helper_.WaitForChildren());

    LoadPolicy("invalidated_sid_initial_policy");
  }

 protected:
  static pid_t child_pid() { return child_pid_; }
  static int accepted_socket() { return accepted_socket_.get(); }

 private:
  static test_helper::ForkHelper fork_helper_;
  static pid_t child_pid_;
  static fbl::unique_fd accepted_socket_;
};

test_helper::ForkHelper InvalidatedSidTestSuite::fork_helper_;
pid_t InvalidatedSidTestSuite::child_pid_ = 0;
fbl::unique_fd InvalidatedSidTestSuite::accepted_socket_;

extern std::string GetTestPolicyName() { return "invalidated_sid_initial_policy"; }

TEST_F(InvalidatedSidTestSuite, TaskContextFallsBackToUnlabeled) {
  EXPECT_THAT(ReadTaskAttr(child_pid(), "current"), SyscallResultIsOk(kUnlabeledContext));
}

TEST_F(InvalidatedSidTestSuite, SocketPeerContextFallsBackToUnlabeled) {
  EXPECT_THAT(GetPeerSec(accepted_socket()), SyscallResultIsOk(kUnlabeledContext));
}
