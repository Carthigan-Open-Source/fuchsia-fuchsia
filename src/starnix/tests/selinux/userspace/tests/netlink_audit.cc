// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <cstring>
#include <string_view>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/audit.h>
#include <linux/netlink.h>

#include "src/starnix/tests/selinux/userspace/audit_utils.h"
#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "netlink_audit_policy"; }

namespace {

constexpr int NETLINK_BUF_SIZE = 4096;

TEST(NetlinkAuditTest, RegisterAuditDaemon) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(RegisterAsAuditDaemon(fd.get()), SyscallResultIsOk());
  EXPECT_THAT(UnregisterAuditDaemon(fd.get()), SyscallResultIsOk());
}

TEST(NetlinkAuditTest, GetStatusReportsPid) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd.is_valid());

  auto initial_status = GetAuditStatus(fd.get());
  ASSERT_THAT(initial_status, SyscallResultIsOk());
  EXPECT_EQ(initial_status.value().enabled, 1u);
  EXPECT_EQ(initial_status.value().pid, 0u);
  EXPECT_EQ(initial_status.value().rate_limit, 0u);

  {
    auto daemon = ScopedAuditDaemon::Register(fd.get());
    ASSERT_THAT(daemon, SyscallResultIsOk());

    auto registered_status = GetAuditStatus(fd.get());
    ASSERT_THAT(registered_status, SyscallResultIsOk());
    EXPECT_EQ(registered_status.value().enabled, 1u);
    EXPECT_EQ(registered_status.value().pid, static_cast<uint32_t>(getpid()));
  }

  auto unregistered_status = GetAuditStatus(fd.get());
  ASSERT_THAT(unregistered_status, SyscallResultIsOk());
  EXPECT_EQ(unregistered_status.value().enabled, 1u);
  EXPECT_EQ(unregistered_status.value().pid, 0u);
}

TEST(NetlinkAuditTest, DeregisterInexistentAuditDaemon) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(UnregisterAuditDaemon(fd.get()), SyscallResultIsOk());
}

TEST(NetlinkAuditTest, RegisterAuditDaemonWithOtherPid) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_THAT(RegisterAsAuditDaemon(fd.get(), getpid() + 1), SyscallResultIsErrno(EINVAL));
}

TEST(NetlinkAuditTest, RegisterAuditDaemonTwice) {
  fbl::unique_fd fd1 = OpenNetlinkAuditSocket();
  fbl::unique_fd fd2 = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd1.is_valid());
  ASSERT_TRUE(fd2.is_valid());

  auto daemon = ScopedAuditDaemon::Register(fd1.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());
  ASSERT_THAT(RegisterAsAuditDaemon(fd2.get()), SyscallResultIsErrno(EEXIST));
}

TEST(NetlinkAuditTest, MessageReceivedOnlyOnDaemonSocket) {
  fbl::unique_fd fd1 = OpenNetlinkAuditSocket();
  fbl::unique_fd fd2 = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd1.is_valid());
  ASSERT_TRUE(fd2.is_valid());

  // Send a message on fd1 before registering it as the daemon.
  const std::string message = "test_message_case_1";
  ASSERT_THAT(SendUserAuditMessage(fd1.get(), 101, message), SyscallResultIsOk());
  auto daemon = ScopedAuditDaemon::Register(fd1.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());

  char buf[NETLINK_BUF_SIZE]{};
  EXPECT_THAT(ReceiveNetlinkMessage(fd2.get(), buf, sizeof(buf), false),
              SyscallResultIsErrno(EAGAIN));

  // The message should be on fd1.
  auto received = daemon->ReceiveUserAvcMessage();
  ASSERT_THAT(received, SyscallResultIsOk());
  EXPECT_NE(received.value().find(message), std::string::npos);
}

TEST(NetlinkAuditTest, ForkedChildReadsParentsQueuedMessage) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  auto fork_helper = test_helper::ForkHelper();
  ASSERT_TRUE(fd.is_valid());

  const std::string message = "message_before_fork";
  ASSERT_THAT(SendUserAuditMessage(fd.get(), 201, message), SyscallResultIsOk());
  auto daemon = ScopedAuditDaemon::Register(fd.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());

  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    // Child process: try to read the message from the fd.
    auto received = daemon->ReceiveUserAvcMessage();
    ASSERT_THAT(received, SyscallResultIsOk());
    EXPECT_NE(received.value().find(message), std::string::npos);
  });
  ASSERT_GE(child_pid, 0) << "fork failed: " << strerror(errno);

  // Parent process: wait for child and check its exit code.
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST(NetlinkAuditTest, ChildDaemonReadsParentsMessageFromNewSocket) {
  fbl::unique_fd fd_parent_initial = OpenNetlinkAuditSocket();
  auto fork_helper = test_helper::ForkHelper();
  const std::string message = "message_from_parent_new_socket";
  ASSERT_TRUE(fd_parent_initial.is_valid());

  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    // Register as the audit daemon on the inherited socket.
    auto daemon = ScopedAuditDaemon::Register(fd_parent_initial.get());
    ASSERT_THAT(daemon, SyscallResultIsOk());
    // Child process: try to read the message from the fd.
    auto received = daemon->ReceiveUserAvcMessage();
    ASSERT_THAT(received, SyscallResultIsOk());
    EXPECT_NE(received.value().find(message), std::string::npos);
  });
  ASSERT_GE(child_pid, 0) << "fork failed: " << strerror(errno);

  // Close the original socket. The child now has the only reference.
  fd_parent_initial.reset();

  // Open a new socket and send the message.
  fbl::unique_fd fd_parent_new = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd_parent_new.is_valid());
  ASSERT_THAT(SendUserAuditMessage(fd_parent_new.get(), 301, message), SyscallResultIsOk());

  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST(NetlinkAuditTest, ForkedChildUnregistersParentOnOneSocket) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  auto fork_helper = test_helper::ForkHelper();
  ASSERT_TRUE(fd.is_valid());

  auto daemon = ScopedAuditDaemon::Register(fd.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());

  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    // Child process: try to unregister the parent's audit daemon.
    ASSERT_FALSE(UnregisterAuditDaemon(fd.get()).is_ok());
  });
  ASSERT_GE(child_pid, 0) << "fork failed: " << strerror(errno);

  // Parent process: wait for child and check its exit code.
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST(NetlinkAuditTest, SetInvalidFailureAction) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd.is_valid());

  auto initial_status = GetAuditStatus(fd.get());
  ASSERT_THAT(initial_status, SyscallResultIsOk());

  constexpr uint32_t kInvalidFailureAction = 99;
  audit_utils::audit_status status{};
  status.mask = AUDIT_STATUS_FAILURE | AUDIT_STATUS_RATE_LIMIT | AUDIT_STATUS_BACKLOG_LIMIT;
  status.failure = kInvalidFailureAction;
  status.rate_limit = 5;
  status.backlog_limit = 10;
  EXPECT_THAT(SetAuditStatus(fd.get(), status), SyscallResultIsErrno(EINVAL));

  auto after_status = GetAuditStatus(fd.get());
  ASSERT_THAT(after_status, SyscallResultIsOk());
  EXPECT_EQ(after_status.value().failure, initial_status.value().failure);
  EXPECT_EQ(after_status.value().rate_limit, initial_status.value().rate_limit);
  EXPECT_EQ(after_status.value().backlog_limit, initial_status.value().backlog_limit);
}

TEST(NetlinkAuditTest, SetRateLimit) {
  fbl::unique_fd daemon_fd = OpenNetlinkAuditSocket();
  fbl::unique_fd sender_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(daemon_fd.is_valid());
  ASSERT_TRUE(sender_fd.is_valid());

  auto daemon = ScopedAuditDaemon::Register(daemon_fd.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());

  // Reset the rate limit unconditionally so subsequent tests are not throttled.
  auto reset_rate_limit = fit::defer([&] {
    audit_utils::audit_status reset{};
    reset.mask = AUDIT_STATUS_RATE_LIMIT;
    reset.rate_limit = 0;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), reset), SyscallResultIsOk());
  });

  // Drain any queued messages before enabling rate limiting.
  char buf[NETLINK_BUF_SIZE]{};
  while (daemon->ReceiveMessage(buf, sizeof(buf), /*wait=*/false).is_ok()) {
  }

  audit_utils::audit_status set_rate{};
  set_rate.mask = AUDIT_STATUS_RATE_LIMIT;
  set_rate.rate_limit = 2;
  ASSERT_THAT(SetAuditStatus(sender_fd.get(), set_rate), SyscallResultIsOk());

  auto status_before = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(status_before, SyscallResultIsOk());
  EXPECT_EQ(status_before.value().rate_limit, 2u);

  constexpr int kBurstSize = 15;
  for (int i = 0; i < kBurstSize; ++i) {
    ASSERT_THAT(
        SendUserAuditMessage(sender_fd.get(), i + 1, "rate_limit_burst_" + std::to_string(i)),
        SyscallResultIsOk());
  }

  auto status_after = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(status_after, SyscallResultIsOk());
  EXPECT_GT(status_after.value().lost, status_before.value().lost);

  int received_user_avc = 0;
  while (true) {
    auto recv_res = daemon->ReceiveMessage(buf, sizeof(buf), /*wait=*/false);
    if (recv_res.is_error()) {
      EXPECT_THAT(recv_res, SyscallResultIsErrno(EAGAIN));
      break;
    }
    ASSERT_GE(recv_res.value(), static_cast<ssize_t>(sizeof(struct nlmsghdr)));
    struct nlmsghdr nlh{};
    memcpy(&nlh, buf, sizeof(nlh));
    if (nlh.nlmsg_type == AUDIT_USER_AVC) {
      ++received_user_avc;
    }
  }
  EXPECT_LT(received_user_avc, kBurstSize);

  reset_rate_limit.call();
  auto status_reset = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(status_reset, SyscallResultIsOk());
  EXPECT_EQ(status_reset.value().rate_limit, 0u);
}

TEST(NetlinkAuditTest, SocketCreateAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_netlink_audit_create_t:s0", [&] {
    fbl::unique_fd fd(socket(AF_NETLINK, SOCK_RAW, NETLINK_AUDIT));
    EXPECT_THAT(fd.get(), SyscallSucceeds()) << "Netlink socket open should succeed";
  }));
}

TEST(NetlinkAuditTest, SocketCreateDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_netlink_audit_restricted_t:s0", [&] {
    fbl::unique_fd fd(socket(AF_NETLINK, SOCK_RAW, NETLINK_AUDIT));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES)) << "Netlink socket open should fail";
  }));
}

std::string ReadNextAvcMessage(ScopedAuditDaemon& daemon) {
  alignas(struct nlmsghdr) char buf[NETLINK_BUF_SIZE]{};
  while (true) {
    auto recv_res = daemon.ReceiveMessage(buf, sizeof(buf));
    if (recv_res.is_error()) {
      ADD_FAILURE() << "ReceiveNetlinkMessage failed: " << strerror(recv_res.error_value());
      return "";
    }
    if (recv_res.value() < static_cast<int>(NLMSG_HDRLEN)) {
      ADD_FAILURE() << "Short netlink message: " << recv_res.value();
      return "";
    }
    auto* nlh = reinterpret_cast<struct nlmsghdr*>(buf);
    if (nlh->nlmsg_type == AUDIT_AVC) {
      std::string_view msg = ExtractAuditMessage(nlh, recv_res.value());
      if (msg.find("scontext=test_u:test_r:test_netlink_audit_restricted_t:s0") !=
          std::string_view::npos) {
        return std::string(msg);
      }
    }
  }
}

TEST(NetlinkAuditTest, AuditResponseNotifiesEpoll) {
  fbl::unique_fd audit_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(audit_fd.is_valid());

  fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);

  struct epoll_event ev{};
  ev.events = EPOLLIN;
  ev.data.fd = audit_fd.get();
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, audit_fd.get(), &ev), SyscallSucceeds());

  // Initially no response or audit message is readable.
  struct epoll_event ready{};
  ASSERT_THAT(epoll_wait(epfd.get(), &ready, /*maxevents=*/1, /*timeout=*/0),
              SyscallSucceedsWithValue(0));

  // Sending `AUDIT_GET` queues a reply on the socket, which must wake epoll waiters.
  struct nlmsghdr req{};
  req.nlmsg_len = NLMSG_LENGTH(0);
  req.nlmsg_flags = NLM_F_REQUEST;
  req.nlmsg_seq = 1;
  req.nlmsg_type = AUDIT_GET;
  ASSERT_THAT(SendNetlinkMessage(audit_fd.get(), &req, req.nlmsg_len), SyscallResultIsOk());

  constexpr int kEpollTimeoutMs = 1000;
  ASSERT_THAT(epoll_wait(epfd.get(), &ready, /*maxevents=*/1, /*timeout=*/kEpollTimeoutMs),
              SyscallSucceedsWithValue(1));
  EXPECT_NE(ready.events & EPOLLIN, 0u);

  char buf[NETLINK_BUF_SIZE]{};
  auto recv_res = ReceiveNetlinkMessage(audit_fd.get(), buf, sizeof(buf));
  ASSERT_THAT(recv_res, SyscallResultIsOk());
  ASSERT_GE(recv_res.value(), static_cast<ssize_t>(sizeof(struct nlmsghdr)));
  struct nlmsghdr nlh{};
  memcpy(&nlh, buf, sizeof(nlh));
  EXPECT_EQ(nlh.nlmsg_type, AUDIT_GET);
}

TEST(NetlinkAuditTest, AuditRequestWithoutAckDoesNotNotifyEpoll) {
  fbl::unique_fd audit_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(audit_fd.is_valid());

  fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);

  struct epoll_event ev{};
  ev.events = EPOLLIN;
  ev.data.fd = audit_fd.get();
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, audit_fd.get(), &ev), SyscallSucceeds());

  // Successful writes without `NLM_F_ACK` must not queue a reply or wake epoll.
  ASSERT_THAT(SendUserAuditMessage(audit_fd.get(), /*seq=*/1, "no_ack_msg", /*ack=*/false),
              SyscallResultIsOk());
  struct epoll_event ready{};
  ASSERT_THAT(epoll_wait(epfd.get(), &ready, /*maxevents=*/1, /*timeout=*/50),
              SyscallSucceedsWithValue(0));
  char buf[NETLINK_BUF_SIZE]{};
  EXPECT_THAT(ReceiveNetlinkMessage(audit_fd.get(), buf, sizeof(buf), /*wait=*/false),
              SyscallResultIsErrno(EAGAIN));

  // Errors still queue `NLMSG_ERROR` and wake epoll even when `NLM_F_ACK` is omitted.
  struct {
    struct nlmsghdr nlh;
    audit_utils::audit_status status;
  } bad_req{};
  bad_req.nlh.nlmsg_len = NLMSG_LENGTH(sizeof(bad_req.status));
  bad_req.nlh.nlmsg_flags = NLM_F_REQUEST;
  bad_req.nlh.nlmsg_seq = 2;
  bad_req.nlh.nlmsg_type = AUDIT_SET;
  bad_req.status.mask = AUDIT_STATUS_ENABLED;
  bad_req.status.enabled = 99;
  ASSERT_THAT(SendNetlinkMessage(audit_fd.get(), &bad_req, bad_req.nlh.nlmsg_len),
              SyscallResultIsOk());

  constexpr int kEpollTimeoutMs = 1000;
  ASSERT_THAT(epoll_wait(epfd.get(), &ready, /*maxevents=*/1, /*timeout=*/kEpollTimeoutMs),
              SyscallSucceedsWithValue(1));
  EXPECT_NE(ready.events & EPOLLIN, 0u);

  auto recv_res = ReceiveNetlinkMessage(audit_fd.get(), buf, sizeof(buf));
  ASSERT_THAT(recv_res, SyscallResultIsOk());
  ASSERT_GE(recv_res.value(), static_cast<ssize_t>(NLMSG_LENGTH(sizeof(struct nlmsgerr))));
  struct nlmsghdr nlh{};
  memcpy(&nlh, buf, sizeof(nlh));
  EXPECT_EQ(nlh.nlmsg_type, NLMSG_ERROR);
  struct nlmsgerr err{};
  memcpy(&err, buf + NLMSG_HDRLEN, sizeof(err));
  EXPECT_EQ(err.error, -EINVAL);
}

TEST(NetlinkAuditTest, AuditUnderHeldKernelLocks) {
  fbl::unique_fd audit_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(audit_fd.is_valid());
  auto daemon = ScopedAuditDaemon::Register(audit_fd.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());
  auto enforce = ScopedEnforcement::SetEnforcing();

  // Drain any queued messages so `epoll_ctl` registers an active wait entry on `audit_fd`.
  char buf[NETLINK_BUF_SIZE]{};
  while (daemon->ReceiveMessage(buf, sizeof(buf), /*wait=*/false).is_ok()) {
  }

  fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);
  struct epoll_event ev{};
  ev.events = EPOLLIN;
  ev.data.fd = audit_fd.get();
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, audit_fd.get(), &ev), SyscallSucceeds());

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_netlink_audit_restricted_t:s0", [&] {
    // Triggers an SELinux AVC audit while holding memory-manager locks.
    const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    void* addr = mmap(/*addr=*/nullptr, page_size, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, /*fd=*/-1, /*offset=*/0);
    ASSERT_NE(addr, MAP_FAILED) << strerror(errno);
    auto unmap = fit::defer([&] { munmap(addr, page_size); });
    EXPECT_THAT(mprotect(addr, page_size, PROT_READ | PROT_EXEC), SyscallFailsWithErrno(EACCES));

    // Triggers an SELinux AVC audit while holding thread-group rlimit locks.
    struct rlimit lim{};
    ASSERT_THAT(getrlimit(RLIMIT_NOFILE, &lim), SyscallSucceeds());
    ASSERT_GT(lim.rlim_max, 0u);
    struct rlimit reduced{};
    reduced.rlim_max = lim.rlim_max - 1;
    reduced.rlim_cur = std::min(lim.rlim_cur, reduced.rlim_max);
    EXPECT_THAT(setrlimit(RLIMIT_NOFILE, &reduced), SyscallFailsWithErrno(EACCES));
  }));

  constexpr int kEpollTimeoutMs = 5000;
  struct epoll_event ready{};
  ASSERT_THAT(epoll_wait(epfd.get(), &ready, /*maxevents=*/1, /*timeout=*/kEpollTimeoutMs),
              SyscallSucceedsWithValue(1));
  EXPECT_NE(ready.events & EPOLLIN, 0u);

  bool saw_execmem = false;
  bool saw_setrlimit = false;
  while (!saw_execmem || !saw_setrlimit) {
    std::string avc = ReadNextAvcMessage(*daemon);
    ASSERT_FALSE(avc.empty());
    if (avc.find("{ execmem }") != std::string::npos) {
      saw_execmem = true;
    }
    if (avc.find("{ setrlimit }") != std::string::npos) {
      saw_setrlimit = true;
    }
  }
}

TEST(NetlinkAuditTest, SetAuditEnabled) {
  fbl::unique_fd daemon_fd = OpenNetlinkAuditSocket();
  fbl::unique_fd sender_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(daemon_fd.is_valid());
  ASSERT_TRUE(sender_fd.is_valid());

  auto daemon = ScopedAuditDaemon::Register(daemon_fd.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());

  // Restore `enabled = 1` unconditionally so subsequent tests are unaffected.
  auto restore_enabled = fit::defer([&] {
    audit_utils::audit_status restore{};
    restore.mask = AUDIT_STATUS_ENABLED;
    restore.enabled = 1;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), restore), SyscallResultIsOk());
  });

  auto initial = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(initial, SyscallResultIsOk());
  ASSERT_EQ(initial.value().enabled, 1u);

  // Invalid values (> 2) are rejected without mutating `enabled`.
  audit_utils::audit_status invalid{};
  invalid.mask = AUDIT_STATUS_ENABLED;
  invalid.enabled = 3;
  EXPECT_THAT(SetAuditStatus(sender_fd.get(), invalid), SyscallResultIsErrno(EINVAL));
  auto after_invalid = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(after_invalid, SyscallResultIsOk());
  EXPECT_EQ(after_invalid.value().enabled, 1u);

  // Drain prior records before testing `AUDIT_CONFIG_CHANGE` emission and message suppression.
  while (daemon->ReceiveRecord(/*wait=*/false).is_ok()) {
  }

  // Disable auditing and verify non-AVC user messages across all user ranges are suppressed while
  // `AUDIT_CONFIG_CHANGE`, kernel `AUDIT_AVC`, and `AUDIT_USER_AVC` records continue to be
  // delivered.
  audit_utils::audit_status disable{};
  disable.mask = AUDIT_STATUS_ENABLED;
  disable.enabled = 0;
  ASSERT_THAT(SetAuditStatus(sender_fd.get(), disable), SyscallResultIsOk());

  auto disabled_status = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(disabled_status, SyscallResultIsOk());
  ASSERT_EQ(disabled_status.value().enabled, 0u);

  {
    auto enforce = ScopedEnforcement::SetEnforcing();
    ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_netlink_audit_restricted_t:s0", [&] {
      EXPECT_THAT(socket(AF_NETLINK, SOCK_RAW, NETLINK_AUDIT), SyscallFailsWithErrno(EACCES));
    }));
  }

  ASSERT_THAT(
      SendUserAuditMessage(sender_fd.get(), /*seq=*/1, "suppressed_user", /*ack=*/true, AUDIT_USER),
      SyscallResultIsOk());
  ASSERT_THAT(SendUserAuditMessage(sender_fd.get(), /*seq=*/2, "suppressed_first", /*ack=*/true,
                                   AUDIT_FIRST_USER_MSG),
              SyscallResultIsOk());
  ASSERT_THAT(SendUserAuditMessage(sender_fd.get(), /*seq=*/3, "suppressed_second", /*ack=*/true,
                                   AUDIT_FIRST_USER_MSG2),
              SyscallResultIsOk());
  ASSERT_THAT(SendUserAuditMessage(sender_fd.get(), /*seq=*/4, "delivered_avc", /*ack=*/true,
                                   AUDIT_USER_AVC),
              SyscallResultIsOk());

  bool saw_disable_config_change = false;
  bool saw_kernel_avc = false;
  bool saw_suppressed = false;
  bool saw_delivered_avc = false;
  while (!saw_delivered_avc) {
    auto record = daemon->ReceiveRecord();
    ASSERT_THAT(record, SyscallResultIsOk());
    if (record->type == AUDIT_CONFIG_CHANGE && record->payload.contains("audit_enabled=0 old=1") &&
        record->payload.contains("res=1")) {
      saw_disable_config_change = true;
    }
    if (record->type == AUDIT_AVC &&
        record->payload.contains("scontext=test_u:test_r:test_netlink_audit_restricted_t:s0") &&
        record->payload.contains("tclass=netlink_audit_socket")) {
      saw_kernel_avc = true;
    }
    if ((record->type == AUDIT_USER && record->payload.contains("suppressed_user")) ||
        (record->type == AUDIT_FIRST_USER_MSG && record->payload.contains("suppressed_first")) ||
        (record->type == AUDIT_FIRST_USER_MSG2 && record->payload.contains("suppressed_second"))) {
      saw_suppressed = true;
    }
    if (record->type == AUDIT_USER_AVC && record->payload.contains("delivered_avc")) {
      saw_delivered_avc = true;
    }
  }
  EXPECT_TRUE(saw_disable_config_change);
  EXPECT_TRUE(saw_kernel_avc);
  EXPECT_FALSE(saw_suppressed);

  // Re-enable auditing and verify `AUDIT_USER` is delivered again (transitioning out of
  // `enabled == 0` does not emit an `AUDIT_CONFIG_CHANGE` record).
  restore_enabled.call();
  auto reenabled_status = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(reenabled_status, SyscallResultIsOk());
  ASSERT_EQ(reenabled_status.value().enabled, 1u);

  ASSERT_THAT(
      SendUserAuditMessage(sender_fd.get(), /*seq=*/5, "resumed_user", /*ack=*/true, AUDIT_USER),
      SyscallResultIsOk());
  ASSERT_THAT(SendUserAuditMessage(sender_fd.get(), /*seq=*/6, "resumed_sentinel", /*ack=*/true,
                                   AUDIT_USER_AVC),
              SyscallResultIsOk());
  bool saw_enable_config_change = false;
  bool saw_resumed = false;
  bool saw_sentinel = false;
  while (!saw_sentinel) {
    auto record = daemon->ReceiveRecord();
    ASSERT_THAT(record, SyscallResultIsOk());
    if (record->type == AUDIT_CONFIG_CHANGE && record->payload.contains("audit_enabled=1 old=0")) {
      saw_enable_config_change = true;
    }
    if (record->type == AUDIT_USER && record->payload.contains("resumed_user")) {
      saw_resumed = true;
    }
    if (record->type == AUDIT_USER_AVC && record->payload.contains("resumed_sentinel")) {
      saw_sentinel = true;
    }
  }
  EXPECT_FALSE(saw_enable_config_change);
  EXPECT_TRUE(saw_resumed);
}

TEST(NetlinkAuditTest, AvcHexEscapesComm) {
  struct EscapeCase {
    const char* comm;
    const char* expected_comm_field;
  };

  constexpr EscapeCase kCases[] = {
      {
          .comm = "normal_name-1.0",
          .expected_comm_field = " comm=\"normal_name-1.0\" ",
      },
      {
          .comm = "has space",
          .expected_comm_field = " comm=686173207370616365 ",
      },
      {
          .comm = "has\"quote",
          .expected_comm_field = " comm=6861732271756F7465 ",
      },
      {
          .comm = "has\nnewline",
          .expected_comm_field = " comm=6861730A6E65776C696E65 ",
      },
      {
          .comm = "has\x01"
                  "ctrl",
          .expected_comm_field = " comm=686173016374726C ",
      },
      {
          .comm = "has\x7f"
                  "del",
          .expected_comm_field = " comm=6861737F64656C ",
      },
  };

  fbl::unique_fd audit_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(audit_fd.is_valid());
  auto daemon = ScopedAuditDaemon::Register(audit_fd.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();

  for (const auto& test_case : kCases) {
    ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_netlink_audit_restricted_t:s0", [&] {
      ASSERT_THAT(prctl(PR_SET_NAME, test_case.comm, 0, 0, 0), SyscallSucceeds());
      EXPECT_THAT(socket(AF_NETLINK, SOCK_RAW, NETLINK_AUDIT), SyscallFailsWithErrno(EACCES));
    }));

    std::string avc = ReadNextAvcMessage(*daemon);
    EXPECT_NE(avc.find(test_case.expected_comm_field), std::string::npos)
        << "Expected '" << test_case.expected_comm_field << "' in AVC log: " << avc;
  }
}

struct SendTestParam {
  std::string_view label;
  bool should_wait_ack;
  int expected_errno;
};

class NetlinkAuditSendTest : public ::testing::TestWithParam<SendTestParam> {};

const char kCreateOnlyLabel[] = "test_u:test_r:test_netlink_audit_create_t:s0";
const char kReadLabel[] = "test_u:test_r:test_netlink_audit_read_t:s0";
const char kWriteLabel[] = "test_u:test_r:test_netlink_audit_write_t:s0";
const char kWriteRelayLabel[] = "test_u:test_r:test_netlink_audit_write_relay_t:s0";
const char kAllowWithWriteCapLabel[] = "test_u:test_r:test_netlink_audit_allow_with_write_cap_t:s0";
const char kAllowWithoutWriteCapLabel[] =
    "test_u:test_r:test_netlink_audit_allow_without_write_cap_t:s0";

TEST_P(NetlinkAuditSendTest, Send) {
  auto send_test = GetParam();
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(send_test.label, [&] {
    fbl::unique_fd fd = OpenNetlinkAuditSocket();
    ASSERT_TRUE(fd.is_valid());

    auto result = SendUserAuditMessage(
        fd.get(), 1, std::string(send_test.label) + ": GENERIC_MESSAGE", send_test.should_wait_ack);
    if (send_test.expected_errno == 0) {
      ASSERT_THAT(result, SyscallResultIsOk()) << "Netlink send should succeed";
    } else {
      ASSERT_THAT(result, SyscallResultIsErrno(send_test.expected_errno));
    }
  }));
}

INSTANTIATE_TEST_SUITE_P(NetlinkAuditWriteTestSuite, NetlinkAuditSendTest,
                         ::testing::Values(SendTestParam{kCreateOnlyLabel, false, EACCES},
                                           SendTestParam{kReadLabel, false, EACCES},
                                           SendTestParam{kWriteLabel, false, EACCES},
                                           SendTestParam{kWriteRelayLabel, false, 0},
                                           SendTestParam{kAllowWithoutWriteCapLabel, true, EPERM},
                                           SendTestParam{kAllowWithWriteCapLabel, true, 0}));

}  // namespace
