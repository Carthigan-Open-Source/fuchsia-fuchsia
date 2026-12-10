// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <netinet/ip.h>
#include <sys/socket.h>
#include <sys/un.h>

#include <string>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/audit.h>
#include <linux/genetlink.h>
#include <linux/if_ether.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <linux/sock_diag.h>
#include <linux/xfrm.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/selinux/userspace/netlink_util.h"
#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "socket_policy"; }

namespace {

constexpr int kTestBacklog = 5;

fit::result<int, fbl::unique_fd> SocketWithLabel(int domain, int type, int protocol,
                                                 std::string_view label) {
  auto sockcreate = ScopedTaskAttrResetter::SetTaskAttr("sockcreate", label);
  fbl::unique_fd fd(socket(domain, type, protocol));
  if (!fd) {
    return fit::error(errno);
  }
  return fit::ok(std::move(fd));
}

fit::result<int, test_helper::ScopedSocketPair> SocketPairWithLabel(int domain, int type,
                                                                    int protocol,
                                                                    std::string_view label) {
  auto sockcreate = ScopedTaskAttrResetter::SetTaskAttr("sockcreate", label);
  return test_helper::ScopedSocketPair::Create(domain, type, protocol);
}

std::string SocketFamilyToString(int family) {
  switch (family) {
    case AF_UNIX:
      return "AF_UNIX";
    case AF_INET:
      return "AF_INET";
    case AF_INET6:
      return "AF_INET6";
    case AF_NETLINK:
      return "AF_NETLINK";
    case AF_PACKET:
      return "AF_PACKET";
    default:
      return std::to_string(family);
  }
}

std::string SocketTypeToString(int type) {
  switch (type) {
    case SOCK_STREAM:
      return "SOCK_STREAM";
    case SOCK_DGRAM:
      return "SOCK_DGRAM";
    case SOCK_RAW:
      return "SOCK_RAW";
    case SOCK_SEQPACKET:
      return "SOCK_SEQPACKET";
    default:
      return std::to_string(type);
  }
}

std::string SocketProtocolToString(int family, int protocol) {
  if (family == AF_INET && protocol == IPPROTO_ICMP) {
    return "IPPROTO_ICMP";
  }
  if (family == AF_PACKET && protocol == htons(ETH_P_ALL)) {
    return "ETH_P_ALL";
  }
  if (family == AF_NETLINK) {
    switch (protocol) {
      case NETLINK_ROUTE:
        return "NETLINK_ROUTE";
      case NETLINK_USERSOCK:
        return "NETLINK_USERSOCK";
      case NETLINK_AUDIT:
        return "NETLINK_AUDIT";
      case NETLINK_SOCK_DIAG:
        return "NETLINK_SOCK_DIAG";
      case NETLINK_XFRM:
        return "NETLINK_XFRM";
      case NETLINK_GENERIC:
        return "NETLINK_GENERIC";
      default:
        return std::to_string(protocol);
    }
  }
  return std::to_string(protocol);
}

std::string NetlinkMessageToString(int protocol, uint16_t type) {
  if (protocol == NETLINK_ROUTE) {
    switch (type) {
      case RTM_GETROUTE:
        return "RTM_GETROUTE";
      case RTM_GETNEIGH:
        return "RTM_GETNEIGH";
      case RTM_GETLINK:
        return "RTM_GETLINK";
      case RTM_NEWROUTE:
        return "RTM_NEWROUTE";
    }
  } else if (protocol == NETLINK_AUDIT) {
    switch (type) {
      case AUDIT_GET:
        return "AUDIT_GET";
      case AUDIT_GET_FEATURE:
        return "AUDIT_GET_FEATURE";
      case AUDIT_LIST_RULES:
        return "AUDIT_LIST_RULES";
      case AUDIT_USER:
        return "AUDIT_USER";
      case AUDIT_FIRST_USER_MSG:
        return "AUDIT_FIRST_USER_MSG";
      case AUDIT_LAST_USER_MSG2:
        return "AUDIT_LAST_USER_MSG2";
      case AUDIT_TTY_SET:
        return "AUDIT_TTY_SET";
      case AUDIT_SET:
        return "AUDIT_SET";
      case AUDIT_SET_FEATURE:
        return "AUDIT_SET_FEATURE";
    }
  } else if (protocol == NETLINK_SOCK_DIAG) {
    switch (type) {
      case SOCK_DIAG_BY_FAMILY:
        return "SOCK_DIAG_BY_FAMILY";
    }
  } else if (protocol == NETLINK_XFRM) {
    switch (type) {
      case XFRM_MSG_GETSA:
        return "XFRM_MSG_GETSA";
      case XFRM_MSG_NEWSA:
        return "XFRM_MSG_NEWSA";
      case XFRM_MSG_DELSA:
        return "XFRM_MSG_DELSA";
      case XFRM_MSG_GETPOLICY:
        return "XFRM_MSG_GETPOLICY";
      case XFRM_MSG_NEWPOLICY:
        return "XFRM_MSG_NEWPOLICY";
      case XFRM_MSG_DELPOLICY:
        return "XFRM_MSG_DELPOLICY";
    }
  } else if (protocol == NETLINK_GENERIC) {
    switch (type) {
      case GENL_ID_CTRL:
        return "GENL_ID_CTRL";
    }
  }
  return std::to_string(type);
}

std::string NetlinkFlagsToString(uint16_t flags) {
  char buf[8];
  snprintf(buf, sizeof(buf), "0x%x", flags);
  return buf;
}

struct SocketTestCase {
  int domain;
  int type;
};

class SocketTest : public ::testing::TestWithParam<SocketTestCase> {};

std::string SocketTestName(const testing::TestParamInfo<SocketTestCase>& info) {
  return SocketFamilyToString(info.param.domain) + "__" + SocketTypeToString(info.param.type);
}

TEST_P(SocketTest, SocketTakesProcessLabel) {
  const SocketTestCase& test_case = GetParam();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_no_trans_t:s0", [&] {
    fbl::unique_fd sockfd = fbl::unique_fd(socket(test_case.domain, test_case.type, 0));
    ASSERT_TRUE(sockfd) << strerror(errno);
    EXPECT_THAT(GetLabel(sockfd.get()),
                SyscallResultIsOk("test_u:test_r:test_socket_no_trans_t:s0"));
  }));
}

INSTANTIATE_TEST_SUITE_P(
    SocketTests, SocketTest,
    ::testing::Values(SocketTestCase{AF_UNIX, SOCK_STREAM}, SocketTestCase{AF_UNIX, SOCK_DGRAM},
                      SocketTestCase{AF_UNIX, SOCK_RAW}, SocketTestCase{AF_PACKET, SOCK_RAW},
                      SocketTestCase{AF_NETLINK, SOCK_RAW}, SocketTestCase{AF_INET, SOCK_STREAM},
                      SocketTestCase{AF_INET6, SOCK_DGRAM}),
    SocketTestName);

struct SocketTransitionTestCase {
  int domain;
  int type;
  int protocol;
  std::string_view expected_label_type;
};

// For AF_INET IPPROTO_ICMP sockets, update ping range to include current GID to allow creating
// sockets.
fit::result<int, test_helper::ScopedSysctl> MaybeUpdatePingRange(int family, int protocol) {
  constexpr char kProcPingGroupRange[] = "/proc/sys/net/ipv4/ping_group_range";
  if (family != AF_INET || protocol != IPPROTO_ICMP) {
    return fit::ok(test_helper::ScopedSysctl());
  }
  std::string ping_group_range;
  if (!files::ReadFileToString(kProcPingGroupRange, &ping_group_range)) {
    fprintf(stderr, "Failed to read %s.\n", kProcPingGroupRange);
    return fit::ok(test_helper::ScopedSysctl());
  }
  std::stringstream ss(ping_group_range);
  gid_t min_gid = 0, max_gid = 0;
  if (!(ss >> min_gid >> max_gid)) {
    fprintf(stderr, "Failed to parse GIDs from file content: %s\n", ping_group_range.c_str());
    return fit::ok(test_helper::ScopedSysctl());
  }
  gid_t current_egid = getegid();
  if (current_egid < min_gid || current_egid > max_gid) {
    char buf[100] = {};
    sprintf(buf, "%d %d", current_egid, current_egid);
    return test_helper::ScopedSysctl::Create(kProcPingGroupRange, buf);
  }
  return fit::ok(test_helper::ScopedSysctl());
}

class SocketTransitionTest : public ::testing::TestWithParam<SocketTransitionTestCase> {
 protected:
  void SetUp() override {
    const SocketTransitionTestCase& test_case = GetParam();
    auto sysctl = MaybeUpdatePingRange(test_case.domain, test_case.protocol);
    ASSERT_THAT(sysctl, SyscallResultIsOk());
    ping_range_sysctl_ = std::move(sysctl.value());
  }

  test_helper::ScopedSysctl ping_range_sysctl_;
};

std::string SocketTransitionTestName(const testing::TestParamInfo<SocketTransitionTestCase>& info) {
  return SocketFamilyToString(info.param.domain) + "__" + SocketTypeToString(info.param.type) +
         "__" + SocketProtocolToString(info.param.domain, info.param.protocol);
}

TEST_P(SocketTransitionTest, SocketLabelingAccountsForTransitions) {
  const SocketTransitionTestCase& test_case = GetParam();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    fbl::unique_fd sockfd =
        fbl::unique_fd(socket(test_case.domain, test_case.type, test_case.protocol));
    ASSERT_TRUE(sockfd) << strerror(errno);
    EXPECT_THAT(GetLabel(sockfd.get()),
                SyscallResultIsOk(MakeTestSecurityContext(test_case.expected_label_type)));
  }));
}

INSTANTIATE_TEST_SUITE_P(
    SocketTransitionTests, SocketTransitionTest,
    ::testing::Values(
        SocketTransitionTestCase{AF_UNIX, SOCK_STREAM, 0, "test_socket_unix_stream_t"},
        SocketTransitionTestCase{AF_UNIX, SOCK_DGRAM, 0, "test_socket_unix_dgram_t"},
        // AF_UNIX SOCK_RAW sockets are treated as SOCK_DGRAM.
        SocketTransitionTestCase{AF_UNIX, SOCK_RAW, 0, "test_socket_unix_dgram_t"},
        SocketTransitionTestCase{AF_INET, SOCK_STREAM, 0, "test_socket_tcp_t"},
        SocketTransitionTestCase{AF_INET, SOCK_DGRAM, 0, "test_socket_udp_t"},
        SocketTransitionTestCase{AF_INET, SOCK_DGRAM, IPPROTO_ICMP, "test_socket_rawip_t"},
        SocketTransitionTestCase{AF_PACKET, SOCK_RAW, htons(ETH_P_ALL), "test_socket_packet_t"},
        SocketTransitionTestCase{AF_NETLINK, SOCK_RAW, NETLINK_ROUTE,
                                 "test_socket_netlink_route_t"},
        SocketTransitionTestCase{AF_NETLINK, SOCK_RAW, NETLINK_USERSOCK, "test_socket_netlink_t"}),
    SocketTransitionTestName);

TEST(SocketTest, SockFileLabelIsCorrect) {
  constexpr char kSockPath[] = "/tmp/test_sock_file";
  // Do not unlink after the test: `socket_policy.conf` does not grant `unconfined_t`
  // `sock_file { unlink }` on `test_socket_sock_file_t`, which would emit an unexpected AVC denial.
  unlink(kSockPath);

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    fbl::unique_fd sockfd = fbl::unique_fd(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(sockfd) << strerror(errno);

    struct sockaddr_un sock_addr{};
    sock_addr.sun_family = AF_UNIX;
    strncpy(sock_addr.sun_path, kSockPath, sizeof(sock_addr.sun_path) - 1);
    ASSERT_THAT(bind(sockfd.get(), (struct sockaddr*)&sock_addr, sizeof(struct sockaddr_un)),
                SyscallSucceeds());

    EXPECT_THAT(GetLabel(sockfd.get()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_stream_t:s0"));
    EXPECT_THAT(GetLabel(kSockPath),
                SyscallResultIsOk("test_u:object_r:test_socket_sock_file_t:s0"));
  }));
}

TEST(SocketTest, ListenAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_listen_t:s0", [&] {
    auto sockfd =
        SocketWithLabel(AF_INET, SOCK_STREAM, 0, "test_u:test_r:test_socket_listen_yes_t:s0");
    ASSERT_TRUE(sockfd.is_ok()) << sockfd.error_value();

    sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = INADDR_ANY;
    ASSERT_THAT(bind(sockfd.value().get(), (struct sockaddr*)&addr, sizeof(addr)),
                SyscallSucceeds());
    EXPECT_THAT(listen(sockfd.value().get(), kTestBacklog), SyscallSucceeds());
  }));
}

TEST(SocketTest, ListenDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_listen_t:s0", [&] {
    auto sockfd =
        SocketWithLabel(AF_INET, SOCK_STREAM, 0, "test_u:test_r:test_socket_listen_no_t:s0");
    ASSERT_TRUE(sockfd.is_ok()) << sockfd.error_value();

    sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = INADDR_ANY;
    ASSERT_THAT(bind(sockfd.value().get(), (struct sockaddr*)&addr, sizeof(addr)),
                SyscallSucceeds());
    EXPECT_THAT(listen(sockfd.value().get(), kTestBacklog), SyscallFailsWithErrno(EACCES));
  }));
}

TEST(SocketTest, SendmsgAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_sendmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_sendmsg_yes_t:s0"));

    char data[] = "y";
    struct iovec iov[] = {{
        .iov_base = data,
        .iov_len = 1,
    }};
    struct msghdr msg = {};
    msg.msg_iov = iov;
    msg.msg_iovlen = 1;

    EXPECT_THAT(sendmsg(sockets.client_fd(), &msg, 0), SyscallSucceeds());
  }));
}

TEST(SocketTest, SendmsgDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_sendmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_sendmsg_no_t:s0"));

    char data[] = "n";
    struct iovec iov[] = {{
        .iov_base = data,
        .iov_len = 1,
    }};
    struct msghdr msg = {};
    msg.msg_iov = iov;
    msg.msg_iovlen = 1;

    EXPECT_THAT(sendmsg(sockets.client_fd(), &msg, 0), SyscallFailsWithErrno(EACCES));
  }));
}

TEST(SocketTest, WriteAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_sendmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_sendmsg_yes_t:s0"));

    char data[] = "y";
    EXPECT_THAT(write(sockets.client_fd(), &data, 1), SyscallSucceeds());
  }));
}

TEST(SocketTest, WriteDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_sendmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_sendmsg_no_t:s0"));

    char data[] = "n";
    EXPECT_THAT(write(sockets.client_fd(), &data, 1), SyscallFailsWithErrno(EACCES));
  }));
}

TEST(SocketTest, SendmsgAuditAllow) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_sendmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(SocketPairWithLabel(
        AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_auditallow_write_t:s0"));

    char data[] = "y";
    struct iovec iov[] = {{
        .iov_base = data,
        .iov_len = 1,
    }};
    struct msghdr msg = {};
    msg.msg_iov = iov;
    msg.msg_iovlen = 1;

    EXPECT_THAT(sendmsg(sockets.client_fd(), &msg, 0), SyscallSucceeds());
  }));
}

TEST(SocketTest, WriteAuditAllow) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_sendmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(SocketPairWithLabel(
        AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_auditallow_write_t:s0"));

    char data[] = "y";
    // Perform two writes to verify that both the initial and subsequent `write()` calls emit the
    // expected `auditallow` records rather than suppressing auditing via cached access state.
    EXPECT_THAT(write(sockets.client_fd(), &data, 1), SyscallSucceeds());
    EXPECT_THAT(write(sockets.client_fd(), &data, 1), SyscallSucceeds());
  }));
}

class NetlinkSocketTest : public ::testing::TestWithParam<netlink_util::NetlinkSocketTestCase> {};

std::string NetlinkSocketTestName(
    const testing::TestParamInfo<netlink_util::NetlinkSocketTestCase>& info) {
  return SocketProtocolToString(AF_NETLINK, info.param.protocol) + "__" +
         NetlinkMessageToString(info.param.protocol, info.param.message_type) + "__" +
         NetlinkFlagsToString(info.param.flags) + "__" + std::string(info.param.label_type);
}

TEST_P(NetlinkSocketTest, CheckNetlinkMsgPermission) {
  const netlink_util::NetlinkSocketTestCase& test_case = GetParam();
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_sendmsg_t:s0", [test_case]() {
    EXPECT_THAT(netlink_util::SendNetlinkMsg(test_case),
                SyscallMatchesResult(test_case.expected_result));
  }));
}

INSTANTIATE_TEST_SUITE_P(
    NetlinkSocketTests, NetlinkSocketTest,
    ::testing::Values(
        // NETLINK_ROUTE test cases
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETROUTE, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_read_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETROUTE, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP,
                                            "test_socket_netlink_nlmsg_read_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETNEIGH, NLM_F_REQUEST | NLM_F_DUMP,
                                            "test_socket_netlink_nlmsg_getneigh_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETNEIGH, NLM_F_REQUEST | NLM_F_DUMP,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETLINK, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_readpriv_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_GETLINK, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_NEWROUTE,
                                            NLM_F_REQUEST | NLM_F_CREATE | NLM_F_EXCL,
                                            "test_socket_netlink_nlmsg_write_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_ROUTE, RTM_NEWROUTE,
                                            NLM_F_REQUEST | NLM_F_CREATE | NLM_F_EXCL,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},

        // NETLINK_AUDIT test cases
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_GET, NLM_F_REQUEST,
                                            "test_socket_netlink_nlmsg_read_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_GET, NLM_F_REQUEST,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_GET_FEATURE, NLM_F_REQUEST,
                                            "test_socket_netlink_nlmsg_read_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_GET_FEATURE, NLM_F_REQUEST,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_LIST_RULES,
                                            NLM_F_REQUEST | NLM_F_DUMP,
                                            "test_socket_netlink_nlmsg_readpriv_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_LIST_RULES,
                                            NLM_F_REQUEST | NLM_F_DUMP,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_USER, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_relay_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_USER, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_FIRST_USER_MSG,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_relay_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_FIRST_USER_MSG,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_LAST_USER_MSG2,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_relay_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_LAST_USER_MSG2,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_TTY_SET, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_tty_audit_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_TTY_SET, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_SET, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_write_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_SET, NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_SET_FEATURE,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_write_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_AUDIT, AUDIT_SET_FEATURE,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},

        // NETLINK_SOCK_DIAG test cases
        netlink_util::NetlinkSocketTestCase{NETLINK_SOCK_DIAG, SOCK_DIAG_BY_FAMILY,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_nlmsg_read_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_SOCK_DIAG, SOCK_DIAG_BY_FAMILY,
                                            NLM_F_REQUEST | NLM_F_ACK,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},

        // NETLINK_XFRM test cases
        netlink_util::NetlinkSocketTestCase{NETLINK_XFRM, XFRM_MSG_GETSA, NLM_F_REQUEST,
                                            "test_socket_netlink_nlmsg_read_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_XFRM, XFRM_MSG_GETSA, NLM_F_REQUEST,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},
        netlink_util::NetlinkSocketTestCase{NETLINK_XFRM, XFRM_MSG_NEWSA,
                                            NLM_F_REQUEST | NLM_F_CREATE,
                                            "test_socket_netlink_nlmsg_write_t", fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_XFRM, XFRM_MSG_NEWSA,
                                            NLM_F_REQUEST | NLM_F_CREATE,
                                            "test_socket_netlink_no_nlmsg_t", fit::error(EACCES)},

        // NETLINK_GENERIC test cases
        netlink_util::NetlinkSocketTestCase{NETLINK_GENERIC, GENL_ID_CTRL,
                                            NLM_F_REQUEST | NLM_F_ACK, "test_socket_sendmsg_yes_t",
                                            fit::ok()},
        netlink_util::NetlinkSocketTestCase{NETLINK_GENERIC, GENL_ID_CTRL,
                                            NLM_F_REQUEST | NLM_F_ACK, "test_socket_sendmsg_no_t",
                                            fit::error(EACCES)}),
    NetlinkSocketTestName);

TEST(SocketTest, RecvmsgAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_recvmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_recvmsg_yes_t:s0"));

    char data[] = "y";
    struct iovec iov[] = {{
        .iov_base = data,
        .iov_len = 1,
    }};
    struct msghdr msg = {};
    msg.msg_iov = iov;
    msg.msg_iovlen = 1;

    ASSERT_THAT(sendmsg(sockets.client_fd(), &msg, 0), SyscallSucceeds());
    EXPECT_THAT(recvmsg(sockets.server_fd(), &msg, 0), SyscallSucceeds());
  }));
}

TEST(SocketTest, RecvmsgDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_recvmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_recvmsg_no_t:s0"));

    char data[] = "n";
    struct iovec iov[] = {{
        .iov_base = data,
        .iov_len = 1,
    }};
    struct msghdr msg = {};
    msg.msg_iov = iov;
    msg.msg_iovlen = 1;

    ASSERT_THAT(sendmsg(sockets.client_fd(), &msg, 0), SyscallSucceeds());
    EXPECT_THAT(recvmsg(sockets.server_fd(), &msg, 0), SyscallFailsWithErrno(EACCES));
  }));
}

TEST(SocketTest, ReadAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_recvmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_recvmsg_yes_t:s0"));

    char data[] = "y";
    ASSERT_THAT(write(sockets.client_fd(), &data, 1), SyscallSucceeds());
    EXPECT_THAT(read(sockets.server_fd(), &data, 1), SyscallSucceeds());
  }));
}

TEST(SocketTest, ReadDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_recvmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        SocketPairWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_recvmsg_no_t:s0"));

    char data[] = "y";
    ASSERT_THAT(write(sockets.client_fd(), &data, 1), SyscallSucceeds());
    EXPECT_THAT(read(sockets.server_fd(), &data, 1), SyscallFailsWithErrno(EACCES));
  }));
}

TEST(SocketTest, RecvmsgAuditAllow) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_recvmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(SocketPairWithLabel(
        AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_auditallow_read_t:s0"));

    char data[] = "y";
    struct iovec iov[] = {{
        .iov_base = data,
        .iov_len = 1,
    }};
    struct msghdr msg = {};
    msg.msg_iov = iov;
    msg.msg_iovlen = 1;

    ASSERT_THAT(sendmsg(sockets.client_fd(), &msg, 0), SyscallSucceeds());
    EXPECT_THAT(recvmsg(sockets.server_fd(), &msg, 0), SyscallSucceeds());
  }));
}

TEST(SocketTest, ReadAuditAllow) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_recvmsg_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(SocketPairWithLabel(
        AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_auditallow_read_t:s0"));

    char data[] = "yy";
    ASSERT_THAT(write(sockets.client_fd(), &data, 2), SyscallSucceeds());
    // Write on the server end first to ensure an unaudited `write()` does not cache access state
    // and suppress subsequent `auditallow { read }` records on the same file object.
    ASSERT_THAT(write(sockets.server_fd(), &data, 1), SyscallSucceeds());
    // Perform two reads to verify that both the initial and subsequent `read()` calls emit the
    // expected `auditallow` records rather than suppressing auditing via cached access state.
    EXPECT_THAT(read(sockets.server_fd(), &data, 1), SyscallSucceeds());
    EXPECT_THAT(read(sockets.server_fd(), &data, 1), SyscallSucceeds());
  }));
}

TEST(SocketTest, GetSocknameAndPeername) {
  constexpr char kListenPath[] = "/tmp/getpeername_test";
  unlink(kListenPath);
  auto cleanup = fit::defer([&] { unlink(kListenPath); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_getname_t:s0", [&] {
    auto listen_fd =
        SocketWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_getname_yes_t:s0");
    ASSERT_TRUE(listen_fd.is_ok()) << listen_fd.error_value();
    auto client_fd =
        SocketWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_getname_no_t:s0");
    ASSERT_TRUE(client_fd.is_ok()) << client_fd.error_value();

    struct sockaddr_un sock_addr{.sun_family = AF_UNIX};
    strncpy(sock_addr.sun_path, kListenPath, sizeof(sock_addr.sun_path) - 1);
    ASSERT_THAT(bind(listen_fd.value().get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());
    ASSERT_THAT(listen(listen_fd.value().get(), kTestBacklog), SyscallSucceeds());
    ASSERT_THAT(connect(client_fd.value().get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());

    fbl::unique_fd accepted_fd(accept(listen_fd.value().get(), nullptr, nullptr));
    ASSERT_TRUE(accepted_fd) << strerror(errno);
    sockaddr_in addr{};
    socklen_t addr_len = sizeof(addr);

    EXPECT_THAT(getsockname(accepted_fd.get(), (struct sockaddr*)&addr, &addr_len),
                SyscallSucceeds());
    EXPECT_THAT(getpeername(accepted_fd.get(), (struct sockaddr*)&addr, &addr_len),
                SyscallSucceeds());
    EXPECT_THAT(getsockname(client_fd.value().get(), (struct sockaddr*)&addr, &addr_len),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(getpeername(client_fd.value().get(), (struct sockaddr*)&addr, &addr_len),
                SyscallFailsWithErrno(EACCES));
  }));
}

TEST(SocketTest, AcceptAllowed) {
  constexpr char kListenPath[] = "/tmp/accept_test_yes";
  unlink(kListenPath);
  auto cleanup = fit::defer([&] { unlink(kListenPath); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_accept_t:s0", [&] {
    auto listen_fd =
        SocketWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_accept_yes_t:s0");
    ASSERT_THAT(listen_fd, SyscallResultIsOk());

    fbl::unique_fd client_fd(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(client_fd) << strerror(errno);
    struct sockaddr_un sock_addr{.sun_family = AF_UNIX};
    strncpy(sock_addr.sun_path, kListenPath, sizeof(sock_addr.sun_path) - 1);
    ASSERT_THAT(bind(listen_fd->get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());
    ASSERT_THAT(listen(listen_fd->get(), kTestBacklog), SyscallSucceeds());
    ASSERT_THAT(connect(client_fd.get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());

    // Accept the connection in a domain that is only allowed the "accept" permission, to verify
    // that only the "accept" permission is required and that the "create" permission is not needed
    // to create `accepted_fd` on `accept()`.
    ASSERT_THAT(WriteTaskAttr("current", "test_u:test_r:test_socket_accept_only_t:s0"),
                SyscallResultIsOk());
    fbl::unique_fd accepted_fd(accept(listen_fd->get(), nullptr, nullptr));
    EXPECT_THAT(accepted_fd.get(), SyscallSucceeds());
  }));
}

TEST(SocketTest, AcceptDenied) {
  constexpr char kListenPath[] = "/tmp/accept_test_no";
  unlink(kListenPath);
  auto cleanup = fit::defer([&] { unlink(kListenPath); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_accept_t:s0", [&] {
    auto listen_fd =
        SocketWithLabel(AF_UNIX, SOCK_STREAM, 0, "test_u:test_r:test_socket_accept_no_t:s0");
    ASSERT_THAT(listen_fd, SyscallResultIsOk());

    fbl::unique_fd client_fd(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(client_fd) << strerror(errno);
    struct sockaddr_un sock_addr{.sun_family = AF_UNIX};
    strncpy(sock_addr.sun_path, kListenPath, sizeof(sock_addr.sun_path) - 1);
    ASSERT_THAT(bind(listen_fd->get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());
    ASSERT_THAT(listen(listen_fd->get(), kTestBacklog), SyscallSucceeds());
    ASSERT_THAT(connect(client_fd.get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());

    fbl::unique_fd accepted_fd(accept(listen_fd->get(), nullptr, nullptr));
    EXPECT_THAT(accepted_fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

// `SOCK_STREAM` and `SOCK_SEQPACKET` Unix-domain sockets share the "unix_stream_socket" class, and
// report peer labels in the same way.
class SocketPeerSecConnectedTest : public ::testing::TestWithParam<int> {};

TEST_P(SocketPeerSecConnectedTest, UnixDomain) {
  const int type = GetParam();
  test_helper::ScopedTempDir temp_dir;
  ASSERT_FALSE(temp_dir.path().empty());
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    auto listen_fd = SocketWithLabel(AF_UNIX, type, 0, "test_u:test_r:test_socket_peer_t:s0");
    ASSERT_TRUE(listen_fd.is_ok()) << listen_fd.error_value();
    EXPECT_THAT(GetLabel(listen_fd.value().get()),
                SyscallResultIsOk("test_u:test_r:test_socket_peer_t:s0"));

    // Before connecting, Unix stream sockets report the peer as the "unlabeled" context.
    EXPECT_THAT(GetPeerSec(listen_fd.value().get()),
                SyscallResultIsOk("unlabeled_u:unlabeled_r:unlabeled_t:s0"));

    fbl::unique_fd client_fd(socket(AF_UNIX, type, 0));
    ASSERT_TRUE(client_fd) << strerror(errno);
    EXPECT_THAT(GetLabel(client_fd.get()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_stream_t:s0"));
    EXPECT_THAT(GetPeerSec(client_fd.get()),
                SyscallResultIsOk("unlabeled_u:unlabeled_r:unlabeled_t:s0"));

    // Bind the `listen_fd` to an address and start listening on it.
    const std::string listen_path = temp_dir.path() + "/listener";
    struct sockaddr_un sock_addr{.sun_family = AF_UNIX};
    strncpy(sock_addr.sun_path, listen_path.c_str(), sizeof(sock_addr.sun_path) - 1);
    ASSERT_THAT(bind(listen_fd.value().get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());
    ASSERT_THAT(listen(listen_fd.value().get(), kTestBacklog), SyscallSucceeds());

    // Connect the `client_fd` to the listener, which should immediately cause the peer label to
    // reflect that of the listening socket.
    ASSERT_THAT(connect(client_fd.get(), (struct sockaddr*)&sock_addr, sizeof(sock_addr)),
                SyscallSucceeds());
    EXPECT_THAT(GetPeerSec(client_fd.get()),
                SyscallResultIsOk("test_u:test_r:test_socket_peer_t:s0"));

    // Accept the client connection on `listen_fd` and validate the peer label reported by the
    // accepted socket.
    fbl::unique_fd accepted_fd(accept(listen_fd.value().get(), nullptr, nullptr));
    ASSERT_TRUE(accepted_fd) << strerror(errno);
    EXPECT_THAT(GetPeerSec(accepted_fd.get()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_stream_t:s0"));
  }));
}

TEST_P(SocketPeerSecConnectedTest, SocketPairUnix) {
  const int type = GetParam();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    auto sockets =
        ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedSocketPair::Create(AF_UNIX, type));

    EXPECT_THAT(GetLabel(sockets.client_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_stream_t:s0"));
    EXPECT_THAT(GetLabel(sockets.server_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_stream_t:s0"));

    // Unix-domain sockets created with `socketpair()` should report each other's labels
    // immediately.
    EXPECT_THAT(GetPeerSec(sockets.client_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_stream_t:s0"));
    EXPECT_THAT(GetPeerSec(sockets.server_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_stream_t:s0"));
  }));
}

INSTANTIATE_TEST_SUITE_P(SocketPeerSecTests, SocketPeerSecConnectedTest,
                         ::testing::Values(SOCK_STREAM, SOCK_SEQPACKET),
                         [](const testing::TestParamInfo<int>& info) {
                           return SocketTypeToString(info.param);
                         });

TEST(SocketPeerSecTest, UnixDomainDatagram) {
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    fbl::unique_fd fd(socket(AF_UNIX, SOCK_DGRAM, 0));
    ASSERT_TRUE(fd) << strerror(errno);
    EXPECT_THAT(GetLabel(fd.get()), SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));

    // Unix datagram sockets do not support `SO_PEERSEC`.
    EXPECT_THAT(GetPeerSec(fd.get()), SyscallResultIsErrno(ENOPROTOOPT));
  }));
}

TEST(SocketPeerSecTest, SocketPairUnixDatagram) {
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedSocketPair::Create(AF_UNIX, SOCK_DGRAM));

    EXPECT_THAT(GetLabel(sockets.client_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));
    EXPECT_THAT(GetLabel(sockets.server_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));

    // Unix-domain datagram sockets created with `socketpair()` are described as supporting
    // `SO_PEERSEC` but actually seem to report not-supported.
    EXPECT_THAT(GetPeerSec(sockets.client_fd()), SyscallResultIsErrno(ENOPROTOOPT));
    EXPECT_THAT(GetPeerSec(sockets.server_fd()), SyscallResultIsErrno(ENOPROTOOPT));
  }));
}

#ifndef SCM_SECURITY
#define SCM_SECURITY 0x03
#endif

fit::result<int, std::string> RecvMsgSecurityContext(int fd) {
  char buf[64]{};
  struct iovec iov = {
      .iov_base = buf,
      .iov_len = sizeof(buf),
  };
  char cmsg_buf[CMSG_SPACE(256)]{};
  struct msghdr msg = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = cmsg_buf,
      .msg_controllen = sizeof(cmsg_buf),
  };
  if (recvmsg(fd, &msg, 0) == -1) {
    return fit::error(errno);
  }
  for (struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg); cmsg != nullptr;
       cmsg = CMSG_NXTHDR(&msg, cmsg)) {
    if (cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_SECURITY) {
      char* sec = reinterpret_cast<char*>(CMSG_DATA(cmsg));
      size_t sec_len = cmsg->cmsg_len - sizeof(struct cmsghdr);
      return RemoveTrailingNul(std::string(sec, sec_len));
    }
  }
  return fit::error(ENODATA);
}

TEST(SocketPassSecTest, UnixDomainDatagram) {
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedSocketPair::Create(AF_UNIX, SOCK_DGRAM));

    EXPECT_THAT(GetLabel(sockets.client_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));
    EXPECT_THAT(GetLabel(sockets.server_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));

    // Enable SO_PASSSEC on the receiver.
    int one = 1;
    ASSERT_THAT(setsockopt(sockets.server_fd(), SOL_SOCKET, SO_PASSSEC, &one, sizeof(one)),
                SyscallSucceeds());

    // Send message after SO_PASSSEC is enabled.
    const char kPayload[] = "hello";
    ASSERT_THAT(send(sockets.client_fd(), kPayload, sizeof(kPayload), 0),
                SyscallSucceedsWithValue(sizeof(kPayload)));

    // Receive message and verify that SCM_SECURITY contains the sender's security context.
    EXPECT_THAT(RecvMsgSecurityContext(sockets.server_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));
  }));
}

TEST(SocketPassSecTest, UnixDomainDatagramSendBeforePassSec) {
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_t:s0", [&] {
    auto sockets = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedSocketPair::Create(AF_UNIX, SOCK_DGRAM));

    EXPECT_THAT(GetLabel(sockets.client_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));
    EXPECT_THAT(GetLabel(sockets.server_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));

    // Send message BEFORE SO_PASSSEC is enabled on the receiver.
    const char kPayload[] = "hello";
    ASSERT_THAT(send(sockets.client_fd(), kPayload, sizeof(kPayload), 0),
                SyscallSucceedsWithValue(sizeof(kPayload)));

    // Enable SO_PASSSEC on the receiver AFTER the message has been queued.
    int one = 1;
    ASSERT_THAT(setsockopt(sockets.server_fd(), SOL_SOCKET, SO_PASSSEC, &one, sizeof(one)),
                SyscallSucceeds());

    // Receive message and verify that SCM_SECURITY contains the sender's security context.
    EXPECT_THAT(RecvMsgSecurityContext(sockets.server_fd()),
                SyscallResultIsOk("test_u:test_r:test_socket_unix_dgram_t:s0"));
  }));
}

struct SocketBindTestCase {
  const char* label;
  fit::result<int> expected_result;
  const char* test_name;
};

class SocketBindTest : public ::testing::TestWithParam<SocketBindTestCase> {};

TEST_P(SocketBindTest, Bind) {
  const SocketBindTestCase& test_case = GetParam();

  constexpr char kSockPath[] = "/tmp/test_socket_bind_mknod";
  // Clean up before and after switching to restricted label.
  unlink(kSockPath);
  auto cleanup = fit::defer([&] { unlink(kSockPath); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(test_case.label, [&] {
    fbl::unique_fd sock(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(sock.is_valid()) << strerror(errno);

    struct sockaddr_un addr = {};
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, kSockPath, sizeof(addr.sun_path) - 1);

    EXPECT_THAT(bind(sock.get(), (struct sockaddr*)&addr, sizeof(addr)),
                SyscallMatchesResult(test_case.expected_result));
  }));
}

// Tests that binding a UNIX domain socket to a path fails without the appropriate `sock_file` and
// `dir` permissions.
INSTANTIATE_TEST_SUITE_P(
    SocketBindTests, SocketBindTest,
    ::testing::Values(SocketBindTestCase{"test_u:test_r:test_socket_bind_sock_file_create_no_t:s0",
                                         fit::error(EACCES), "RequiresSockFileCreate"},
                      SocketBindTestCase{"test_u:test_r:test_socket_bind_dir_write_no_t:s0",
                                         fit::error(EACCES), "RequiresDirWrite"},
                      SocketBindTestCase{"test_u:test_r:test_socket_bind_dir_add_name_no_t:s0",
                                         fit::error(EACCES), "RequiresDirAddName"},
                      SocketBindTestCase{"test_u:test_r:test_socket_bind_yes_t:s0", fit::ok(),
                                         "SucceedsWithSockFileAndDirPerms"}),
    [](const testing::TestParamInfo<SocketBindTestCase>& info) { return info.param.test_name; });

// Verifies that `connect()` on a UNIX domain datagram socket checks `unix_dgram_socket { sendto }`
// permission between the sender socket's SID and receiver socket's SID.
TEST(SocketTest, UnixDomainDatagramConnectDeniedWithoutSendTo) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_socket_dgram_connect_t:s0", [&] {
    auto receiver = SocketWithLabel(AF_UNIX, SOCK_DGRAM, 0,
                                    "test_u:test_r:test_socket_dgram_connect_receiver_t:s0");
    ASSERT_TRUE(receiver.is_ok()) << receiver.error_value();

    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    const char name[] = "\0test_unix_dgram_connect_denied";
    memcpy(addr.sun_path, name, sizeof(name));
    ASSERT_THAT(
        bind(receiver.value().get(), reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)),
        SyscallSucceeds());

    auto sender = SocketWithLabel(AF_UNIX, SOCK_DGRAM, 0,
                                  "test_u:test_r:test_socket_dgram_connect_sender_t:s0");
    ASSERT_TRUE(sender.is_ok()) << sender.error_value();

    EXPECT_THAT(
        connect(sender.value().get(), reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)),
        SyscallFailsWithErrno(EACCES));
  }));
}

// See https://fxbug.dev/398707802: Starnix doesn't support `IPPROTO_SCTP` sockets. Must pass
// if/when implemented.
TEST(SocketTest, SctpNotSupported) {
  EXPECT_THAT(socket(AF_INET, SOCK_STREAM, IPPROTO_SCTP), SyscallFailsWithErrno(EPROTONOSUPPORT));
}

// See https://fxbug.dev/398699135 and https://fxbug.dev/398696733: Starnix doesn't support
// InfiniBand. Must pass if/when implemented.
TEST(SocketTest, InfinibandNotSupported) {
  EXPECT_THAT(access("/sys/class/infiniband", F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access("/dev/infiniband", F_OK), SyscallFailsWithErrno(ENOENT));
}

}  // namespace
