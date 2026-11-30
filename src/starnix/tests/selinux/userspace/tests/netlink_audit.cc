// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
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
#include <deque>
#include <fstream>
#include <string_view>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/audit.h>
#include <linux/netlink.h>

#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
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
  ASSERT_TRUE(RegisterAsAuditDaemon(fd.get()).is_ok());
  EXPECT_TRUE(UnregisterAuditDaemon(fd.get()).is_ok());
}

TEST(NetlinkAuditTest, GetStatusReportsPid) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd.is_valid());

  auto initial_status = GetAuditStatus(fd.get());
  ASSERT_TRUE(initial_status.is_ok()) << strerror(initial_status.error_value());
  EXPECT_EQ(initial_status.value().enabled, 1u);
  EXPECT_EQ(initial_status.value().pid, 0u);
  EXPECT_EQ(initial_status.value().rate_limit, 0u);

  ASSERT_TRUE(RegisterAsAuditDaemon(fd.get()).is_ok());

  auto registered_status = GetAuditStatus(fd.get());
  ASSERT_TRUE(registered_status.is_ok()) << strerror(registered_status.error_value());
  EXPECT_EQ(registered_status.value().enabled, 1u);
  EXPECT_EQ(registered_status.value().pid, static_cast<uint32_t>(getpid()));

  EXPECT_TRUE(UnregisterAuditDaemon(fd.get()).is_ok());

  auto unregistered_status = GetAuditStatus(fd.get());
  ASSERT_TRUE(unregistered_status.is_ok()) << strerror(unregistered_status.error_value());
  EXPECT_EQ(unregistered_status.value().enabled, 1u);
  EXPECT_EQ(unregistered_status.value().pid, 0u);
}

TEST(NetlinkAuditTest, DeregisterInexistentAuditDaemon) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd.is_valid());
  ASSERT_TRUE(UnregisterAuditDaemon(fd.get()).is_ok());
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

  ASSERT_TRUE(RegisterAsAuditDaemon(fd1.get()).is_ok());
  ASSERT_THAT(RegisterAsAuditDaemon(fd2.get()), SyscallResultIsErrno(EEXIST));

  EXPECT_TRUE(UnregisterAuditDaemon(fd1.get()).is_ok());
}

TEST(NetlinkAuditTest, MessageReceivedOnlyOnDaemonSocket) {
  fbl::unique_fd fd1 = OpenNetlinkAuditSocket();
  fbl::unique_fd fd2 = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd1.is_valid());
  ASSERT_TRUE(fd2.is_valid());

  // Send a message on fd1 before registering it as the daemon.
  const std::string message = "test_message_case_1";
  ASSERT_TRUE(SendUserAuditMessage(fd1.get(), 101, message).is_ok());
  std::deque<std::vector<char>> buffered_messages;
  ASSERT_TRUE(RegisterAsAuditDaemon(fd1.get(), getpid(), &buffered_messages).is_ok());

  char buf[NETLINK_BUF_SIZE]{};
  EXPECT_THAT(ReceiveNetlinkMessage(fd2.get(), buf, sizeof(buf), false),
              SyscallResultIsErrno(EAGAIN));

  // The message should be on fd1.
  struct nlmsghdr* nlh;
  do {
    auto recv_res = ReceiveNetlinkMessage(fd1.get(), buffered_messages, buf, sizeof(buf));
    ASSERT_TRUE(recv_res.is_ok());
    ASSERT_GE(recv_res.value(), NLMSG_HDRLEN);
    nlh = reinterpret_cast<struct nlmsghdr*>(buf);
  } while (nlh->nlmsg_type != AUDIT_USER_AVC);
  char* data = static_cast<char*>(NLMSG_DATA(nlh));
  EXPECT_NE(strstr(data, message.c_str()), nullptr);

  EXPECT_TRUE(UnregisterAuditDaemon(fd1.get()).is_ok());
}

TEST(NetlinkAuditTest, ForkedChildReadsParentsQueuedMessage) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  auto fork_helper = test_helper::ForkHelper();
  ASSERT_TRUE(fd.is_valid());

  const std::string message = "message_before_fork";
  ASSERT_TRUE(SendUserAuditMessage(fd.get(), 201, message).is_ok());
  std::deque<std::vector<char>> buffered_messages;
  ASSERT_TRUE(RegisterAsAuditDaemon(fd.get(), getpid(), &buffered_messages).is_ok());

  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    // Child process: try to read the message from the fd.
    char buf[NETLINK_BUF_SIZE]{};
    struct nlmsghdr* nlh;
    do {
      auto recv_res = ReceiveNetlinkMessage(fd.get(), buffered_messages, buf, sizeof(buf));
      ASSERT_TRUE(recv_res.is_ok());
      ASSERT_GE(recv_res.value(), NLMSG_HDRLEN);
      nlh = reinterpret_cast<struct nlmsghdr*>(buf);
    } while (nlh->nlmsg_type != AUDIT_USER_AVC);

    char* data = static_cast<char*>(NLMSG_DATA(nlh));
    EXPECT_NE(strstr(data, message.c_str()), nullptr);
  });
  ASSERT_GE(child_pid, 0) << "fork failed: " << strerror(errno);

  // Parent process: wait for child and check its exit code.
  ASSERT_TRUE(fork_helper.WaitForChildren());
  EXPECT_TRUE(UnregisterAuditDaemon(fd.get()).is_ok());
}

TEST(NetlinkAuditTest, ChildDaemonReadsParentsMessageFromNewSocket) {
  fbl::unique_fd fd_parent_initial = OpenNetlinkAuditSocket();
  auto fork_helper = test_helper::ForkHelper();
  const std::string message = "message_from_parent_new_socket";
  ASSERT_TRUE(fd_parent_initial.is_valid());

  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    // Register as the audit daemon on the inherited socket.
    std::deque<std::vector<char>> buffered_messages;
    ASSERT_TRUE(
        RegisterAsAuditDaemon(fd_parent_initial.get(), getpid(), &buffered_messages).is_ok());
    // Child process: try to read the message from the fd.
    char buf[NETLINK_BUF_SIZE]{};
    struct nlmsghdr* nlh;
    do {
      auto recv_res =
          ReceiveNetlinkMessage(fd_parent_initial.get(), buffered_messages, buf, sizeof(buf));
      ASSERT_TRUE(recv_res.is_ok());
      ASSERT_GE(recv_res.value(), NLMSG_HDRLEN);
      nlh = reinterpret_cast<struct nlmsghdr*>(buf);
    } while (nlh->nlmsg_type != AUDIT_USER_AVC);

    char* data = static_cast<char*>(NLMSG_DATA(nlh));
    EXPECT_NE(strstr(data, message.c_str()), nullptr);
    EXPECT_TRUE(UnregisterAuditDaemon(fd_parent_initial.get()).is_ok());
  });
  ASSERT_GE(child_pid, 0) << "fork failed: " << strerror(errno);

  // Close the original socket. The child now has the only reference.
  fd_parent_initial.reset();

  // Open a new socket and send the message.
  fbl::unique_fd fd_parent_new = OpenNetlinkAuditSocket();
  ASSERT_TRUE(fd_parent_new.is_valid());
  ASSERT_TRUE(SendUserAuditMessage(fd_parent_new.get(), 301, message).is_ok());

  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST(NetlinkAuditTest, ForkedChildUnregistersParentOnOneSocket) {
  fbl::unique_fd fd = OpenNetlinkAuditSocket();
  auto fork_helper = test_helper::ForkHelper();
  ASSERT_TRUE(fd.is_valid());

  ASSERT_TRUE(RegisterAsAuditDaemon(fd.get()).is_ok());

  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    // Child process: try to read the message from the fd.
    ASSERT_FALSE(UnregisterAuditDaemon(fd.get()).is_ok());
  });
  ASSERT_GE(child_pid, 0) << "fork failed: " << strerror(errno);

  // Parent process: wait for child and check its exit code.
  ASSERT_TRUE(fork_helper.WaitForChildren());
  EXPECT_TRUE(UnregisterAuditDaemon(fd.get()).is_ok());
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

  ASSERT_THAT(RegisterAsAuditDaemon(daemon_fd.get()), SyscallResultIsOk());
  auto unregister =
      fit::defer([&] { EXPECT_THAT(UnregisterAuditDaemon(daemon_fd.get()), SyscallResultIsOk()); });

  // Reset the rate limit unconditionally so subsequent tests are not throttled.
  auto reset_rate_limit = fit::defer([&] {
    audit_utils::audit_status reset{};
    reset.mask = AUDIT_STATUS_RATE_LIMIT;
    reset.rate_limit = 0;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), reset), SyscallResultIsOk());
  });

  // Drain any queued messages before enabling rate limiting.
  char buf[NETLINK_BUF_SIZE]{};
  while (ReceiveNetlinkMessage(daemon_fd.get(), buf, sizeof(buf), /*wait=*/false).is_ok()) {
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
    auto recv_res = ReceiveNetlinkMessage(daemon_fd.get(), buf, sizeof(buf), /*wait=*/false);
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
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:audit_netlink_create_test_t:s0", [&] {
    EXPECT_THAT(socket(AF_NETLINK, SOCK_RAW, NETLINK_AUDIT), SyscallSucceeds())
        << "Netlink socket open should succeed";
  }));
}

TEST(NetlinkAuditTest, SocketCreateDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:audit_netlink_restricted_test_t:s0", [&] {
    EXPECT_THAT(socket(AF_NETLINK, SOCK_RAW, NETLINK_AUDIT), SyscallFailsWithErrno(EACCES))
        << "Netlink socket open should fail";
  }));
}

std::string ReadNextAvcMessage(int fd) {
  char buf[NETLINK_BUF_SIZE]{};
  while (true) {
    auto recv_res = ReceiveNetlinkMessage(fd, buf, sizeof(buf));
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
      std::string msg(static_cast<char*>(NLMSG_DATA(nlh)),
                      static_cast<char*>(NLMSG_DATA(nlh)) + (recv_res.value() - NLMSG_HDRLEN));
      if (msg.find("scontext=test_u:test_r:audit_netlink_restricted_test_t:s0") !=
          std::string::npos) {
        return msg;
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
  ASSERT_THAT(RegisterAsAuditDaemon(audit_fd.get()), SyscallResultIsOk());
  auto unregister =
      fit::defer([&] { EXPECT_THAT(UnregisterAuditDaemon(audit_fd.get()), SyscallResultIsOk()); });
  auto enforce = ScopedEnforcement::SetEnforcing();

  // Drain any queued messages so `epoll_ctl` registers an active wait entry on `audit_fd`.
  char buf[NETLINK_BUF_SIZE]{};
  while (ReceiveNetlinkMessage(audit_fd.get(), buf, sizeof(buf), /*wait=*/false).is_ok()) {
  }

  fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);
  struct epoll_event ev{};
  ev.events = EPOLLIN;
  ev.data.fd = audit_fd.get();
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, audit_fd.get(), &ev), SyscallSucceeds());

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:audit_netlink_restricted_test_t:s0", [&] {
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
    std::string avc = ReadNextAvcMessage(audit_fd.get());
    ASSERT_FALSE(avc.empty());
    if (avc.find("{ execmem }") != std::string::npos) {
      saw_execmem = true;
    }
    if (avc.find("{ setrlimit }") != std::string::npos) {
      saw_setrlimit = true;
    }
  }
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
  ASSERT_TRUE(RegisterAsAuditDaemon(audit_fd.get()).is_ok());
  auto unregister = fit::defer([&] { EXPECT_TRUE(UnregisterAuditDaemon(audit_fd.get()).is_ok()); });

  auto enforce = ScopedEnforcement::SetEnforcing();

  for (const auto& test_case : kCases) {
    ASSERT_TRUE(RunSubprocessAs("test_u:test_r:audit_netlink_restricted_test_t:s0", [&] {
      ASSERT_THAT(prctl(PR_SET_NAME, test_case.comm, 0, 0, 0), SyscallSucceeds());
      EXPECT_THAT(socket(AF_NETLINK, SOCK_RAW, NETLINK_AUDIT), SyscallFailsWithErrno(EACCES));
    }));

    std::string avc = ReadNextAvcMessage(audit_fd.get());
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

const char kCreateOnlyLabel[] = "test_u:test_r:audit_netlink_create_test_t:s0";
const char kReadLabel[] = "test_u:test_r:audit_netlink_read_test_t:s0";
const char kWriteLabel[] = "test_u:test_r:audit_netlink_write_test_t:s0";
const char kWriteRelayLabel[] = "test_u:test_r:audit_netlink_write_relay_test_t:s0";
const char kAllowWithWriteCapLabel[] = "test_u:test_r:audit_netlink_allow_with_write_cap_test_t:s0";
const char kAllowWithoutWriteCapLabel[] =
    "test_u:test_r:audit_netlink_allow_without_write_cap_test_t:s0";

TEST_P(NetlinkAuditSendTest, Send) {
  auto send_test = GetParam();
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(send_test.label, [&] {
    fbl::unique_fd fd = OpenNetlinkAuditSocket();
    ASSERT_TRUE(fd.is_valid());

    auto result = SendUserAuditMessage(
        fd.get(), 1, std::string(send_test.label) + ": GENERIC_MESSAGE", send_test.should_wait_ack);
    // If the errno is expected to be 0, check for success.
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
