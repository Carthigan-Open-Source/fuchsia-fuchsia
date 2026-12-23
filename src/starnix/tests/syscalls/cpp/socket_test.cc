// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <arpa/inet.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <net/ethernet.h>
#include <net/if.h>
#include <netinet/icmp6.h>
#include <netinet/in.h>
#include <netinet/ip_icmp.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <cstddef>
#include <fstream>
#include <limits>
#include <optional>
#include <set>
#include <string_view>
#include <thread>
#include <vector>

#include <asm-generic/socket.h>
#include <fbl/unaligned.h>
#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/bpf.h>
#include <linux/capability.h>
#include <linux/filter.h>
#include <linux/if_ether.h>
#include <linux/if_packet.h>
#include <linux/ipv6.h>
#include <linux/netfilter/x_tables.h>
#include <linux/rtnetlink.h>

#include "fault_test.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "test_helper.h"

#if !defined(__NR_memfd_create)
#if defined(__x86_64__)
#define __NR_memfd_create 319
#elif defined(__i386__)
#define __NR_memfd_create 356
#elif defined(__aarch64__)
#define __NR_memfd_create 279
#endif
#endif  // !defined(__NR_memfd_create)

// `IPT_SO_GET_REVISION_TARGET` is defined in `linux/netfilter_ipv4/ip_tables.h`,
// but that header is not usable with `clang` due to broken pointer math in
// `ipt_get_target()`. Bionic's version of that header is usable.
#if defined(__BIONIC__)
#include <linux/netfilter_ipv4/ip_tables.h>
#else
#define IPT_BASE_CTL 64
#define IPT_SO_GET_REVISION_TARGET (IPT_BASE_CTL + 3)
#endif

namespace {

class ParameterizedUnixSocketTest : public testing::TestWithParam<int> {
 protected:
  int GetSocketType() const { return GetParam(); }
};

INSTANTIATE_TEST_SUITE_P(
    UnixSocket, ParameterizedUnixSocketTest, testing::Values(SOCK_STREAM, SOCK_DGRAM),
    [](const testing::TestParamInfo<ParameterizedUnixSocketTest::ParamType>& info) {
      return info.param == SOCK_STREAM ? "SOCK_STREAM" : "SOCK_DGRAM";
    });

TEST(UnixSocket, ReadAfterClose) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  ASSERT_EQ(1, write(fds[0].get(), "0", 1));
  ASSERT_EQ(0, fds[0].reset());
  char buf[1];
  ASSERT_EQ(1, read(fds[1].get(), buf, 1));
  ASSERT_EQ('0', buf[0]);
  ASSERT_EQ(0, read(fds[1].get(), buf, 1));
}

TEST(UnixSocket, ReadAfterCloseDgram) {
  test_helper::ScopedSocketPair fds(SOCK_DGRAM);
  ASSERT_TRUE(fds);
  int flags = fcntl(fds[1].get(), F_GETFL, 0);
  ASSERT_EQ(0, fcntl(fds[1].get(), F_SETFL, flags | O_NONBLOCK));

  ASSERT_EQ(1, write(fds[0].get(), "0", 1));
  ASSERT_EQ(0, fds[0].reset());
  char buf[1];
  ASSERT_EQ(1, read(fds[1].get(), buf, 1));
  ASSERT_EQ('0', buf[0]);
  ASSERT_THAT(read(fds[1].get(), buf, 1), SyscallFailsWithErrno(EAGAIN));
}

TEST_P(ParameterizedUnixSocketTest, ReadAfterReadShutdown) {
  test_helper::ScopedSocketPair fds(GetSocketType());
  ASSERT_TRUE(fds);

  ASSERT_EQ(1, write(fds[0].get(), "0", 1));
  ASSERT_EQ(0, shutdown(fds[1].get(), SHUT_RD));
  char buf[1];
  ASSERT_EQ(1, read(fds[1].get(), buf, 1));
  ASSERT_EQ('0', buf[0]);
  ASSERT_EQ(0, read(fds[1].get(), buf, 1));
}

TEST_P(ParameterizedUnixSocketTest, PeerWriteAfterReadShutdown) {
  test_helper::ScopedSocketPair fds(GetSocketType());
  ASSERT_TRUE(fds);
  ASSERT_EQ(0, shutdown(fds[1].get(), SHUT_RD));

  test_helper::ScopedSigAction ignore_sigpipe(SIGPIPE, SIG_IGN);
  ASSERT_THAT(write(fds[0].get(), "0", 1), SyscallFailsWithErrno(EPIPE));
}

TEST(UnixSocket, PeerWriteAfterCloseStream) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);
  fds[1].reset();

  test_helper::ScopedSigAction ignore_sigpipe(SIGPIPE, SIG_IGN);
  ASSERT_THAT(write(fds[0].get(), "0", 1), SyscallFailsWithErrno(EPIPE));
}

TEST(UnixSocket, PeerWriteAfterCloseDgram) {
  test_helper::ScopedSocketPair fds(SOCK_DGRAM);
  ASSERT_TRUE(fds);
  fds[1].reset();

  test_helper::ScopedSigAction ignore_sigpipe(SIGPIPE, SIG_IGN);
  ASSERT_THAT(write(fds[0].get(), "0", 1), SyscallFailsWithErrno(ECONNREFUSED));
}

TEST(UnixSocket, PeerWriteAfterCloseDgramTwice) {
  test_helper::ScopedSocketPair fds(SOCK_DGRAM);
  ASSERT_TRUE(fds);
  fds[1].reset();

  test_helper::ScopedSigAction ignore_sigpipe(SIGPIPE, SIG_IGN);
  ASSERT_THAT(write(fds[0].get(), "0", 1), SyscallFailsWithErrno(ECONNREFUSED));

  // Second write should return ENOTCONN because the socket was disconnected
  // by the first failed write.
  ASSERT_THAT(write(fds[0].get(), "0", 1), SyscallFailsWithErrno(ENOTCONN));
}

TEST(UnixSocket, PeerWriteAfterShutdownAndCloseDgram) {
  test_helper::ScopedSocketPair fds(SOCK_DGRAM);
  ASSERT_TRUE(fds);
  ASSERT_EQ(0, shutdown(fds[1].get(), SHUT_RD));
  fds[1].reset();

  test_helper::ScopedSigAction ignore_sigpipe(SIGPIPE, SIG_IGN);
  ASSERT_THAT(write(fds[0].get(), "0", 1), SyscallFailsWithErrno(ECONNREFUSED));
  ASSERT_THAT(write(fds[0].get(), "0", 1), SyscallFailsWithErrno(ENOTCONN));
}

TEST(UnixSocket, UnconnectedShutdownStream) {
  int fd = socket(AF_UNIX, SOCK_STREAM, 0);
  ASSERT_LT(-1, fd);
  ASSERT_EQ(0, shutdown(fd, SHUT_RDWR));
  close(fd);
}

TEST(UnixSocket, UnconnectedShutdownDgram) {
  int fd = socket(AF_UNIX, SOCK_DGRAM, 0);
  ASSERT_LT(-1, fd);
  ASSERT_EQ(0, shutdown(fd, SHUT_RDWR));
  close(fd);
}

TEST(UnixSocket, DatagramDisconnectAfUnspec) {
  fbl::unique_fd sock1;
  ASSERT_TRUE(sock1 = fbl::unique_fd(socket(AF_UNIX, SOCK_DGRAM, 0))) << strerror(errno);

  fbl::unique_fd sock2;
  ASSERT_TRUE(sock2 = fbl::unique_fd(socket(AF_UNIX, SOCK_DGRAM, 0))) << strerror(errno);

  struct sockaddr_un addr2 = {.sun_family = AF_UNIX};
  const char name[] = "\0test_unix_dgram_unspec";
  memcpy(addr2.sun_path, name, sizeof(name));
  ASSERT_THAT(bind(sock2.get(), reinterpret_cast<struct sockaddr*>(&addr2), sizeof(addr2)),
              SyscallSucceeds());

  // Connect sock1 to sock2.
  ASSERT_THAT(connect(sock1.get(), reinterpret_cast<struct sockaddr*>(&addr2), sizeof(addr2)),
              SyscallSucceeds());

  // getpeername should succeed while connected.
  struct sockaddr_un peer_addr = {};
  socklen_t addrlen = sizeof(peer_addr);
  ASSERT_THAT(getpeername(sock1.get(), reinterpret_cast<struct sockaddr*>(&peer_addr), &addrlen),
              SyscallSucceeds());

  // Disconnect sock1 using AF_UNSPEC.
  struct sockaddr unspec_addr = {.sa_family = AF_UNSPEC};
  ASSERT_THAT(connect(sock1.get(), &unspec_addr, sizeof(unspec_addr)), SyscallSucceeds());

  // getpeername should now fail with ENOTCONN.
  ASSERT_THAT(getpeername(sock1.get(), reinterpret_cast<struct sockaddr*>(&peer_addr), &addrlen),
              SyscallFailsWithErrno(ENOTCONN));
}

TEST(UnixSocket, HupEvent) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  int epfd = epoll_create1(0);
  ASSERT_LT(-1, epfd);
  epoll_event ev = {EPOLLIN, {.u64 = 42}};
  ASSERT_EQ(0, epoll_ctl(epfd, EPOLL_CTL_ADD, fds[0].get(), &ev));

  epoll_event outev = {0, {.u64 = 0}};

  int no_ready = epoll_wait(epfd, &outev, 1, 0);
  ASSERT_EQ(0, no_ready);

  fds[1].reset();

  no_ready = epoll_wait(epfd, &outev, 1, 0);
  ASSERT_EQ(1, no_ready);
  ASSERT_EQ(EPOLLIN | EPOLLHUP, outev.events);
  ASSERT_EQ(42ul, fbl::UnalignedLoad<uint64_t>(&outev.data.u64));

  close(epfd);
}

// Tests the behavior of a unix domain socket after it connects to a peer and that peer is closed.
TEST(UnixSocket, PeerNameAfterPeerClosed) {
  char* tmp = getenv("TEST_TMPDIR");
  auto socket_path =
      tmp == nullptr ? "/tmp/socktest_stream_hup" : std::string(tmp) + "/socktest_stream_hup";
  struct sockaddr_un sun;
  sun.sun_family = AF_UNIX;
  strcpy(sun.sun_path, socket_path.c_str());
  struct sockaddr* addr = reinterpret_cast<struct sockaddr*>(&sun);

  fbl::unique_fd server(SAFE_SYSCALL(socket(AF_UNIX, SOCK_STREAM, 0)));
  SAFE_SYSCALL(bind(server.get(), addr, sizeof(sun)));
  auto cleanup_sockpath = fit::defer([&socket_path]() { unlink(socket_path.c_str()); });

  SAFE_SYSCALL(listen(server.get(), 1));

  fbl::unique_fd client(SAFE_SYSCALL(socket(AF_UNIX, SOCK_STREAM, 0)));
  SAFE_SYSCALL(connect(client.get(), addr, sizeof(sun)));

  fbl::unique_fd accepted(SAFE_SYSCALL(accept(server.get(), nullptr, nullptr)));

  // getpeername() on client while connected.
  struct sockaddr_un peer_name{};
  socklen_t peer_name_len = sizeof(peer_name);
  SAFE_SYSCALL(
      getpeername(client.get(), reinterpret_cast<struct sockaddr*>(&peer_name), &peer_name_len));

  EXPECT_GT(peer_name_len, sizeof(sa_family_t));
  EXPECT_STREQ(sun.sun_path, peer_name.sun_path);

  peer_name = {};

  accepted.reset();

  // Even though the peer of |client| is now closed, getpeername() on client still returns the
  // address that the connection used to have.
  EXPECT_EQ(
      0, getpeername(client.get(), reinterpret_cast<struct sockaddr*>(&peer_name), &peer_name_len));
  EXPECT_GT(peer_name_len, sizeof(sa_family_t));
  EXPECT_STREQ(sun.sun_path, peer_name.sun_path);
}

TEST(UnixSocket, ReadConnReset) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  ASSERT_EQ(1, write(fds[1].get(), "A", 1));
  ASSERT_EQ(1, write(fds[0].get(), "B", 1));
  ASSERT_EQ(0, fds[0].reset());
  char buf[1];
  ASSERT_EQ(1, read(fds[1].get(), buf, 1));
  ASSERT_EQ('B', buf[0]);
  ASSERT_EQ(-1, read(fds[1].get(), buf, 1));
  EXPECT_EQ(errno, ECONNRESET);
}

TEST(UnixSocket, ReadConnResetEmptyBuffer) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  ASSERT_EQ(1, write(fds[1].get(), "A", 1));
  ASSERT_EQ(0, fds[0].reset());
  char buf[1];
  ASSERT_EQ(0, read(fds[1].get(), buf, 0));
}

TEST(UnixSocket, ReadConnResetAndShutdown) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  ASSERT_EQ(1, write(fds[1].get(), "A", 1));
  ASSERT_EQ(1, write(fds[0].get(), "B", 1));
  ASSERT_EQ(0, fds[0].reset());
  ASSERT_EQ(0, shutdown(fds[1].get(), SHUT_RD));

  char buf[1];
  ASSERT_EQ(1, read(fds[1].get(), buf, 1));
  ASSERT_EQ('B', buf[0]);
  ASSERT_EQ(-1, read(fds[1].get(), buf, 1));
  EXPECT_EQ(errno, ECONNRESET);
}

int GetSoError(int fd) {
  int err = -1;
  socklen_t err_len = sizeof(err);
  EXPECT_THAT(getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &err_len), SyscallSucceeds());
  EXPECT_EQ(err_len, sizeof(err));
  return err;
}

int16_t PollImmediate(int fd, int16_t events) {
  struct pollfd pfd = {.fd = fd, .events = events, .revents = 0};
  EXPECT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(1));
  return pfd.revents;
}

void ExpectBlockingPollEventsOnPeerClose(int socket_type, bool with_unread_data,
                                         int16_t expected_revents) {
  test_helper::ScopedSocketPair fds(socket_type);
  ASSERT_TRUE(fds);

  test_helper::Rendezvous ready = test_helper::MakeRendezvous();
  std::atomic<pid_t> waiter_tid{0};
  int16_t observed_revents = 0;
  int poll_result = 0;

  std::thread poller([fd = fds[1].get(), poker = std::move(ready.poker), &waiter_tid,
                      &observed_revents, &poll_result] mutable {
    waiter_tid.store(static_cast<pid_t>(syscall(SYS_gettid)), std::memory_order_release);
    poker.poke();
    struct pollfd pfd = {.fd = fd, .events = POLLRDHUP, .revents = 0};
    poll_result = HANDLE_EINTR(poll(&pfd, 1, -1));
    observed_revents = pfd.revents;
  });
  auto cleanup = fit::defer([&] {
    fds[0].reset();
    if (poller.joinable()) {
      poller.join();
    }
  });

  ready.holder.hold();
  ASSERT_TRUE(test_helper::WaitForTaskState(getpid(), waiter_tid.load(std::memory_order_acquire),
                                            [](std::string_view s) { return s == "S"; }));

  if (with_unread_data) {
    ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
  }
  ASSERT_EQ(0, fds[0].reset());
  poller.join();

  EXPECT_EQ(poll_result, 1);
  EXPECT_EQ(observed_revents, expected_revents);
}

class UnixConnectionOrientedSocketTest : public testing::TestWithParam<int> {};

INSTANTIATE_TEST_SUITE_P(
    UnixSocket, UnixConnectionOrientedSocketTest, testing::Values(SOCK_STREAM, SOCK_SEQPACKET),
    [](const testing::TestParamInfo<UnixConnectionOrientedSocketTest::ParamType>& info) {
      return info.param == SOCK_STREAM ? "SOCK_STREAM" : "SOCK_SEQPACKET";
    });

TEST_P(UnixConnectionOrientedSocketTest, PeerCloseWithUnreadDataSetsPollErrAndSoError) {
  test_helper::ScopedSocketPair fds(GetParam());
  ASSERT_TRUE(fds);

  fbl::unique_fd epfd(epoll_create1(0));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);
  epoll_event add_ev = {.events = 0, .data = {.u64 = 1}};
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, fds[1].get(), &add_ev), SyscallSucceeds());

  // Enqueue unread data on fds[0] and close it to trigger a peer reset on fds[1].
  ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
  ASSERT_EQ(0, fds[0].reset());

  EXPECT_EQ(PollImmediate(fds[1].get(), POLLIN | POLLOUT | POLLRDHUP),
            POLLIN | POLLOUT | POLLERR | POLLHUP | POLLRDHUP);
  EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLERR | POLLHUP);

  epoll_event out_ev = {};
  ASSERT_THAT(epoll_wait(epfd.get(), &out_ev, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out_ev.events, EPOLLERR | EPOLLHUP);

  // getsockopt(SO_ERROR) returns ECONNRESET and clears the pending error.
  EXPECT_EQ(GetSoError(fds[1].get()), ECONNRESET);
  EXPECT_EQ(GetSoError(fds[1].get()), 0);

  // Clearing SO_ERROR clears POLLERR and causes subsequent recv() to return EOF instead of
  // ECONNRESET.
  EXPECT_EQ(PollImmediate(fds[1].get(), POLLIN | POLLOUT | POLLRDHUP),
            POLLIN | POLLOUT | POLLHUP | POLLRDHUP);

  out_ev = {};
  ASSERT_THAT(epoll_wait(epfd.get(), &out_ev, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out_ev.events, EPOLLHUP);

  char buf[4] = {};
  EXPECT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(0));
}

TEST_P(UnixConnectionOrientedSocketTest, PeerCloseWithUnreadDataRecvClearsPollErrAndSoError) {
  test_helper::ScopedSocketPair fds(GetParam());
  ASSERT_TRUE(fds);

  ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
  ASSERT_EQ(0, fds[0].reset());

  char buf[4] = {};
  ASSERT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT),
              SyscallFailsWithErrno(ECONNRESET));

  EXPECT_EQ(PollImmediate(fds[1].get(), POLLIN | POLLOUT | POLLRDHUP),
            POLLIN | POLLOUT | POLLHUP | POLLRDHUP);
  EXPECT_EQ(GetSoError(fds[1].get()), 0);
  EXPECT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(0));
}

TEST_P(UnixConnectionOrientedSocketTest, PeerCloseWithUnreadDataMsgPeekClearsError) {
  test_helper::ScopedSocketPair fds(GetParam());
  ASSERT_TRUE(fds);

  ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
  ASSERT_EQ(0, fds[0].reset());

  char buf[4] = {};
  ASSERT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_PEEK | MSG_DONTWAIT),
              SyscallFailsWithErrno(ECONNRESET));

  EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLHUP);
  EXPECT_EQ(GetSoError(fds[1].get()), 0);
  EXPECT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_PEEK | MSG_DONTWAIT),
              SyscallSucceedsWithValue(0));
}

TEST_P(UnixConnectionOrientedSocketTest, PeerCleanCloseDoesNotSetPollErrOrSoError) {
  test_helper::ScopedSocketPair fds(GetParam());
  ASSERT_TRUE(fds);

  ASSERT_EQ(0, fds[0].reset());

  EXPECT_EQ(PollImmediate(fds[1].get(), POLLIN | POLLOUT | POLLRDHUP),
            POLLIN | POLLOUT | POLLHUP | POLLRDHUP);
  EXPECT_EQ(GetSoError(fds[1].get()), 0);

  char buf[4] = {};
  EXPECT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(0));
}

TEST_P(UnixConnectionOrientedSocketTest, SoErrorClearedBeforeDrainingLocalBufferedData) {
  test_helper::ScopedSocketPair fds(GetParam());
  ASSERT_TRUE(fds);

  ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
  ASSERT_THAT(write(fds[0].get(), "B", 1), SyscallSucceedsWithValue(1));
  ASSERT_EQ(0, fds[0].reset());

  EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLERR | POLLHUP);
  EXPECT_EQ(GetSoError(fds[1].get()), ECONNRESET);
  EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLHUP);

  char buf[4] = {};
  ASSERT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(1));
  EXPECT_EQ(buf[0], 'B');
  EXPECT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(0));
}

TEST_P(UnixConnectionOrientedSocketTest, BlockingPollNotifiesPollErrOnPeerReset) {
  ExpectBlockingPollEventsOnPeerClose(GetParam(), /*with_unread_data=*/true,
                                      POLLERR | POLLHUP | POLLRDHUP);
}

TEST_P(UnixConnectionOrientedSocketTest, BlockingPollCleanCloseDoesNotNotifyPollErr) {
  ExpectBlockingPollEventsOnPeerClose(GetParam(), /*with_unread_data=*/false, POLLHUP | POLLRDHUP);
}

TEST(UnixSocket, StreamPeerResetDrainsBeforeErrorAndSendPreservesSoError) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
  ASSERT_THAT(write(fds[0].get(), "B", 1), SyscallSucceedsWithValue(1));
  ASSERT_EQ(0, fds[0].reset());

  // Sending on a stream socket fails with EPIPE without clearing the pending ECONNRESET, while an
  // explicit destination address still fails with EISCONN ahead of EPIPE.
  EXPECT_THAT(send(fds[1].get(), "x", 1, MSG_NOSIGNAL), SyscallFailsWithErrno(EPIPE));
  struct sockaddr_un dest = {};
  dest.sun_family = AF_UNIX;
  memcpy(dest.sun_path, "\0dest", 5);
  EXPECT_THAT(sendto(fds[1].get(), "x", 1, MSG_NOSIGNAL, reinterpret_cast<struct sockaddr*>(&dest),
                     static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + 5)),
              SyscallFailsWithErrno(EISCONN));
  EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLERR | POLLHUP);

  // Reading drains buffered data before surfacing ECONNRESET.
  char buf[4] = {};
  ASSERT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(1));
  EXPECT_EQ(buf[0], 'B');
  EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLERR | POLLHUP);

  ASSERT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT),
              SyscallFailsWithErrno(ECONNRESET));
  EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLHUP);
  EXPECT_EQ(GetSoError(fds[1].get()), 0);
  EXPECT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(0));
}

TEST(UnixSocket, SeqPacketPeerResetReportsErrorBeforeBufferedDataAndOnSend) {
  {
    test_helper::ScopedSocketPair fds(SOCK_SEQPACKET);
    ASSERT_TRUE(fds);

    ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
    ASSERT_THAT(write(fds[0].get(), "B", 1), SyscallSucceedsWithValue(1));
    ASSERT_EQ(0, fds[0].reset());

    // SOCK_SEQPACKET surfaces and clears ECONNRESET before dequeuing buffered messages.
    char buf[4] = {};
    ASSERT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT),
                SyscallFailsWithErrno(ECONNRESET));
    EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLHUP);
    EXPECT_EQ(GetSoError(fds[1].get()), 0);

    ASSERT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(1));
    EXPECT_EQ(buf[0], 'B');
    EXPECT_THAT(recv(fds[1].get(), buf, sizeof(buf), MSG_DONTWAIT), SyscallSucceedsWithValue(0));
  }

  {
    test_helper::ScopedSocketPair fds(SOCK_SEQPACKET);
    ASSERT_TRUE(fds);

    ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
    ASSERT_EQ(0, fds[0].reset());

    // SOCK_SEQPACKET also consumes and reports ECONNRESET on send before falling back to EPIPE.
    EXPECT_THAT(send(fds[1].get(), "x", 1, MSG_NOSIGNAL), SyscallFailsWithErrno(ECONNRESET));
    EXPECT_EQ(PollImmediate(fds[1].get(), 0), POLLHUP);
    EXPECT_EQ(GetSoError(fds[1].get()), 0);
    EXPECT_THAT(send(fds[1].get(), "x", 1, MSG_NOSIGNAL), SyscallFailsWithErrno(EPIPE));
  }
}

TEST(UnixSocket, DgramPeerCloseWithUnreadDataDoesNotSetPollErrOrSoError) {
  test_helper::ScopedSocketPair fds(SOCK_DGRAM);
  ASSERT_TRUE(fds);

  ASSERT_THAT(write(fds[1].get(), "A", 1), SyscallSucceedsWithValue(1));
  ASSERT_EQ(0, fds[0].reset());

  EXPECT_EQ(PollImmediate(fds[1].get(), POLLIN | POLLOUT | POLLRDHUP), POLLOUT);
  EXPECT_EQ(GetSoError(fds[1].get()), 0);
}

struct read_info_spec {
  unsigned char* mem;
  size_t length;
  size_t bytes_read;
  int fd;
};

void* reader(void* arg) {
  read_info_spec* read_info = reinterpret_cast<read_info_spec*>(arg);
  while (read_info->bytes_read < read_info->length) {
    size_t to_read = read_info->length - read_info->bytes_read;
    fflush(stdout);
    ssize_t bytes_read = read(read_info->fd, read_info->mem + read_info->bytes_read, to_read);
    EXPECT_LT(-1, bytes_read) << strerror(errno);
    if (bytes_read < 0) {
      return nullptr;
    }
    read_info->bytes_read += bytes_read;
  }
  return nullptr;
}

TEST(UnixSocket, BigWrite) {
  const size_t write_size = 300000;
  unsigned char* send_mem = new unsigned char[write_size];
  ASSERT_TRUE(send_mem != nullptr);

  for (size_t i = 0; i < write_size; i++) {
    send_mem[i] = 0xff & random();
  }

  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  read_info_spec read_info;
  read_info.mem = new unsigned char[write_size];
  bzero(read_info.mem, sizeof(unsigned char) * write_size);
  ASSERT_TRUE(read_info.mem != nullptr);
  read_info.length = write_size;
  read_info.fd = fds[1].get();
  read_info.bytes_read = 0;

  pthread_t read_thread;
  ASSERT_EQ(0, pthread_create(&read_thread, nullptr, reader, &read_info));
  size_t write_count = 0;
  while (write_count < write_size) {
    size_t to_send = write_size - write_count;
    ssize_t bytes_read = write(fds[0].get(), send_mem + write_count, to_send);
    ASSERT_LT(-1, bytes_read) << strerror(errno);
    write_count += bytes_read;
  }

  ASSERT_EQ(0, pthread_join(read_thread, nullptr)) << strerror(errno);

  ASSERT_EQ(write_count, read_info.bytes_read);
  ASSERT_EQ(0, memcmp(send_mem, read_info.mem, sizeof(unsigned char) * write_size));

  delete[] send_mem;
  delete[] read_info.mem;
}

TEST(UnixSocket, SeqPacket) {
  char* tmp = getenv("TEST_TMPDIR");
  auto socket_path =
      tmp == nullptr ? "/tmp/socktest_seqpacket" : std::string(tmp) + "/socktest_seqpacket";
  struct sockaddr_un sun;
  sun.sun_family = AF_UNIX;
  strcpy(sun.sun_path, socket_path.c_str());
  struct sockaddr* addr = reinterpret_cast<struct sockaddr*>(&sun);

  auto server = socket(AF_UNIX, SOCK_SEQPACKET, 0);
  ASSERT_GE(server, 0);
  ASSERT_EQ(bind(server, addr, sizeof(sun)), 0);
  ASSERT_EQ(listen(server, 1), 0);
  int pipes[2];
  ASSERT_EQ(pipe(pipes), 0);
  pid_t pid = fork();
  if (pid == 0) {
    // Child
    auto client = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    if (client < 0) {
      exit(1);
    }
    if (connect(client, addr, sizeof(sun)) < 0) {
      exit(1);
    }
    const char* message = "hello";
    if (send(client, message, strlen(message), 0) < 0) {
      exit(1);
    }
    char data;
    read(pipes[0], &data, 1);
    close(pipes[0]);
    close(client);
    exit(0);
  }

  // Parent
  auto accepted_fd = accept(server, nullptr, nullptr);
  ASSERT_GE(accepted_fd, 0);
  char byte = 0;
  write(accepted_fd, &byte, 1);

  char buf[1024];
  ssize_t bytes_read = recv(accepted_fd, buf, sizeof(buf), 0);
  ASSERT_EQ(bytes_read, 5);
  ASSERT_EQ(memcmp(buf, "hello", 5), 0);

  char buffer[256];
  struct iovec iov[1];
  iov[0].iov_base = buffer;
  iov[0].iov_len = sizeof(buffer);

  struct msghdr msg;
  memset(&msg, 0, sizeof(msg));
  msg.msg_iov = iov;
  msg.msg_iovlen = 1;
  ASSERT_EQ(write(pipes[1], buffer, 1), 1);
  int status;
  ASSERT_EQ(waitpid(pid, &status, 0), pid);
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0);
  // recvmsg should return ECONNRESET when the peer closes the connection
  // followed by 0 on the subsequent read.
  ssize_t n = recvmsg(accepted_fd, &msg, MSG_CMSG_CLOEXEC);
  ASSERT_EQ(errno, ECONNRESET);
  ASSERT_EQ(n, -1);
  n = recvmsg(accepted_fd, &msg, MSG_CMSG_CLOEXEC);
  ASSERT_EQ(n, 0);

  ASSERT_EQ(unlink(socket_path.c_str()), 0);
  ASSERT_EQ(close(accepted_fd), 0);
  ASSERT_EQ(close(server), 0);
  close(pipes[1]);
}

TEST(UnixSocket, ConnectZeroBacklog) {
  char* tmp = getenv("TEST_TMPDIR");
  auto socket_path =
      tmp == nullptr ? "/tmp/socktest_connect" : std::string(tmp) + "/socktest_connect";
  struct sockaddr_un sun;
  sun.sun_family = AF_UNIX;
  strcpy(sun.sun_path, socket_path.c_str());
  struct sockaddr* addr = reinterpret_cast<struct sockaddr*>(&sun);

  auto server = socket(AF_UNIX, SOCK_STREAM, 0);
  ASSERT_EQ(bind(server, addr, sizeof(sun)), 0);
  ASSERT_EQ(listen(server, 0), 0);

  auto client = socket(AF_UNIX, SOCK_STREAM, 0);
  ASSERT_GT(client, -1);
  ASSERT_EQ(connect(client, addr, sizeof(sun)), 0);

  ASSERT_EQ(unlink(socket_path.c_str()), 0);
  ASSERT_EQ(close(client), 0);
  ASSERT_EQ(close(server), 0);
}

// listen() accepts any backlog value: values above net.core.somaxconn are clamped, and negative
// values are treated as a large backlog.
TEST(UnixSocket, ListenExtremeBacklog) {
  for (int backlog : {std::numeric_limits<int>::max(), -1}) {
    SCOPED_TRACE(backlog);
    fbl::unique_fd server(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(server.is_valid()) << strerror(errno);
    // Autobind to an abstract address.
    sa_family_t family = AF_UNIX;
    ASSERT_THAT(bind(server.get(), reinterpret_cast<sockaddr*>(&family), sizeof(family)),
                SyscallSucceeds());
    ASSERT_THAT(listen(server.get(), backlog), SyscallSucceeds());

    sockaddr_un addr = {};
    socklen_t addr_len = sizeof(addr);
    ASSERT_THAT(getsockname(server.get(), reinterpret_cast<sockaddr*>(&addr), &addr_len),
                SyscallSucceeds());

    fbl::unique_fd client(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(client.is_valid()) << strerror(errno);
    ASSERT_THAT(connect(client.get(), reinterpret_cast<sockaddr*>(&addr), addr_len),
                SyscallSucceeds());
    fbl::unique_fd accepted(accept(server.get(), nullptr, nullptr));
    ASSERT_TRUE(accepted.is_valid()) << strerror(errno);
  }
}

TEST(UnixSocket, ConnectLargeSize) {
  struct sockaddr_un sun;
  sun.sun_family = AF_UNIX;
  strcpy(sun.sun_path, "/bogus/path/value");
  struct sockaddr* addr = reinterpret_cast<struct sockaddr*>(&sun);

  auto client = socket(AF_UNIX, SOCK_STREAM, 0);
  ASSERT_GT(client, -1);
  ASSERT_EQ(connect(client, addr, sizeof(struct sockaddr_un) + 1), -1);
  EXPECT_EQ(errno, EINVAL);
}

TEST(UnixSocket, ConnectFilesystemPathErrors) {
  test_helper::ScopedTempDir temp_dir;

  auto make_path_addr = [](const std::string& path, struct sockaddr_un& addr, socklen_t& len) {
    ASSERT_LT(path.size(), sizeof(addr.sun_path));
    addr = {};
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path.c_str(), path.size() + 1);
    len = static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + path.size() + 1);
  };

  auto make_abstract_addr = [](std::string_view name, struct sockaddr_un& addr, socklen_t& len) {
    ASSERT_LT(name.size(), sizeof(addr.sun_path) - 1);
    addr = {};
    addr.sun_family = AF_UNIX;
    addr.sun_path[0] = '\0';
    memcpy(addr.sun_path + 1, name.data(), name.size());
    len = static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + 1 + name.size());
  };

  auto connect_to = [](int type, const struct sockaddr_un& addr, socklen_t len) -> int {
    fbl::unique_fd client(socket(AF_UNIX, type, 0));
    EXPECT_TRUE(client.is_valid()) << strerror(errno);
    return connect(client.get(), reinterpret_cast<const struct sockaddr*>(&addr), len);
  };

  // Writable regular file (0666).
  std::string reg_rw_path = temp_dir.path() + "/reg_rw";
  {
    fbl::unique_fd fd(open(reg_rw_path.c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    ASSERT_THAT(fchmod(fd.get(), 0666), SyscallSucceeds());
  }

  // Read-only regular file (0444).
  std::string reg_ro_path = temp_dir.path() + "/reg_ro";
  {
    fbl::unique_fd fd(open(reg_ro_path.c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    ASSERT_THAT(fchmod(fd.get(), 0444), SyscallSucceeds());
  }

  // Bound-but-not-listening stream socket (0777).
  std::string bound_path = temp_dir.path() + "/bound";
  fbl::unique_fd bound_sock(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(bound_sock.is_valid()) << strerror(errno);
  {
    struct sockaddr_un addr;
    socklen_t len;
    ASSERT_NO_FATAL_FAILURE(make_path_addr(bound_path, addr, len));
    ASSERT_THAT(bind(bound_sock.get(), reinterpret_cast<const struct sockaddr*>(&addr), len),
                SyscallSucceeds());
    ASSERT_THAT(chmod(bound_path.c_str(), 0777), SyscallSucceeds());
  }

  // Bound-then-closed stream socket (0777).
  std::string closed_path = temp_dir.path() + "/closed";
  {
    fbl::unique_fd closed_sock(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(closed_sock.is_valid()) << strerror(errno);
    struct sockaddr_un addr;
    socklen_t len;
    ASSERT_NO_FATAL_FAILURE(make_path_addr(closed_path, addr, len));
    ASSERT_THAT(bind(closed_sock.get(), reinterpret_cast<const struct sockaddr*>(&addr), len),
                SyscallSucceeds());
    ASSERT_THAT(chmod(closed_path.c_str(), 0777), SyscallSucceeds());
  }

  // Listening stream socket (0777) and read-only listening stream socket (0444).
  std::string listen_path = temp_dir.path() + "/listen";
  fbl::unique_fd listen_sock(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(listen_sock.is_valid()) << strerror(errno);
  {
    struct sockaddr_un addr;
    socklen_t len;
    ASSERT_NO_FATAL_FAILURE(make_path_addr(listen_path, addr, len));
    ASSERT_THAT(bind(listen_sock.get(), reinterpret_cast<const struct sockaddr*>(&addr), len),
                SyscallSucceeds());
    ASSERT_THAT(listen(listen_sock.get(), 1), SyscallSucceeds());
    ASSERT_THAT(chmod(listen_path.c_str(), 0777), SyscallSucceeds());
  }

  std::string listen_ro_path = temp_dir.path() + "/listen_ro";
  fbl::unique_fd listen_ro_sock(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(listen_ro_sock.is_valid()) << strerror(errno);
  {
    struct sockaddr_un addr;
    socklen_t len;
    ASSERT_NO_FATAL_FAILURE(make_path_addr(listen_ro_path, addr, len));
    ASSERT_THAT(bind(listen_ro_sock.get(), reinterpret_cast<const struct sockaddr*>(&addr), len),
                SyscallSucceeds());
    ASSERT_THAT(listen(listen_ro_sock.get(), 1), SyscallSucceeds());
    ASSERT_THAT(chmod(listen_ro_path.c_str(), 0444), SyscallSucceeds());
  }

  // Symlink loop.
  std::string loop_a = temp_dir.path() + "/la";
  std::string loop_b = temp_dir.path() + "/lb";
  ASSERT_THAT(symlink(loop_b.c_str(), loop_a.c_str()), SyscallSucceeds());
  ASSERT_THAT(symlink(loop_a.c_str(), loop_b.c_str()), SyscallSucceeds());

  // Missing filesystem path and missing parent return ENOENT for both blocking and O_NONBLOCK.
  constexpr int kFilesystemSocketTypes[] = {
      SOCK_STREAM,
      SOCK_STREAM | SOCK_NONBLOCK,
      SOCK_SEQPACKET,
      SOCK_DGRAM,
  };
  for (int sock_type : kFilesystemSocketTypes) {
    SCOPED_TRACE(sock_type);
    struct sockaddr_un addr;
    socklen_t len;

    ASSERT_NO_FATAL_FAILURE(make_path_addr(temp_dir.path() + "/missing", addr, len));
    EXPECT_THAT(connect_to(sock_type, addr, len), SyscallFailsWithErrno(ENOENT));

    ASSERT_NO_FATAL_FAILURE(make_path_addr(temp_dir.path() + "/no_dir/sock", addr, len));
    EXPECT_THAT(connect_to(sock_type, addr, len), SyscallFailsWithErrno(ENOENT));

    ASSERT_NO_FATAL_FAILURE(make_path_addr(reg_rw_path + "/child", addr, len));
    EXPECT_THAT(connect_to(sock_type, addr, len), SyscallFailsWithErrno(ENOTDIR));

    ASSERT_NO_FATAL_FAILURE(make_path_addr(listen_path + "/", addr, len));
    EXPECT_THAT(connect_to(sock_type, addr, len), SyscallFailsWithErrno(ENOTDIR));

    ASSERT_NO_FATAL_FAILURE(make_path_addr(loop_a, addr, len));
    EXPECT_THAT(connect_to(sock_type, addr, len), SyscallFailsWithErrno(ELOOP));
  }

  // Missing abstract namespace socket returns ECONNREFUSED (blocking and O_NONBLOCK).
  std::string missing_abstract = fxl::StringPrintf("starnix_missing_abstract_%d", getpid());
  constexpr int kAbstractSocketTypes[] = {
      SOCK_STREAM,
      SOCK_STREAM | SOCK_NONBLOCK,
      SOCK_DGRAM,
  };
  for (int sock_type : kAbstractSocketTypes) {
    SCOPED_TRACE(sock_type);
    struct sockaddr_un addr;
    socklen_t len;
    ASSERT_NO_FATAL_FAILURE(make_abstract_addr(missing_abstract, addr, len));
    EXPECT_THAT(connect_to(sock_type, addr, len), SyscallFailsWithErrno(ECONNREFUSED));
  }

  // Existing writable non-socket file, non-listening socket, and closed socket return ECONNREFUSED.
  for (const std::string& path : {reg_rw_path, bound_path, closed_path}) {
    SCOPED_TRACE(path);
    struct sockaddr_un addr;
    socklen_t len;
    ASSERT_NO_FATAL_FAILURE(make_path_addr(path, addr, len));
    EXPECT_THAT(connect_to(SOCK_STREAM, addr, len), SyscallFailsWithErrno(ECONNREFUSED));
    EXPECT_THAT(connect_to(SOCK_STREAM | SOCK_NONBLOCK, addr, len),
                SyscallFailsWithErrno(ECONNREFUSED));
  }

  // Unconnected SOCK_DGRAM sendto() mirrors the same path error mapping.
  {
    fbl::unique_fd dgram(socket(AF_UNIX, SOCK_DGRAM, 0));
    ASSERT_TRUE(dgram.is_valid()) << strerror(errno);
    const char payload = 'x';
    struct sockaddr_un addr;
    socklen_t len;

    ASSERT_NO_FATAL_FAILURE(make_path_addr(temp_dir.path() + "/missing", addr, len));
    EXPECT_THAT(
        sendto(dgram.get(), &payload, 1, 0, reinterpret_cast<const struct sockaddr*>(&addr), len),
        SyscallFailsWithErrno(ENOENT));

    ASSERT_NO_FATAL_FAILURE(make_path_addr(reg_rw_path, addr, len));
    EXPECT_THAT(
        sendto(dgram.get(), &payload, 1, 0, reinterpret_cast<const struct sockaddr*>(&addr), len),
        SyscallFailsWithErrno(ECONNREFUSED));

    ASSERT_NO_FATAL_FAILURE(make_abstract_addr(missing_abstract, addr, len));
    EXPECT_THAT(
        sendto(dgram.get(), &payload, 1, 0, reinterpret_cast<const struct sockaddr*>(&addr), len),
        SyscallFailsWithErrno(ECONNREFUSED));
  }

  // Without CAP_DAC_OVERRIDE, Linux checks write permission before S_ISSOCK, so connecting to a
  // read-only regular file or read-only listening socket returns EACCES.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::DropAllCapabilities();
    struct sockaddr_un addr;
    socklen_t len;

    ASSERT_NO_FATAL_FAILURE(make_path_addr(reg_ro_path, addr, len));
    EXPECT_THAT(connect_to(SOCK_STREAM, addr, len), SyscallFailsWithErrno(EACCES));

    ASSERT_NO_FATAL_FAILURE(make_path_addr(listen_ro_path, addr, len));
    EXPECT_THAT(connect_to(SOCK_STREAM, addr, len), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(InetSocket, ConnectLargeSize) {
  struct sockaddr_in in;
  in.sin_family = AF_INET;
  struct sockaddr* addr = reinterpret_cast<struct sockaddr*>(&in);

  auto client = socket(AF_INET, SOCK_STREAM, 0);
  ASSERT_GT(client, -1);
  ASSERT_EQ(connect(client, addr, sizeof(struct sockaddr_storage) + 1), -1);
  EXPECT_EQ(errno, EINVAL);
}

class UnixSocketTest : public testing::Test {
  // SetUp() - make socket
 protected:
  void SetUp() override {
    char* tmp = getenv("TEST_TMPDIR");
    socket_path_ = tmp == nullptr ? "/tmp/socktest" : std::string(tmp) + "/socktest";
    struct sockaddr_un sun;
    sun.sun_family = AF_UNIX;
    strcpy(sun.sun_path, socket_path_.c_str());
    struct sockaddr* addr = reinterpret_cast<struct sockaddr*>(&sun);

    server_ = socket(AF_UNIX, SOCK_STREAM, 0);
    ASSERT_GT(server_, -1);
    ASSERT_EQ(bind(server_, addr, sizeof(sun)), 0);
    ASSERT_EQ(listen(server_, 1), 0);

    client_ = socket(AF_UNIX, SOCK_STREAM, 0);
    ASSERT_GT(client_, -1);
    ASSERT_EQ(connect(client_, addr, sizeof(sun)), 0);
  }

  void TearDown() override {
    ASSERT_EQ(unlink(socket_path_.c_str()), 0);
    ASSERT_EQ(close(client_), 0);
    ASSERT_EQ(close(server_), 0);
  }

  int client() const { return client_; }

 private:
  int client_ = 0;
  int server_ = 0;
  std::string socket_path_;
};

TEST_F(UnixSocketTest, ImmediatePeercredCheck) {
  struct ucred cred;
  socklen_t cred_size = sizeof(cred);
  ASSERT_EQ(getsockopt(client(), SOL_SOCKET, SO_PEERCRED, &cred, &cred_size), 0);
  ASSERT_NE(cred.pid, 0);
  ASSERT_EQ(cred.uid, getuid());
  ASSERT_EQ(cred.gid, getgid());
}

TEST(UnixSocket, SendZeroFds) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  char data[] = "a";
  struct iovec iov[] = {{
      .iov_base = data,
      .iov_len = 1,
  }};
  char buf[CMSG_SPACE(0)];
  struct msghdr msg = {
      .msg_iov = iov,
      .msg_iovlen = 1,
      .msg_control = buf,
      .msg_controllen = sizeof(buf),
  };
  *CMSG_FIRSTHDR(&msg) = (struct cmsghdr){
      .cmsg_len = CMSG_LEN(0),
      .cmsg_level = SOL_SOCKET,
      .cmsg_type = SCM_RIGHTS,
  };
  ASSERT_EQ(sendmsg(fds[0].get(), &msg, 0), 1);

  memset(data, 0, sizeof(data));
  memset(buf, 0, sizeof(buf));
  ASSERT_EQ(recvmsg(fds[1].get(), &msg, 0), 1);
  EXPECT_EQ(data[0], 'a');
  EXPECT_EQ(msg.msg_controllen, 0u);
  EXPECT_EQ(msg.msg_flags, 0);
}

#if defined(__NR_memfd_create)
TEST(UnixSocket, SendMemFd) {
  test_helper::ScopedSocketPair fds(SOCK_STREAM);
  ASSERT_TRUE(fds);

  int memfd = static_cast<int>(syscall(__NR_memfd_create, "test_memfd", 0));

  char data[] = "";
  struct iovec iov[] = {{
      .iov_base = data,
      .iov_len = 1,
  }};
  char buf[CMSG_SPACE(sizeof(int))];
  struct msghdr msg = {
      .msg_iov = iov,
      .msg_iovlen = 1,
      .msg_control = buf,
      .msg_controllen = sizeof(buf),
  };
  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
  *cmsg = (struct cmsghdr){
      .cmsg_len = CMSG_LEN(sizeof(int)),
      .cmsg_level = SOL_SOCKET,
      .cmsg_type = SCM_RIGHTS,
  };
  memmove(CMSG_DATA(cmsg), &memfd, sizeof(int));
  msg.msg_controllen = cmsg->cmsg_len;

  ASSERT_EQ(sendmsg(fds[0].get(), &msg, 0), 1);

  memset(data, 0, sizeof(data));
  memset(buf, 0, sizeof(buf));
  ASSERT_EQ(recvmsg(fds[1].get(), &msg, 0), 1);
  EXPECT_EQ(data[0], '\0');
  EXPECT_GT(msg.msg_controllen, 0u);
  EXPECT_EQ(msg.msg_flags, 0);
}
#endif  // defined(__NR_memfd_create)

TEST(UnixSocket, ScmRightsTruncation) {
  test_helper::ScopedSocketPair sv(SOCK_STREAM);
  ASSERT_TRUE(sv);

  constexpr int kSendFdCount = 4;
  fbl::unique_fd send_fds[kSendFdCount];
  for (int i = 0; i < kSendFdCount; i++) {
    int p[2];
    ASSERT_EQ(0, pipe(p));
    send_fds[i].reset(p[0]);
    close(p[1]);
  }

  char data = 'x';
  struct iovec iov = {.iov_base = &data, .iov_len = 1};
  char sendbuf[CMSG_SPACE(kSendFdCount * sizeof(int))];
  memset(sendbuf, 0, sizeof(sendbuf));
  struct msghdr send_msg = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = sendbuf,
      .msg_controllen = sizeof(sendbuf),
  };
  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&send_msg);
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_RIGHTS;
  cmsg->cmsg_len = CMSG_LEN(kSendFdCount * sizeof(int));
  int* cmsg_fds = reinterpret_cast<int*>(CMSG_DATA(cmsg));
  for (int i = 0; i < kSendFdCount; i++) {
    cmsg_fds[i] = send_fds[i].get();
  }
  ASSERT_THAT(sendmsg(sv[0].get(), &send_msg, 0), SyscallSucceedsWithValue(1));

  constexpr int kMaxNumberOfFileDescriptors = 1024;
  std::set<int> open_fds_before;
  for (int fd = 0; fd < kMaxNumberOfFileDescriptors; fd++) {
    if (fcntl(fd, F_GETFD) != -1) {
      open_fds_before.insert(fd);
    }
  }

  char recvbuf[CMSG_LEN(sizeof(int))];
  memset(recvbuf, 0, sizeof(recvbuf));
  char rdata = 0;
  struct iovec riov = {.iov_base = &rdata, .iov_len = 1};
  struct msghdr recv_msg = {
      .msg_iov = &riov,
      .msg_iovlen = 1,
      .msg_control = recvbuf,
      .msg_controllen = sizeof(recvbuf),
  };
  ASSERT_THAT(recvmsg(sv[1].get(), &recv_msg, 0), SyscallSucceedsWithValue(1));

  EXPECT_NE(0, recv_msg.msg_flags & MSG_CTRUNC);

  int new_fds = 0;
  for (int fd = 0; fd < kMaxNumberOfFileDescriptors; fd++) {
    if (fcntl(fd, F_GETFD) != -1 && !open_fds_before.count(fd)) {
      new_fds++;
      close(fd);
    }
  }

  int parsed_fds = 0;
  for (struct cmsghdr* c = CMSG_FIRSTHDR(&recv_msg); c; c = CMSG_NXTHDR(&recv_msg, c)) {
    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
      ASSERT_GE(c->cmsg_len, CMSG_LEN(0));
      parsed_fds = static_cast<int>((c->cmsg_len - CMSG_LEN(0)) / sizeof(int));
    }
  }

  EXPECT_EQ(1, parsed_fds);
  EXPECT_EQ(parsed_fds, new_fds);
}

class CmsgAlignmentTest : public testing::TestWithParam<int> {};

TEST_P(CmsgAlignmentTest, ScmRightsFollowedByCredentials) {
  const int num_fds = GetParam();

  test_helper::ScopedSocketPair sv(SOCK_STREAM);
  ASSERT_TRUE(sv);

  int one = 1;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  constexpr int kMaxFds = 3;
  ASSERT_LE(num_fds, kMaxFds);

  fbl::unique_fd pipes[kMaxFds];
  for (int i = 0; i < num_fds; i++) {
    int p[2];
    ASSERT_EQ(0, pipe(p));
    pipes[i].reset(p[0]);
    close(p[1]);
  }

  char payload = 'A';
  struct iovec iov = {.iov_base = &payload, .iov_len = 1};

  char sendbuf[CMSG_SPACE(kMaxFds * sizeof(int))];
  memset(sendbuf, 0, sizeof(sendbuf));
  struct msghdr send_msg = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = sendbuf,
      .msg_controllen = CMSG_SPACE(num_fds * sizeof(int)),
  };

  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&send_msg);
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_RIGHTS;
  cmsg->cmsg_len = CMSG_LEN(num_fds * sizeof(int));
  int* fds = reinterpret_cast<int*>(CMSG_DATA(cmsg));
  for (int i = 0; i < num_fds; i++) {
    fds[i] = pipes[i].get();
  }
  ASSERT_THAT(sendmsg(sv[0].get(), &send_msg, 0), SyscallSucceedsWithValue(1));

  char recvbuf[CMSG_SPACE(kMaxFds * sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))];
  memset(recvbuf, 0, sizeof(recvbuf));
  char rdata = 0;
  struct iovec riov = {.iov_base = &rdata, .iov_len = 1};
  struct msghdr recv_msg = {
      .msg_iov = &riov,
      .msg_iovlen = 1,
      .msg_control = recvbuf,
      .msg_controllen = sizeof(recvbuf),
  };
  ASSERT_THAT(recvmsg(sv[1].get(), &recv_msg, 0), SyscallSucceedsWithValue(1));

  EXPECT_EQ(recv_msg.msg_flags & MSG_CTRUNC, 0);

  int cmsg_count = 0;
  bool found_rights = false;
  bool found_creds = false;
  for (struct cmsghdr* c = CMSG_FIRSTHDR(&recv_msg); c; c = CMSG_NXTHDR(&recv_msg, c)) {
    cmsg_count++;
    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
      found_rights = true;
      ASSERT_GE(c->cmsg_len, CMSG_LEN(0));
      int received_fds = static_cast<int>((c->cmsg_len - CMSG_LEN(0)) / sizeof(int));
      ASSERT_EQ(received_fds, num_fds);
      const int* recv_fds = reinterpret_cast<const int*>(CMSG_DATA(c));
      for (int i = 0; i < received_fds; i++) {
        int recv_fd = recv_fds[i];
        EXPECT_GE(recv_fd, 0);
        close(recv_fd);
      }
    }
    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
      found_creds = true;
      EXPECT_EQ(c->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
      struct ucred cred;
      memcpy(&cred, CMSG_DATA(c), sizeof(cred));
      EXPECT_EQ(cred.pid, getpid());
      EXPECT_EQ(cred.uid, geteuid());
      EXPECT_EQ(cred.gid, getegid());
    }
  }

  EXPECT_EQ(cmsg_count, 2);
  EXPECT_TRUE(found_rights);
  EXPECT_TRUE(found_creds);
}

INSTANTIATE_TEST_SUITE_P(UnixSocket, CmsgAlignmentTest, testing::Values(1, 2, 3));

TEST(UnixSocket, StreamPasscredCoalescing) {
  test_helper::ScopedSocketPair sv(SOCK_STREAM);
  ASSERT_TRUE(sv);

  int one = 1;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  ASSERT_THAT(write(sv[0].get(), "ab", 2), SyscallSucceedsWithValue(2));
  ASSERT_THAT(write(sv[0].get(), "c", 1), SyscallSucceedsWithValue(1));

  pid_t child_pid = fork();
  ASSERT_GE(child_pid, 0);
  if (child_pid == 0) {
    if (write(sv[0].get(), "de", 2) != 2) {
      _exit(1);
    }
    _exit(0);
  }
  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0);

  auto recv_with_creds = [&](int flags, std::string* out_data,
                             std::optional<struct ucred>* out_cred) {
    char data[10] = {};
    struct iovec iov = {.iov_base = data, .iov_len = sizeof(data)};
    char cmsg_buf[CMSG_SPACE(sizeof(struct ucred))] = {};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };
    ssize_t n = recvmsg(sv[1].get(), &msg, flags);
    ASSERT_GE(n, 0) << strerror(errno);
    *out_data = std::string(data, static_cast<size_t>(n));
    *out_cred = std::nullopt;
    for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
      if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
        ASSERT_EQ(c->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
        struct ucred cred;
        memcpy(&cred, CMSG_DATA(c), sizeof(cred));
        *out_cred = cred;
      }
    }
  };

  // With SO_PASSCRED disabled on the receiver, all queued messages coalesce regardless of sender
  // credentials and no SCM_CREDENTIALS control message is returned.
  int zero = 0;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &zero, sizeof(zero)),
              SyscallSucceeds());
  std::string data;
  std::optional<struct ucred> cred;
  ASSERT_NO_FATAL_FAILURE(recv_with_creds(MSG_PEEK, &data, &cred));
  EXPECT_EQ(data, "abcde");
  EXPECT_FALSE(cred.has_value());

  // With SO_PASSCRED enabled on the receiver, only adjacent messages with matching credentials
  // coalesce.
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(recv_with_creds(MSG_PEEK, &data, &cred));
  EXPECT_EQ(data, "abc");
  ASSERT_TRUE(cred.has_value());
  EXPECT_EQ(cred->pid, getpid());
  EXPECT_EQ(cred->uid, getuid());
  EXPECT_EQ(cred->gid, getgid());

  ASSERT_NO_FATAL_FAILURE(recv_with_creds(0, &data, &cred));
  EXPECT_EQ(data, "abc");
  ASSERT_TRUE(cred.has_value());
  EXPECT_EQ(cred->pid, getpid());
  EXPECT_EQ(cred->uid, getuid());
  EXPECT_EQ(cred->gid, getgid());

  ASSERT_NO_FATAL_FAILURE(recv_with_creds(0, &data, &cred));
  EXPECT_EQ(data, "de");
  ASSERT_TRUE(cred.has_value());
  EXPECT_EQ(cred->pid, child_pid);
  EXPECT_EQ(cred->uid, getuid());
  EXPECT_EQ(cred->gid, getgid());
}

TEST(UnixSocket, StreamChunkedSendmsgRetainsCredentials) {
  test_helper::ScopedSocketPair sv(SOCK_STREAM);
  ASSERT_TRUE(sv);

  int sndbuf = 4096;
  ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf)),
              SyscallSucceeds());
  int actual_sndbuf = 0;
  socklen_t optlen = sizeof(actual_sndbuf);
  ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &actual_sndbuf, &optlen),
              SyscallSucceeds());
  ASSERT_GT(actual_sndbuf, 1024);

  int pipe_fds[2];
  ASSERT_THAT(pipe(pipe_fds), SyscallSucceeds());
  fbl::unique_fd pipe_read(pipe_fds[0]);
  fbl::unique_fd pipe_write(pipe_fds[1]);

  const size_t total_len = static_cast<size_t>(actual_sndbuf) * 2;

  std::thread sender([&] {
    std::vector<char> payload(total_len, 'x');
    struct iovec iov = {.iov_base = payload.data(), .iov_len = payload.size()};
    char cmsg_buf[CMSG_SPACE(sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))] = {};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };

    struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int));
    int fd_to_send = pipe_read.get();
    memcpy(CMSG_DATA(cmsg), &fd_to_send, sizeof(int));

    cmsg = CMSG_NXTHDR(&msg, cmsg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_CREDENTIALS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(struct ucred));
    struct ucred creds = {
        .pid = getpid(),
        .uid = getuid(),
        .gid = getgid(),
    };
    memcpy(CMSG_DATA(cmsg), &creds, sizeof(creds));

    EXPECT_THAT(sendmsg(sv[0].get(), &msg, 0), SyscallSucceedsWithValue(total_len));
  });
  auto cleanup = fit::defer([&] {
    sv[1].reset();
    if (sender.joinable()) {
      sender.join();
    }
  });

  // Read the first chunk while SO_PASSCRED is still disabled. Because the first chunk carries
  // SCM_RIGHTS, recvmsg stops at the end of the first chunk and frees its buffer space.
  size_t total_received = 0;
  int received_rights_fds = 0;
  {
    std::vector<char> buf(total_len);
    struct iovec iov = {.iov_base = buf.data(), .iov_len = buf.size()};
    char cmsg_buf[CMSG_SPACE(sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))] = {};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };
    ssize_t n = recvmsg(sv[1].get(), &msg, 0);
    ASSERT_GT(n, 0) << strerror(errno);
    ASSERT_LT(static_cast<size_t>(n), total_len);
    total_received += static_cast<size_t>(n);
    for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
      if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
        int count = static_cast<int>((c->cmsg_len - CMSG_LEN(0)) / sizeof(int));
        const int* fds = reinterpret_cast<const int*>(CMSG_DATA(c));
        for (int i = 0; i < count; ++i) {
          close(fds[i]);
          received_rights_fds++;
        }
      }
    }
  }
  EXPECT_EQ(received_rights_fds, 1);

  // Wait for the next chunk of the split sendmsg to be queued while SO_PASSCRED is still disabled.
  struct pollfd pfd = {.fd = sv[1].get(), .events = POLLIN};
  ASSERT_THAT(poll(&pfd, 1, -1), SyscallSucceedsWithValue(1));

  // Enable SO_PASSCRED on the receiver and read the remaining chunk(s). Each read must still carry
  // the explicit SCM_CREDENTIALS from the multi-chunk sendmsg and must not duplicate SCM_RIGHTS.
  int one = 1;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  while (total_received < total_len) {
    std::vector<char> buf(total_len - total_received);
    struct iovec iov = {.iov_base = buf.data(), .iov_len = buf.size()};
    char cmsg_buf[CMSG_SPACE(sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))] = {};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };
    ssize_t n = recvmsg(sv[1].get(), &msg, 0);
    ASSERT_GT(n, 0) << strerror(errno);
    total_received += static_cast<size_t>(n);

    std::optional<struct ucred> cred;
    for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
      EXPECT_FALSE(c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS);
      if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
        ASSERT_EQ(c->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
        struct ucred received_cred;
        memcpy(&received_cred, CMSG_DATA(c), sizeof(received_cred));
        cred = received_cred;
      }
    }
    ASSERT_TRUE(cred.has_value());
    EXPECT_EQ(cred->pid, getpid());
    EXPECT_EQ(cred->uid, getuid());
    EXPECT_EQ(cred->gid, getgid());
  }

  sender.join();
}

TEST(UnixSocket, StreamChunkedWriteDoesNotLeakImplicitCredentials) {
  test_helper::ScopedSocketPair sv(SOCK_STREAM);
  ASSERT_TRUE(sv);

  int sndbuf = 4096;
  ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf)),
              SyscallSucceeds());
  int actual_sndbuf = 0;
  socklen_t optlen = sizeof(actual_sndbuf);
  ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &actual_sndbuf, &optlen),
              SyscallSucceeds());
  ASSERT_GT(actual_sndbuf, 1024);

  const size_t total_len = static_cast<size_t>(actual_sndbuf) + 1024;
  std::vector<char> buf(total_len, 'a');
  ssize_t fill_len = send(sv[0].get(), buf.data(), buf.size(), MSG_DONTWAIT);
  ASSERT_GT(fill_len, 0) << strerror(errno);
  ASSERT_LT(static_cast<size_t>(fill_len), total_len);
  EXPECT_THAT(send(sv[0].get(), "x", 1, MSG_DONTWAIT), SyscallFailsWithErrno(EAGAIN));
  ASSERT_THAT(recv(sv[1].get(), buf.data(), static_cast<size_t>(fill_len), MSG_WAITALL),
              SyscallSucceedsWithValue(fill_len));

  int one = 1;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  std::thread sender([&] {
    std::vector<char> payload(total_len, 'y');
    EXPECT_THAT(write(sv[0].get(), payload.data(), payload.size()),
                SyscallSucceedsWithValue(total_len));
  });
  auto cleanup = fit::defer([&] {
    sv[1].reset();
    if (sender.joinable()) {
      sender.join();
    }
  });

  // Wait for the initial buffer fill to be queued while SO_PASSCRED is enabled. On Linux, the
  // initial fill may be split across multiple skbs and wake poll() after the first skb before the
  // send buffer is full.
  struct pollfd pfd = {.fd = sv[1].get(), .events = POLLIN};
  ASSERT_THAT(poll(&pfd, 1, -1), SyscallSucceedsWithValue(1));
  while (true) {
    int queued = 0;
    ASSERT_THAT(ioctl(sv[1].get(), FIONREAD, &queued), SyscallSucceeds());
    if (queued >= fill_len) {
      ASSERT_EQ(queued, fill_len);
      break;
    }
    usleep(1000);
  }

  // Disable SO_PASSCRED before draining the initial buffer fill so the remaining bytes are queued
  // while SO_PASSCRED is disabled. Read only `fill_len` bytes so that if the sender wakes up and
  // queues the trailing chunk before recv() returns, recv() does not coalesce the trailing chunk.
  int zero = 0;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &zero, sizeof(zero)),
              SyscallSucceeds());

  ssize_t first_read = recv(sv[1].get(), buf.data(), static_cast<size_t>(fill_len), MSG_WAITALL);
  ASSERT_EQ(first_read, fill_len) << strerror(errno);

  sender.join();

  // Re-enable SO_PASSCRED and read the second chunk. Because the second chunk was queued while
  // SO_PASSCRED was disabled and without explicit SCM_CREDENTIALS, it must carry unknown_creds.
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  const size_t remaining = total_len - static_cast<size_t>(first_read);
  struct iovec iov = {.iov_base = buf.data(), .iov_len = buf.size()};
  char cmsg_buf[CMSG_SPACE(sizeof(struct ucred))] = {};
  struct msghdr msg = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = cmsg_buf,
      .msg_controllen = sizeof(cmsg_buf),
  };
  ASSERT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(remaining));

  std::optional<struct ucred> cred;
  for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
      ASSERT_EQ(c->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
      struct ucred received_cred;
      memcpy(&received_cred, CMSG_DATA(c), sizeof(received_cred));
      cred = received_cred;
    }
  }
  ASSERT_TRUE(cred.has_value());
  EXPECT_EQ(cred->pid, 0);
  EXPECT_EQ(cred->uid, static_cast<uid_t>(65534));
  EXPECT_EQ(cred->gid, static_cast<gid_t>(65534));
}

TEST(UnixSocket, FailedListenDoesNotCorruptPeercred) {
  // 1. Failed listen() on an unbound socket must leave SO_PEERCRED at {0, -1, -1}.
  fbl::unique_fd unbound(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(unbound.is_valid()) << strerror(errno);
  EXPECT_THAT(listen(unbound.get(), 5), SyscallFailsWithErrno(EINVAL));

  struct ucred cred = {};
  socklen_t cred_len = sizeof(cred);
  ASSERT_THAT(getsockopt(unbound.get(), SOL_SOCKET, SO_PEERCRED, &cred, &cred_len),
              SyscallSucceeds());
  EXPECT_EQ(cred.pid, 0);
  EXPECT_EQ(cred.uid, static_cast<uid_t>(-1));
  EXPECT_EQ(cred.gid, static_cast<gid_t>(-1));

  // 2. Failed listen() on a connected socket from another process must not overwrite SO_PEERCRED.
  test_helper::ScopedSocketPair sv(SOCK_STREAM);
  ASSERT_TRUE(sv);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess(
      [&] { EXPECT_THAT(listen(sv[0].get(), 5), SyscallFailsWithErrno(EINVAL)); });
  ASSERT_TRUE(helper.WaitForChildren());

  for (const auto& fd : sv) {
    cred = {};
    cred_len = sizeof(cred);
    ASSERT_THAT(getsockopt(fd.get(), SOL_SOCKET, SO_PEERCRED, &cred, &cred_len), SyscallSucceeds());
    EXPECT_EQ(cred.pid, getpid());
    EXPECT_EQ(cred.uid, getuid());
    EXPECT_EQ(cred.gid, getgid());
  }
}

// Returns true if an LSM that may report peer labels via `SO_PEERSEC` is enabled.
bool HasPeerLabelingLsm() {
  std::ifstream lsm_file("/sys/kernel/security/lsm");
  std::string lsms;
  if (!std::getline(lsm_file, lsms)) {
    return false;
  }
  lsms = "," + lsms + ",";
  for (const char* lsm : {",selinux,", ",apparmor,", ",smack,"}) {
    if (lsms.find(lsm) != std::string::npos) {
      return true;
    }
  }
  return false;
}

// If no LSM provides peer labels then Linux fails `SO_PEERSEC` with `ENOPROTOOPT`, rather than
// reporting an empty label.
TEST(UnixSocket, PeerSecWithoutLsm) {
  if (HasPeerLabelingLsm()) {
    GTEST_SKIP() << "Requires that no LSM provides peer labels.";
  }

  for (int type : {SOCK_STREAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(fxl::StringPrintf("type: %d", type));
    test_helper::ScopedSocketPair sv(type);
    ASSERT_TRUE(sv);

    for (const auto& fd : sv) {
      char label[256] = {};
      socklen_t label_len = sizeof(label);
      EXPECT_THAT(getsockopt(fd.get(), SOL_SOCKET, SO_PEERSEC, label, &label_len),
                  SyscallFailsWithErrno(ENOPROTOOPT));
    }
  }
}

TEST(UnixSocket, MultipleCredentialsCmsgsDeduplicated) {
  for (int sock_type : {SOCK_STREAM, SOCK_DGRAM}) {
    test_helper::ScopedSocketPair sv(sock_type);
    ASSERT_TRUE(sv);

    auto send_two_creds = [&]() {
      char payload = 'a';
      struct iovec iov = {.iov_base = &payload, .iov_len = 1};
      char cmsg_buf[2 * CMSG_SPACE(sizeof(struct ucred))] = {};
      struct msghdr msg = {
          .msg_iov = &iov,
          .msg_iovlen = 1,
          .msg_control = cmsg_buf,
          .msg_controllen = sizeof(cmsg_buf),
      };
      struct ucred creds = {
          .pid = getpid(),
          .uid = getuid(),
          .gid = getgid(),
      };

      struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
      cmsg->cmsg_level = SOL_SOCKET;
      cmsg->cmsg_type = SCM_CREDENTIALS;
      cmsg->cmsg_len = CMSG_LEN(sizeof(struct ucred));
      memcpy(CMSG_DATA(cmsg), &creds, sizeof(creds));

      cmsg = CMSG_NXTHDR(&msg, cmsg);
      cmsg->cmsg_level = SOL_SOCKET;
      cmsg->cmsg_type = SCM_CREDENTIALS;
      cmsg->cmsg_len = CMSG_LEN(sizeof(struct ucred));
      memcpy(CMSG_DATA(cmsg), &creds, sizeof(creds));

      ASSERT_THAT(sendmsg(sv[0].get(), &msg, 0), SyscallSucceedsWithValue(1));
    };

    auto recv_cred_count = [&]() -> int {
      char rbuf = 0;
      struct iovec iov = {.iov_base = &rbuf, .iov_len = 1};
      char cmsg_buf[2 * CMSG_SPACE(sizeof(struct ucred))] = {};
      struct msghdr msg = {
          .msg_iov = &iov,
          .msg_iovlen = 1,
          .msg_control = cmsg_buf,
          .msg_controllen = sizeof(cmsg_buf),
      };
      EXPECT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(1));
      int count = 0;
      for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
        if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
          count++;
        }
      }
      return count;
    };

    // With SO_PASSCRED disabled on the receiver, no SCM_CREDENTIALS should be delivered.
    ASSERT_NO_FATAL_FAILURE(send_two_creds());
    EXPECT_EQ(recv_cred_count(), 0);

    // With SO_PASSCRED enabled on the receiver, exactly one SCM_CREDENTIALS should be delivered.
    int one = 1;
    ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
                SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(send_two_creds());
    EXPECT_EQ(recv_cred_count(), 1);
  }
}

TEST(UnixSocket, WriteBeforeAcceptPreservesCredentials) {
  fbl::unique_fd listener(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(listener.is_valid()) << strerror(errno);

  struct sockaddr_un addr = {};
  addr.sun_family = AF_UNIX;
  // Bind to a unique abstract socket address.
  std::string abstract_name = fxl::StringPrintf("pre_accept_passcred_%d", getpid());
  memcpy(addr.sun_path + 1, abstract_name.data(), abstract_name.size());
  socklen_t addr_len =
      static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + 1 + abstract_name.size());
  ASSERT_THAT(bind(listener.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(listener.get(), 5), SyscallSucceeds());

  fbl::unique_fd client(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(client.is_valid()) << strerror(errno);
  ASSERT_THAT(connect(client.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());

  // Write to the client socket BEFORE the server calls accept() or enables SO_PASSCRED.
  ASSERT_THAT(write(client.get(), "hi", 2), SyscallSucceedsWithValue(2));

  fbl::unique_fd accepted(accept(listener.get(), nullptr, nullptr));
  ASSERT_TRUE(accepted.is_valid()) << strerror(errno);

  int one = 1;
  ASSERT_THAT(setsockopt(accepted.get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  char rbuf[4] = {};
  struct iovec iov = {.iov_base = rbuf, .iov_len = sizeof(rbuf)};
  char cmsg_buf[CMSG_SPACE(sizeof(struct ucred))] = {};
  struct msghdr msg = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = cmsg_buf,
      .msg_controllen = sizeof(cmsg_buf),
  };
  ASSERT_THAT(recvmsg(accepted.get(), &msg, 0), SyscallSucceedsWithValue(2));
  EXPECT_EQ(std::string(rbuf, 2), "hi");

  std::optional<struct ucred> cred;
  for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
      ASSERT_EQ(c->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
      struct ucred received_cred;
      memcpy(&received_cred, CMSG_DATA(c), sizeof(received_cred));
      cred = received_cred;
    }
  }
  ASSERT_TRUE(cred.has_value());
  EXPECT_EQ(cred->pid, getpid());
  EXPECT_EQ(cred->uid, getuid());
  EXPECT_EQ(cred->gid, getgid());
}

TEST(UnixSocket, SeqPacketPasscredNoCredsOnEof) {
  auto expect_eof_without_creds = [](int fd, int flags) {
    char rbuf[16] = {};
    struct iovec iov = {.iov_base = rbuf, .iov_len = sizeof(rbuf)};
    char cmsg_buf[CMSG_SPACE(sizeof(struct ucred))] = {};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };
    ASSERT_THAT(recvmsg(fd, &msg, flags), SyscallSucceedsWithValue(0));
    EXPECT_EQ(msg.msg_controllen, 0u);
    EXPECT_EQ(CMSG_FIRSTHDR(&msg), nullptr);
  };

  // Case 1: Peer closes immediately with SO_PASSCRED enabled on the receiver.
  {
    test_helper::ScopedSocketPair sv(SOCK_SEQPACKET);
    ASSERT_TRUE(sv);
    int one = 1;
    ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
                SyscallSucceeds());
    sv[0].reset();

    ASSERT_NO_FATAL_FAILURE(expect_eof_without_creds(sv[1].get(), MSG_PEEK));
    ASSERT_NO_FATAL_FAILURE(expect_eof_without_creds(sv[1].get(), 0));
  }

  // Case 2: Peer sends one message then closes; the data message carries SCM_CREDENTIALS, while
  // the subsequent EOF read returns 0 with msg_controllen == 0.
  {
    test_helper::ScopedSocketPair sv(SOCK_SEQPACKET);
    ASSERT_TRUE(sv);
    int one = 1;
    ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
                SyscallSucceeds());
    ASSERT_THAT(send(sv[0].get(), "x", 1, 0), SyscallSucceedsWithValue(1));
    sv[0].reset();

    char rbuf[16] = {};
    struct iovec iov = {.iov_base = rbuf, .iov_len = sizeof(rbuf)};
    char cmsg_buf[CMSG_SPACE(sizeof(struct ucred))] = {};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };
    ASSERT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(1));
    EXPECT_EQ(rbuf[0], 'x');

    struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
    ASSERT_NE(cmsg, nullptr);
    EXPECT_EQ(cmsg->cmsg_level, SOL_SOCKET);
    EXPECT_EQ(cmsg->cmsg_type, SCM_CREDENTIALS);
    ASSERT_EQ(cmsg->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
    struct ucred cred = {};
    memcpy(&cred, CMSG_DATA(cmsg), sizeof(cred));
    EXPECT_EQ(cred.pid, getpid());
    EXPECT_EQ(cred.uid, getuid());
    EXPECT_EQ(cred.gid, getgid());

    ASSERT_NO_FATAL_FAILURE(expect_eof_without_creds(sv[1].get(), 0));
  }

  // Case 3: Peer calls shutdown(SHUT_WR) with SO_PASSCRED enabled on the receiver.
  {
    test_helper::ScopedSocketPair sv(SOCK_SEQPACKET);
    ASSERT_TRUE(sv);
    int one = 1;
    ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
                SyscallSucceeds());
    ASSERT_THAT(shutdown(sv[0].get(), SHUT_WR), SyscallSucceeds());

    ASSERT_NO_FATAL_FAILURE(expect_eof_without_creds(sv[1].get(), 0));
  }
}

TEST(UnixSocket, StreamWaitAllPasscred) {
  test_helper::ScopedSocketPair sv(SOCK_STREAM);
  ASSERT_TRUE(sv);

  int sndbuf = 4096;
  ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf)),
              SyscallSucceeds());
  int actual_sndbuf = 0;
  socklen_t optlen = sizeof(actual_sndbuf);
  ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &actual_sndbuf, &optlen),
              SyscallSucceeds());
  ASSERT_GT(actual_sndbuf, 1024);

  int one = 1;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  // 1. MSG_WAITALL across multiple writes with the same credentials must coalesce the data and
  // emit only a single SCM_CREDENTIALS control message. Fill the send buffer first so the second
  // writer blocks on POLLOUT until recvmsg consumes the initial chunk.
  std::vector<char> fill_buf(actual_sndbuf, 'a');
  ssize_t fill_len = send(sv[0].get(), fill_buf.data(), fill_buf.size(), MSG_DONTWAIT);
  ASSERT_GT(fill_len, 0) << strerror(errno);
  EXPECT_THAT(send(sv[0].get(), "x", 1, MSG_DONTWAIT), SyscallFailsWithErrno(EAGAIN));

  std::thread delayed_writer(
      [&] { EXPECT_THAT(write(sv[0].get(), "cd", 2), SyscallSucceedsWithValue(2)); });
  auto cleanup_writer = fit::defer([&] {
    sv[1].reset();
    if (delayed_writer.joinable()) {
      delayed_writer.join();
    }
  });

  std::vector<char> rbuf(static_cast<size_t>(fill_len) + 2, 0);
  struct iovec iov = {.iov_base = rbuf.data(), .iov_len = rbuf.size()};
  char cmsg_buf[2 * CMSG_SPACE(sizeof(struct ucred))] = {};
  struct msghdr msg = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = cmsg_buf,
      .msg_controllen = sizeof(cmsg_buf),
  };
  ASSERT_THAT(recvmsg(sv[1].get(), &msg, MSG_WAITALL), SyscallSucceedsWithValue(rbuf.size()));
  delayed_writer.join();
  cleanup_writer.cancel();
  EXPECT_EQ(rbuf[rbuf.size() - 2], 'c');
  EXPECT_EQ(rbuf[rbuf.size() - 1], 'd');

  int cred_count = 0;
  for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
      cred_count++;
    }
  }
  EXPECT_EQ(cred_count, 1);

  // 2. MSG_WAITALL must stop at a credential boundary when messages with differing credentials are
  // already queued.
  ASSERT_THAT(write(sv[0].get(), "ef", 2), SyscallSucceedsWithValue(2));
  pid_t child_pid = fork();
  ASSERT_GE(child_pid, 0);
  if (child_pid == 0) {
    if (write(sv[0].get(), "gh", 2) != 2) {
      _exit(1);
    }
    _exit(0);
  }
  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0);

  char small_buf[4] = {};
  iov = {.iov_base = small_buf, .iov_len = sizeof(small_buf)};
  memset(cmsg_buf, 0, sizeof(cmsg_buf));
  msg.msg_controllen = sizeof(cmsg_buf);
  ASSERT_THAT(recvmsg(sv[1].get(), &msg, MSG_WAITALL), SyscallSucceedsWithValue(2));
  EXPECT_EQ(std::string(small_buf, 2), "ef");

  memset(small_buf, 0, sizeof(small_buf));
  memset(cmsg_buf, 0, sizeof(cmsg_buf));
  msg.msg_controllen = sizeof(cmsg_buf);
  ASSERT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(2));
  EXPECT_EQ(std::string(small_buf, 2), "gh");

  // 3. MSG_WAITALL must also stop when a message with differing credentials arrives while recvmsg
  // is blocked waiting for additional bytes after reading an initial message.
  fill_len = send(sv[0].get(), fill_buf.data(), fill_buf.size(), MSG_DONTWAIT);
  ASSERT_GT(fill_len, 0) << strerror(errno);
  EXPECT_THAT(send(sv[0].get(), "x", 1, MSG_DONTWAIT), SyscallFailsWithErrno(EAGAIN));

  child_pid = fork();
  ASSERT_GE(child_pid, 0);
  if (child_pid == 0) {
    if (write(sv[0].get(), "kl", 2) != 2) {
      _exit(1);
    }
    _exit(0);
  }
  auto cleanup_child = fit::defer([&] {
    sv[1].reset();
    if (child_pid > 0) {
      int child_status = 0;
      waitpid(child_pid, &child_status, 0);
    }
  });

  rbuf.assign(static_cast<size_t>(fill_len) + 2, 0);
  iov = {.iov_base = rbuf.data(), .iov_len = rbuf.size()};
  memset(cmsg_buf, 0, sizeof(cmsg_buf));
  msg.msg_controllen = sizeof(cmsg_buf);
  ASSERT_THAT(recvmsg(sv[1].get(), &msg, MSG_WAITALL), SyscallSucceedsWithValue(fill_len));

  status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  child_pid = -1;
  cleanup_child.cancel();
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0);

  memset(small_buf, 0, sizeof(small_buf));
  iov = {.iov_base = small_buf, .iov_len = sizeof(small_buf)};
  memset(cmsg_buf, 0, sizeof(cmsg_buf));
  msg.msg_controllen = sizeof(cmsg_buf);
  ASSERT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(2));
  EXPECT_EQ(std::string(small_buf, 2), "kl");
}

TEST(UnixSocket, DatagramBlockingSendmsgRetainsCredentials) {
  test_helper::ScopedSocketPair sv(SOCK_DGRAM);
  ASSERT_TRUE(sv);

  int sndbuf = 4096;
  ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf)),
              SyscallSucceeds());

  // Fill the socket buffer while SO_PASSCRED is disabled so the filler datagrams carry no
  // credentials. Use 1024-byte datagrams rather than a single SO_SNDBUF-sized datagram because
  // Linux charges sk_buff overhead against SO_SNDBUF and rejects an SO_SNDBUF-sized datagram with
  // EMSGSIZE.
  std::vector<char> filler(1024, 'f');
  size_t filler_count = 0;
  while (true) {
    ssize_t res = send(sv[0].get(), filler.data(), filler.size(), MSG_DONTWAIT);
    if (res == -1) {
      ASSERT_EQ(errno, EAGAIN) << strerror(errno);
      break;
    }
    ASSERT_EQ(res, static_cast<ssize_t>(filler.size()));
    filler_count++;
  }
  ASSERT_GT(filler_count, 0u);

  // Spawn a sender thread that sends a datagram with explicit SCM_CREDENTIALS while SO_PASSCRED is
  // still disabled on both ends. Its initial write attempt inside sendmsg will hit EAGAIN on the
  // full buffer and block until the filler datagrams are drained.
  std::thread sender([&] {
    char payload = 'z';
    struct iovec iov = {.iov_base = &payload, .iov_len = 1};
    char cmsg_buf[CMSG_SPACE(sizeof(struct ucred))] = {};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };
    struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_CREDENTIALS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(struct ucred));
    struct ucred creds = {
        .pid = getpid(),
        .uid = getuid(),
        .gid = getgid(),
    };
    memcpy(CMSG_DATA(cmsg), &creds, sizeof(creds));

    EXPECT_THAT(sendmsg(sv[0].get(), &msg, 0), SyscallSucceedsWithValue(1));
  });
  auto cleanup = fit::defer([&] {
    sv[1].reset();
    if (sender.joinable()) {
      sender.join();
    }
  });

  // Allow the sender thread to enter sendmsg and block on EAGAIN, then drain the filler datagrams.
  usleep(20000);
  std::vector<char> drain_buf(filler.size());
  for (size_t i = 0; i < filler_count; ++i) {
    ASSERT_THAT(recv(sv[1].get(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(filler.size()));
  }
  sender.join();

  // Enable SO_PASSCRED on the receiver after the second datagram has been queued. Because the
  // explicit SCM_CREDENTIALS cmsg must be preserved across the EAGAIN retry in sendmsg, the
  // receiver must observe the sender's credentials rather than unknown_creds.
  int one = 1;
  ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  char rbuf = 0;
  struct iovec iov = {.iov_base = &rbuf, .iov_len = 1};
  char cmsg_buf[2 * CMSG_SPACE(sizeof(struct ucred))] = {};
  struct msghdr msg = {
      .msg_iov = &iov,
      .msg_iovlen = 1,
      .msg_control = cmsg_buf,
      .msg_controllen = sizeof(cmsg_buf),
  };
  ASSERT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(rbuf, 'z');

  int cred_count = 0;
  std::optional<struct ucred> cred;
  for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
      ASSERT_EQ(c->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
      struct ucred received_cred;
      memcpy(&received_cred, CMSG_DATA(c), sizeof(received_cred));
      cred = received_cred;
      cred_count++;
    }
  }
  EXPECT_EQ(cred_count, 1);
  ASSERT_TRUE(cred.has_value());
  EXPECT_EQ(cred->pid, getpid());
  EXPECT_EQ(cred->uid, getuid());
  EXPECT_EQ(cred->gid, getgid());
}

socklen_t MakeAbstractUnixAddr(const std::string& name, struct sockaddr_un* addr) {
  memset(addr, 0, sizeof(*addr));
  addr->sun_family = AF_UNIX;
  addr->sun_path[0] = '\0';
  EXPECT_LT(name.size(), sizeof(addr->sun_path));
  size_t copy_len = std::min(name.size(), sizeof(addr->sun_path) - 1);
  memcpy(addr->sun_path + 1, name.data(), copy_len);
  return static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + 1 + copy_len);
}

size_t FillUnixDgramQueue(int fd, const struct sockaddr_un* addr, socklen_t addr_len) {
  std::vector<char> filler(1024, 'f');
  size_t count = 0;
  while (true) {
    ssize_t res = addr ? sendto(fd, filler.data(), filler.size(), MSG_DONTWAIT,
                                reinterpret_cast<const struct sockaddr*>(addr), addr_len)
                       : send(fd, filler.data(), filler.size(), MSG_DONTWAIT);
    if (res == -1) {
      EXPECT_EQ(errno, EAGAIN) << strerror(errno);
      break;
    }
    EXPECT_EQ(res, static_cast<ssize_t>(filler.size()));
    count++;
  }
  return count;
}

void WaitForThreadToSleep(const std::atomic<pid_t>& tid) {
  pid_t target_tid = 0;
  while ((target_tid = tid.load()) == 0) {
    sched_yield();
  }
  EXPECT_TRUE(test_helper::WaitForTaskState(getpid(), target_tid,
                                            [](std::string_view s) { return s == "S"; }));
}

fbl::unique_fd BindAbstractUnixDgramServer(const std::string& name, int buf_size,
                                           struct sockaddr_un* addr, socklen_t* addr_len) {
  fbl::unique_fd server(socket(AF_UNIX, SOCK_DGRAM, 0));
  EXPECT_TRUE(server) << strerror(errno);
  if (!server) {
    return {};
  }
  int res = setsockopt(server.get(), SOL_SOCKET, SO_RCVBUF, &buf_size, sizeof(buf_size));
  EXPECT_THAT(res, SyscallSucceeds());
  if (res != 0) {
    return {};
  }
  *addr_len = MakeAbstractUnixAddr(name, addr);
  res = bind(server.get(), reinterpret_cast<struct sockaddr*>(addr), *addr_len);
  EXPECT_THAT(res, SyscallSucceeds());
  if (res != 0) {
    return {};
  }
  return server;
}

TEST(UnixSocket, DatagramConnectedBlockingSendWakesOnDrain) {
  int buf_size = 4096;
  struct sockaddr_un addr = {};
  socklen_t addr_len = 0;
  fbl::unique_fd server = BindAbstractUnixDgramServer(
      fxl::StringPrintf("dgram_connected_send_drain_%d", getpid()), buf_size, &addr, &addr_len);
  ASSERT_TRUE(server);

  fbl::unique_fd client1(socket(AF_UNIX, SOCK_DGRAM, 0));
  fbl::unique_fd client2(socket(AF_UNIX, SOCK_DGRAM, 0));
  ASSERT_TRUE(client1) << strerror(errno);
  ASSERT_TRUE(client2) << strerror(errno);
  ASSERT_THAT(connect(client1.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());
  ASSERT_THAT(connect(client2.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());
  ASSERT_THAT(setsockopt(client1.get(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
              SyscallSucceeds());
  ASSERT_THAT(setsockopt(client2.get(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
              SyscallSucceeds());

  size_t filler_count =
      FillUnixDgramQueue(client1.get(), nullptr, 0) + FillUnixDgramQueue(client2.get(), nullptr, 0);
  ASSERT_GT(filler_count, 0u);

  std::atomic<pid_t> sender1_tid{0};
  std::atomic<pid_t> sender2_tid{0};
  std::thread sender1([&] {
    sender1_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char payload = '1';
    EXPECT_THAT(write(client1.get(), &payload, 1), SyscallSucceedsWithValue(1));
  });
  std::thread sender2([&] {
    sender2_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char payload = '2';
    EXPECT_THAT(send(client2.get(), &payload, 1, 0), SyscallSucceedsWithValue(1));
  });
  auto cleanup = fit::defer([&] {
    server.reset();
    if (sender1.joinable()) {
      sender1.join();
    }
    if (sender2.joinable()) {
      sender2.join();
    }
  });

  WaitForThreadToSleep(sender1_tid);
  WaitForThreadToSleep(sender2_tid);
  std::vector<char> drain_buf(1024);
  for (size_t i = 0; i < filler_count; ++i) {
    ASSERT_THAT(recv(server.get(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(1024));
  }
  sender1.join();
  sender2.join();

  char r1 = 0;
  char r2 = 0;
  ASSERT_THAT(recv(server.get(), &r1, 1, 0), SyscallSucceedsWithValue(1));
  ASSERT_THAT(recv(server.get(), &r2, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_TRUE((r1 == '1' && r2 == '2') || (r1 == '2' && r2 == '1'));
}

TEST(UnixSocket, DatagramConnectedPollAndEpollPolloutWakeOnDrain) {
  int buf_size = 4096;
  struct sockaddr_un addr = {};
  socklen_t addr_len = 0;
  fbl::unique_fd server = BindAbstractUnixDgramServer(
      fxl::StringPrintf("dgram_connected_pollout_drain_%d", getpid()), buf_size, &addr, &addr_len);
  ASSERT_TRUE(server);

  fbl::unique_fd client(socket(AF_UNIX, SOCK_DGRAM, 0));
  ASSERT_TRUE(client) << strerror(errno);
  ASSERT_THAT(connect(client.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());
  ASSERT_THAT(setsockopt(client.get(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
              SyscallSucceeds());

  fbl::unique_fd epfd_lt(epoll_create1(0));
  fbl::unique_fd epfd_et(epoll_create1(0));
  ASSERT_TRUE(epfd_lt) << strerror(errno);
  ASSERT_TRUE(epfd_et) << strerror(errno);

  struct epoll_event ev_lt = {.events = EPOLLOUT, .data = {.u64 = 1}};
  struct epoll_event ev_et = {.events = EPOLLOUT | EPOLLET, .data = {.u64 = 2}};
  ASSERT_THAT(epoll_ctl(epfd_lt.get(), EPOLL_CTL_ADD, client.get(), &ev_lt), SyscallSucceeds());
  ASSERT_THAT(epoll_ctl(epfd_et.get(), EPOLL_CTL_ADD, client.get(), &ev_et), SyscallSucceeds());

  struct epoll_event out = {};
  ASSERT_THAT(epoll_wait(epfd_lt.get(), &out, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out.events, EPOLLOUT);
  ASSERT_THAT(epoll_wait(epfd_et.get(), &out, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out.events, EPOLLOUT);

  size_t filler_count = FillUnixDgramQueue(client.get(), nullptr, 0);
  ASSERT_GT(filler_count, 0u);

  struct pollfd pfd = {.fd = client.get(), .events = POLLOUT, .revents = 0};
  ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(0));
  ASSERT_THAT(epoll_wait(epfd_lt.get(), &out, 1, 0), SyscallSucceedsWithValue(0));
  ASSERT_THAT(epoll_wait(epfd_et.get(), &out, 1, 0), SyscallSucceedsWithValue(0));

  std::atomic<pid_t> poller_tid{0};
  std::thread drainer([&] {
    WaitForThreadToSleep(poller_tid);
    std::vector<char> drain_buf(1024);
    for (size_t i = 0; i < filler_count; ++i) {
      EXPECT_THAT(recv(server.get(), drain_buf.data(), drain_buf.size(), 0),
                  SyscallSucceedsWithValue(1024));
    }
  });
  auto cleanup = fit::defer([&] {
    if (drainer.joinable()) {
      drainer.join();
    }
  });

  poller_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
  ASSERT_THAT(poll(&pfd, 1, 5000), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLOUT);

  out = {};
  ASSERT_THAT(epoll_wait(epfd_lt.get(), &out, 1, 5000), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out.events, EPOLLOUT);
  EXPECT_EQ(1ul, fbl::UnalignedLoad<uint64_t>(&out.data.u64));

  out = {};
  ASSERT_THAT(epoll_wait(epfd_et.get(), &out, 1, 5000), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out.events, EPOLLOUT);
  EXPECT_EQ(2ul, fbl::UnalignedLoad<uint64_t>(&out.data.u64));

  drainer.join();
}

TEST(UnixSocket, DatagramUnconnectedBlockingSendtoWakesOnDrain) {
  int buf_size = 4096;
  struct sockaddr_un addr = {};
  socklen_t addr_len = 0;
  fbl::unique_fd server = BindAbstractUnixDgramServer(
      fxl::StringPrintf("dgram_unconnected_sendto_drain_%d", getpid()), buf_size, &addr, &addr_len);
  ASSERT_TRUE(server);

  fbl::unique_fd client(socket(AF_UNIX, SOCK_DGRAM, 0));
  ASSERT_TRUE(client) << strerror(errno);
  ASSERT_THAT(setsockopt(client.get(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
              SyscallSucceeds());

  size_t filler_count = FillUnixDgramQueue(client.get(), &addr, addr_len);
  ASSERT_GT(filler_count, 0u);

  std::atomic<pid_t> sender_tid{0};
  std::thread sender([&] {
    sender_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char payload = 'u';
    EXPECT_THAT(
        sendto(client.get(), &payload, 1, 0, reinterpret_cast<struct sockaddr*>(&addr), addr_len),
        SyscallSucceedsWithValue(1));
  });
  auto cleanup = fit::defer([&] {
    server.reset();
    if (sender.joinable()) {
      sender.join();
    }
  });

  WaitForThreadToSleep(sender_tid);
  std::vector<char> drain_buf(1024);
  for (size_t i = 0; i < filler_count; ++i) {
    ASSERT_THAT(recv(server.get(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(1024));
  }
  sender.join();

  char received = 0;
  ASSERT_THAT(recv(server.get(), &received, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(received, 'u');
}

TEST(UnixSocket, DatagramReceiverCloseWakesBlockedAndPollingSenders) {
  int buf_size = 4096;
  struct sockaddr_un addr = {};
  socklen_t addr_len = 0;
  fbl::unique_fd server = BindAbstractUnixDgramServer(
      fxl::StringPrintf("dgram_receiver_close_wake_%d", getpid()), buf_size, &addr, &addr_len);
  ASSERT_TRUE(server);

  fbl::unique_fd polling_client(socket(AF_UNIX, SOCK_DGRAM, 0));
  fbl::unique_fd connected_client(socket(AF_UNIX, SOCK_DGRAM, 0));
  fbl::unique_fd unconnected_client(socket(AF_UNIX, SOCK_DGRAM, 0));
  ASSERT_TRUE(polling_client) << strerror(errno);
  ASSERT_TRUE(connected_client) << strerror(errno);
  ASSERT_TRUE(unconnected_client) << strerror(errno);

  ASSERT_THAT(connect(polling_client.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());
  ASSERT_THAT(connect(connected_client.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());
  ASSERT_THAT(setsockopt(polling_client.get(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
              SyscallSucceeds());
  ASSERT_THAT(
      setsockopt(connected_client.get(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
      SyscallSucceeds());
  ASSERT_THAT(
      setsockopt(unconnected_client.get(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
      SyscallSucceeds());

  FillUnixDgramQueue(polling_client.get(), nullptr, 0);
  FillUnixDgramQueue(connected_client.get(), nullptr, 0);
  FillUnixDgramQueue(unconnected_client.get(), &addr, addr_len);

  struct pollfd check_pfd = {.fd = polling_client.get(), .events = POLLIN | POLLOUT, .revents = 0};
  ASSERT_THAT(poll(&check_pfd, 1, 0), SyscallSucceedsWithValue(0));

  std::atomic<pid_t> poller_tid{0};
  std::atomic<pid_t> connected_sender_tid{0};
  std::atomic<pid_t> unconnected_sender_tid{0};
  std::thread poller([&] {
    poller_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    struct pollfd pfd = {.fd = polling_client.get(), .events = POLLIN | POLLOUT, .revents = 0};
    EXPECT_THAT(poll(&pfd, 1, 5000), SyscallSucceedsWithValue(1));
    EXPECT_EQ(pfd.revents, POLLOUT);
  });
  std::thread connected_sender([&] {
    connected_sender_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char payload = 'x';
    EXPECT_THAT(send(connected_client.get(), &payload, 1, 0), SyscallFailsWithErrno(ECONNREFUSED));
  });
  std::thread unconnected_sender([&] {
    unconnected_sender_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char payload = 'y';
    EXPECT_THAT(sendto(unconnected_client.get(), &payload, 1, 0,
                       reinterpret_cast<struct sockaddr*>(&addr), addr_len),
                SyscallFailsWithErrno(ECONNREFUSED));
  });
  auto cleanup = fit::defer([&] {
    server.reset();
    if (poller.joinable()) {
      poller.join();
    }
    if (connected_sender.joinable()) {
      connected_sender.join();
    }
    if (unconnected_sender.joinable()) {
      unconnected_sender.join();
    }
  });

  WaitForThreadToSleep(poller_tid);
  WaitForThreadToSleep(connected_sender_tid);
  WaitForThreadToSleep(unconnected_sender_tid);
  server.reset();

  poller.join();
  connected_sender.join();
  unconnected_sender.join();

  // After ECONNREFUSED disconnects the connected datagram client, subsequent send returns ENOTCONN.
  char payload = 'x';
  EXPECT_THAT(send(connected_client.get(), &payload, 1, 0), SyscallFailsWithErrno(ENOTCONN));
}

TEST(UnixSocket, DatagramSocketpairDrainAndCloseWakeups) {
  test_helper::ScopedSocketPair sv(SOCK_DGRAM);
  ASSERT_TRUE(sv);

  int buf_size = 4096;
  ASSERT_THAT(setsockopt(sv.server_fd(), SOL_SOCKET, SO_RCVBUF, &buf_size, sizeof(buf_size)),
              SyscallSucceeds());
  ASSERT_THAT(setsockopt(sv.client_fd(), SOL_SOCKET, SO_SNDBUF, &buf_size, sizeof(buf_size)),
              SyscallSucceeds());

  size_t filler_count = FillUnixDgramQueue(sv.client_fd(), nullptr, 0);
  ASSERT_GT(filler_count, 0u);

  struct pollfd check_pfd = {
      .fd = sv.client_fd(),
      .events = POLLIN | POLLOUT | POLLRDHUP,
      .revents = 0,
  };
  ASSERT_THAT(poll(&check_pfd, 1, 0), SyscallSucceedsWithValue(0));

  std::atomic<pid_t> poller_tid{0};
  std::atomic<pid_t> sender_tid{0};
  std::thread poller([&] {
    poller_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    struct pollfd pfd = {.fd = sv.client_fd(), .events = POLLOUT, .revents = 0};
    EXPECT_THAT(poll(&pfd, 1, 5000), SyscallSucceedsWithValue(1));
    EXPECT_EQ(pfd.revents, POLLOUT);
  });
  std::thread sender([&] {
    sender_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char payload = 'p';
    EXPECT_THAT(send(sv.client_fd(), &payload, 1, 0), SyscallSucceedsWithValue(1));
  });
  auto cleanup = fit::defer([&] {
    sv[1].reset();
    if (poller.joinable()) {
      poller.join();
    }
    if (sender.joinable()) {
      sender.join();
    }
  });

  WaitForThreadToSleep(poller_tid);
  WaitForThreadToSleep(sender_tid);
  std::vector<char> drain_buf(1024);
  for (size_t i = 0; i < filler_count; ++i) {
    ASSERT_THAT(recv(sv.server_fd(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(1024));
  }
  poller.join();
  sender.join();

  char received = 0;
  ASSERT_THAT(recv(sv.server_fd(), &received, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(received, 'p');

  // Refill and close the peer end of the SOCK_DGRAM socketpair: poll must wake with POLLOUT only
  // (no POLLIN/POLLRDHUP/POLLHUP) and blocked send must wake with ECONNREFUSED.
  ASSERT_GT(FillUnixDgramQueue(sv.client_fd(), nullptr, 0), 0u);
  check_pfd.revents = 0;
  ASSERT_THAT(poll(&check_pfd, 1, 0), SyscallSucceedsWithValue(0));

  std::atomic<pid_t> close_poller_tid{0};
  std::atomic<pid_t> close_sender_tid{0};
  std::thread close_poller([&] {
    close_poller_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    struct pollfd pfd = {
        .fd = sv.client_fd(),
        .events = POLLIN | POLLOUT | POLLRDHUP,
        .revents = 0,
    };
    EXPECT_THAT(poll(&pfd, 1, 5000), SyscallSucceedsWithValue(1));
    EXPECT_EQ(pfd.revents, POLLOUT);
  });
  std::thread close_sender([&] {
    close_sender_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char payload = 'z';
    EXPECT_THAT(send(sv.client_fd(), &payload, 1, 0), SyscallFailsWithErrno(ECONNREFUSED));
  });
  auto close_cleanup = fit::defer([&] {
    sv[1].reset();
    if (close_poller.joinable()) {
      close_poller.join();
    }
    if (close_sender.joinable()) {
      close_sender.join();
    }
  });

  WaitForThreadToSleep(close_poller_tid);
  WaitForThreadToSleep(close_sender_tid);
  sv[1].reset();

  close_poller.join();
  close_sender.join();

  char payload = 'z';
  EXPECT_THAT(send(sv.client_fd(), &payload, 1, 0), SyscallFailsWithErrno(ENOTCONN));
}

size_t FillUnixDgramReceiverQueue(const struct sockaddr_un* addr, socklen_t addr_len) {
  std::vector<char> filler_buf(64, 'q');
  size_t total = 0;
  while (true) {
    fbl::unique_fd filler(socket(AF_UNIX, SOCK_DGRAM, 0));
    EXPECT_TRUE(filler) << strerror(errno);
    if (!filler) {
      break;
    }
    size_t sent = 0;
    while (true) {
      ssize_t res = sendto(filler.get(), filler_buf.data(), filler_buf.size(), MSG_DONTWAIT,
                           reinterpret_cast<const struct sockaddr*>(addr), addr_len);
      if (res == -1) {
        EXPECT_EQ(errno, EAGAIN) << strerror(errno);
        break;
      }
      EXPECT_EQ(res, static_cast<ssize_t>(filler_buf.size()));
      sent++;
      total++;
    }
    if (sent == 0) {
      break;
    }
  }
  return total;
}

TEST(UnixSocket, DatagramCrossTargetSendtoDoesNotSpuriouslyWakePollOrEpoll) {
  int buf_size = 4096;
  struct sockaddr_un addr1 = {};
  struct sockaddr_un addr2 = {};
  socklen_t addr1_len = 0;
  socklen_t addr2_len = 0;
  fbl::unique_fd server1 = BindAbstractUnixDgramServer(
      fxl::StringPrintf("dgram_cross_s1_%d", getpid()), buf_size, &addr1, &addr1_len);
  fbl::unique_fd server2 = BindAbstractUnixDgramServer(
      fxl::StringPrintf("dgram_cross_s2_%d", getpid()), buf_size, &addr2, &addr2_len);
  ASSERT_TRUE(server1);
  ASSERT_TRUE(server2);

  size_t s1_count = FillUnixDgramReceiverQueue(&addr1, addr1_len);
  size_t s2_count = FillUnixDgramReceiverQueue(&addr2, addr2_len);
  ASSERT_GT(s1_count, 0u);
  ASSERT_GT(s2_count, 0u);

  // Case 1: Connected client polling POLLOUT / EPOLLET on full server1 sends cross-target to full
  // server2 (MSG_DONTWAIT, timed-out SO_SNDTIMEO, and blocking sendto). Draining server2 must wake
  // the blocking cross-target sendto without waking poll() or triggering EPOLLET on client.
  fbl::unique_fd client(socket(AF_UNIX, SOCK_DGRAM, 0));
  ASSERT_TRUE(client) << strerror(errno);
  ASSERT_THAT(connect(client.get(), reinterpret_cast<struct sockaddr*>(&addr1), addr1_len),
              SyscallSucceeds());

  fbl::unique_fd epfd(epoll_create1(0));
  ASSERT_TRUE(epfd) << strerror(errno);
  struct epoll_event ev = {.events = EPOLLOUT | EPOLLET, .data = {.u64 = 1}};
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, client.get(), &ev), SyscallSucceeds());

  struct pollfd pfd = {.fd = client.get(), .events = POLLOUT, .revents = 0};
  struct epoll_event out = {};
  ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(0));
  ASSERT_THAT(epoll_wait(epfd.get(), &out, 1, 0), SyscallSucceedsWithValue(0));

  std::atomic<pid_t> poller_tid{0};
  std::atomic<bool> poller_done{false};
  std::thread poller([&] {
    poller_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    struct pollfd thread_pfd = {.fd = client.get(), .events = POLLOUT, .revents = 0};
    EXPECT_THAT(poll(&thread_pfd, 1, 5000), SyscallSucceedsWithValue(1));
    EXPECT_EQ(thread_pfd.revents, POLLOUT);
    poller_done.store(true);
  });
  std::atomic<pid_t> cross_sender_tid{0};
  std::thread cross_sender;
  auto cleanup = fit::defer([&] {
    server1.reset();
    server2.reset();
    if (cross_sender.joinable()) {
      cross_sender.join();
    }
    if (poller.joinable()) {
      poller.join();
    }
  });

  WaitForThreadToSleep(poller_tid);

  char payload = 'c';
  ASSERT_THAT(sendto(client.get(), &payload, 1, MSG_DONTWAIT,
                     reinterpret_cast<struct sockaddr*>(&addr2), addr2_len),
              SyscallFailsWithErrno(EAGAIN));

  struct timeval short_timeout = {.tv_sec = 0, .tv_usec = 10000};
  ASSERT_THAT(
      setsockopt(client.get(), SOL_SOCKET, SO_SNDTIMEO, &short_timeout, sizeof(short_timeout)),
      SyscallSucceeds());
  ASSERT_THAT(
      sendto(client.get(), &payload, 1, 0, reinterpret_cast<struct sockaddr*>(&addr2), addr2_len),
      SyscallFailsWithErrno(EAGAIN));
  struct timeval no_timeout = {.tv_sec = 0, .tv_usec = 0};
  ASSERT_THAT(setsockopt(client.get(), SOL_SOCKET, SO_SNDTIMEO, &no_timeout, sizeof(no_timeout)),
              SyscallSucceeds());

  cross_sender = std::thread([&] {
    cross_sender_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    char msg = 'k';
    EXPECT_THAT(
        sendto(client.get(), &msg, 1, 0, reinterpret_cast<struct sockaddr*>(&addr2), addr2_len),
        SyscallSucceedsWithValue(1));
  });
  WaitForThreadToSleep(cross_sender_tid);

  std::vector<char> drain_buf(64);
  for (size_t i = 0; i < s2_count; ++i) {
    ASSERT_THAT(recv(server2.get(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(64));
  }
  cross_sender.join();
  char got = 0;
  ASSERT_THAT(recv(server2.get(), &got, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(got, 'k');

  // server1 is still full, so neither poll() nor EPOLLET should have woken.
  EXPECT_FALSE(poller_done.load());
  ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(0));
  ASSERT_THAT(epoll_wait(epfd.get(), &out, 1, 0), SyscallSucceedsWithValue(0));

  for (size_t i = 0; i < s1_count; ++i) {
    ASSERT_THAT(recv(server1.get(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(64));
  }
  poller.join();
  EXPECT_TRUE(poller_done.load());
  ASSERT_THAT(epoll_wait(epfd.get(), &out, 1, 5000), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out.events, EPOLLOUT);

  // Case 2: Unconnected client with active POLLIN hits EAGAIN on sendto(server1) (MSG_DONTWAIT
  // and timed-out SO_SNDTIMEO), then connects to full server2 and waits on POLLOUT / EPOLLET.
  // Draining server1 must not spuriously wake client2 while server2 is still full.
  s1_count = FillUnixDgramReceiverQueue(&addr1, addr1_len);
  s2_count = FillUnixDgramReceiverQueue(&addr2, addr2_len);
  ASSERT_GT(s1_count, 0u);
  ASSERT_GT(s2_count, 0u);

  fbl::unique_fd client2(socket(AF_UNIX, SOCK_DGRAM, 0));
  ASSERT_TRUE(client2) << strerror(errno);
  fbl::unique_fd epfd2(epoll_create1(0));
  ASSERT_TRUE(epfd2) << strerror(errno);
  struct epoll_event ev_in = {.events = EPOLLIN, .data = {.u64 = 2}};
  ASSERT_THAT(epoll_ctl(epfd2.get(), EPOLL_CTL_ADD, client2.get(), &ev_in), SyscallSucceeds());

  ASSERT_THAT(sendto(client2.get(), &payload, 1, MSG_DONTWAIT,
                     reinterpret_cast<struct sockaddr*>(&addr1), addr1_len),
              SyscallFailsWithErrno(EAGAIN));
  ASSERT_THAT(
      setsockopt(client2.get(), SOL_SOCKET, SO_SNDTIMEO, &short_timeout, sizeof(short_timeout)),
      SyscallSucceeds());
  ASSERT_THAT(
      sendto(client2.get(), &payload, 1, 0, reinterpret_cast<struct sockaddr*>(&addr1), addr1_len),
      SyscallFailsWithErrno(EAGAIN));

  ASSERT_THAT(connect(client2.get(), reinterpret_cast<struct sockaddr*>(&addr2), addr2_len),
              SyscallSucceeds());
  struct epoll_event ev_out = {.events = EPOLLOUT | EPOLLET, .data = {.u64 = 2}};
  ASSERT_THAT(epoll_ctl(epfd2.get(), EPOLL_CTL_MOD, client2.get(), &ev_out), SyscallSucceeds());

  struct pollfd pfd2 = {.fd = client2.get(), .events = POLLOUT, .revents = 0};
  ASSERT_THAT(poll(&pfd2, 1, 0), SyscallSucceedsWithValue(0));
  ASSERT_THAT(epoll_wait(epfd2.get(), &out, 1, 0), SyscallSucceedsWithValue(0));

  for (size_t i = 0; i < s1_count; ++i) {
    ASSERT_THAT(recv(server1.get(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(64));
  }
  ASSERT_THAT(poll(&pfd2, 1, 0), SyscallSucceedsWithValue(0));
  ASSERT_THAT(epoll_wait(epfd2.get(), &out, 1, 0), SyscallSucceedsWithValue(0));

  for (size_t i = 0; i < s2_count; ++i) {
    ASSERT_THAT(recv(server2.get(), drain_buf.data(), drain_buf.size(), 0),
                SyscallSucceedsWithValue(64));
  }
  ASSERT_THAT(poll(&pfd2, 1, 5000), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd2.revents, POLLOUT);
  ASSERT_THAT(epoll_wait(epfd2.get(), &out, 1, 5000), SyscallSucceedsWithValue(1));
  EXPECT_EQ(out.events, EPOLLOUT);
}

TEST(UnixSocket, RecvmsgNullControlNonZeroControllen) {
  for (int type : {SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(type);
    test_helper::ScopedSocketPair sv(type);
    ASSERT_TRUE(sv);

    // 1. Receiving without ancillary data leaves MSG_CTRUNC unset and sets msg_controllen = 0.
    ASSERT_THAT(send(sv[0].get(), "plain", 5, 0), SyscallSucceedsWithValue(5));

    char rbuf[16] = {};
    struct iovec iov = {.iov_base = rbuf, .iov_len = sizeof(rbuf)};
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = nullptr,
        .msg_controllen = 64,
    };
    ASSERT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(5));
    EXPECT_EQ(std::string_view(rbuf, 5), "plain");
    EXPECT_EQ(msg.msg_controllen, 0u);
    EXPECT_EQ(msg.msg_flags, 0);

    // 2. Receiving SCM_RIGHTS with msg_control == nullptr and msg_controllen > 0 sets MSG_CTRUNC,
    // sets msg_controllen = 0 without EFAULT, and closes the discarded FD cleanly.
    int pipe_fds[2];
    ASSERT_THAT(pipe2(pipe_fds, O_NONBLOCK), SyscallSucceeds());
    fbl::unique_fd pipe_read(pipe_fds[0]);
    fbl::unique_fd pipe_write(pipe_fds[1]);

    char payload[] = "fdmsg";
    struct iovec send_iov = {.iov_base = payload, .iov_len = strlen(payload)};
    alignas(struct cmsghdr) char cmsg_buf[CMSG_SPACE(sizeof(int))] = {};
    struct msghdr send_msg = {
        .msg_iov = &send_iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf,
        .msg_controllen = sizeof(cmsg_buf),
    };
    struct cmsghdr* cmsg = CMSG_FIRSTHDR(&send_msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int));
    int sent_fd = pipe_write.get();
    memcpy(CMSG_DATA(cmsg), &sent_fd, sizeof(sent_fd));
    ASSERT_THAT(sendmsg(sv[0].get(), &send_msg, 0), SyscallSucceedsWithValue(5));

    // Close the sender's copy so the only reference to the write end is in the socket queue.
    pipe_write.reset();

    memset(rbuf, 0, sizeof(rbuf));
    msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = nullptr,
        .msg_controllen = 64,
    };
    ASSERT_THAT(recvmsg(sv[1].get(), &msg, MSG_PEEK), SyscallSucceedsWithValue(5));
    EXPECT_EQ(std::string_view(rbuf, 5), "fdmsg");
    EXPECT_EQ(msg.msg_controllen, 0u);
    EXPECT_EQ(msg.msg_flags, MSG_CTRUNC);

    // MSG_PEEK must not have dropped the queued write end yet.
    struct pollfd pfd = {.fd = pipe_read.get(), .events = POLLIN};
    ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(0));

    memset(rbuf, 0, sizeof(rbuf));
    msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = nullptr,
        .msg_controllen = 64,
    };
    ASSERT_THAT(recvmsg(sv[1].get(), &msg, 0), SyscallSucceedsWithValue(5));
    EXPECT_EQ(std::string_view(rbuf, 5), "fdmsg");
    EXPECT_EQ(msg.msg_controllen, 0u);
    EXPECT_EQ(msg.msg_flags, MSG_CTRUNC);

    // The discarded write end must now be closed, causing read() on pipe_read to return EOF.
    char eof_byte = 0;
    EXPECT_THAT(read(pipe_read.get(), &eof_byte, 1), SyscallSucceedsWithValue(0));

    // 3. recvmmsg shares the same null msg_control handling.
    ASSERT_THAT(pipe2(pipe_fds, O_NONBLOCK), SyscallSucceeds());
    pipe_read.reset(pipe_fds[0]);
    pipe_write.reset(pipe_fds[1]);
    sent_fd = pipe_write.get();
    memcpy(CMSG_DATA(cmsg), &sent_fd, sizeof(sent_fd));
    ASSERT_THAT(sendmsg(sv[0].get(), &send_msg, 0), SyscallSucceedsWithValue(5));
    pipe_write.reset();

    memset(rbuf, 0, sizeof(rbuf));
    struct mmsghdr mmsg = {
        .msg_hdr = {
            .msg_iov = &iov,
            .msg_iovlen = 1,
            .msg_control = nullptr,
            .msg_controllen = 64,
        },
        .msg_len = 0,
    };
    ASSERT_THAT(recvmmsg(sv[1].get(), &mmsg, 1, 0, nullptr), SyscallSucceedsWithValue(1));
    EXPECT_EQ(mmsg.msg_len, 5u);
    EXPECT_EQ(std::string_view(rbuf, 5), "fdmsg");
    EXPECT_EQ(mmsg.msg_hdr.msg_controllen, 0u);
    EXPECT_EQ(mmsg.msg_hdr.msg_flags, MSG_CTRUNC);
    EXPECT_THAT(read(pipe_read.get(), &eof_byte, 1), SyscallSucceedsWithValue(0));
  }
}

TEST(UnixSocket, MinRcvbufAndSndbufClamping) {
  constexpr int kLinuxMinRcvbuf = 2304;
  constexpr int kLinuxMinSndbuf = 4608;

  for (int type : {SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(type);
    test_helper::ScopedSocketPair sv(type);
    ASSERT_TRUE(sv);

    int initial_sndbuf = 0;
    socklen_t optlen = sizeof(initial_sndbuf);
    ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &initial_sndbuf, &optlen),
                SyscallSucceeds());
    EXPECT_GE(initial_sndbuf, kLinuxMinSndbuf);

    // Setting SO_RCVBUF = 0 on sv[1] clamps sv[1]'s SO_RCVBUF to 2304 without altering sv[0]'s
    // SO_SNDBUF.
    int zero = 0;
    ASSERT_THAT(setsockopt(sv[1].get(), SOL_SOCKET, SO_RCVBUF, &zero, sizeof(zero)),
                SyscallSucceeds());
    int actual = 0;
    optlen = sizeof(actual);
    ASSERT_THAT(getsockopt(sv[1].get(), SOL_SOCKET, SO_RCVBUF, &actual, &optlen),
                SyscallSucceeds());
    EXPECT_EQ(actual, kLinuxMinRcvbuf);

    optlen = sizeof(actual);
    ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &actual, &optlen),
                SyscallSucceeds());
    EXPECT_EQ(actual, initial_sndbuf);

    // SO_RCVBUF has no effect on AF_UNIX queue capacity: a 3000-byte (> 2304) write from sv[0] to
    // sv[1] must still succeed without EMSGSIZE.
    std::vector<char> payload(3000, 'a');
    ASSERT_THAT(send(sv[0].get(), payload.data(), payload.size(), 0),
                SyscallSucceedsWithValue(static_cast<ssize_t>(payload.size())));
    std::vector<char> rbuf(payload.size(), 0);
    ASSERT_THAT(recv(sv[1].get(), rbuf.data(), rbuf.size(), 0),
                SyscallSucceedsWithValue(static_cast<ssize_t>(payload.size())));
    EXPECT_EQ(rbuf, payload);

    // Setting SO_SNDBUF = 0 on sv[0] clamps sv[0]'s SO_SNDBUF to 4608 without overwriting sv[1]'s
    // SO_RCVBUF (still 2304).
    ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &zero, sizeof(zero)),
                SyscallSucceeds());
    optlen = sizeof(actual);
    ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, SO_SNDBUF, &actual, &optlen),
                SyscallSucceeds());
    EXPECT_EQ(actual, kLinuxMinSndbuf);

    optlen = sizeof(actual);
    ASSERT_THAT(getsockopt(sv[1].get(), SOL_SOCKET, SO_RCVBUF, &actual, &optlen),
                SyscallSucceeds());
    EXPECT_EQ(actual, kLinuxMinRcvbuf);

    // SO_RCVBUF doubles values whose doubled size exceeds the minimum.
    int rcvbuf = 2000;
    ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, SO_RCVBUF, &rcvbuf, sizeof(rcvbuf)),
                SyscallSucceeds());
    optlen = sizeof(actual);
    ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, SO_RCVBUF, &actual, &optlen),
                SyscallSucceeds());
    EXPECT_EQ(actual, 2 * rcvbuf);

    // Upper-bound (INT_MAX) and negative (-1, treated as unsigned) values both clamp to the same
    // maximum buffer size for SO_RCVBUF and SO_SNDBUF.
    for (int optname : {SO_RCVBUF, SO_SNDBUF}) {
      SCOPED_TRACE(optname);
      int min_expected = optname == SO_RCVBUF ? kLinuxMinRcvbuf : kLinuxMinSndbuf;

      int max_int = std::numeric_limits<int>::max();
      ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, optname, &max_int, sizeof(max_int)),
                  SyscallSucceeds());
      int max_buf = 0;
      optlen = sizeof(max_buf);
      ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, optname, &max_buf, &optlen),
                  SyscallSucceeds());
      EXPECT_GT(max_buf, min_expected);

      // Reset to 0 before setting -1 so the assertion proves -1 updates the buffer size back up
      // to max_buf rather than leaving it untouched.
      ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, optname, &zero, sizeof(zero)),
                  SyscallSucceeds());
      optlen = sizeof(actual);
      ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, optname, &actual, &optlen),
                  SyscallSucceeds());
      EXPECT_EQ(actual, min_expected);

      int neg_one = -1;
      ASSERT_THAT(setsockopt(sv[0].get(), SOL_SOCKET, optname, &neg_one, sizeof(neg_one)),
                  SyscallSucceeds());
      optlen = sizeof(actual);
      ASSERT_THAT(getsockopt(sv[0].get(), SOL_SOCKET, optname, &actual, &optlen),
                  SyscallSucceeds());
      EXPECT_EQ(actual, max_buf);
    }
  }

  // Accepted AF_UNIX SOCK_STREAM and SOCK_SEQPACKET sockets retain the initial default SO_RCVBUF
  // even when the listener's SO_RCVBUF is clamped to 0.
  for (int type : {SOCK_STREAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(type);
    fbl::unique_fd listener(socket(AF_UNIX, type, 0));
    ASSERT_TRUE(listener.is_valid()) << strerror(errno);

    int default_rcvbuf = 0;
    socklen_t optlen = sizeof(default_rcvbuf);
    ASSERT_THAT(getsockopt(listener.get(), SOL_SOCKET, SO_RCVBUF, &default_rcvbuf, &optlen),
                SyscallSucceeds());
    ASSERT_GT(default_rcvbuf, kLinuxMinRcvbuf);

    struct sockaddr_un addr = {};
    addr.sun_family = AF_UNIX;
    std::string abstract_name = fxl::StringPrintf("rcvbuf_accept_default_%d_%d", getpid(), type);
    memcpy(addr.sun_path + 1, abstract_name.data(), abstract_name.size());
    socklen_t addr_len =
        static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + 1 + abstract_name.size());
    ASSERT_THAT(bind(listener.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
                SyscallSucceeds());
    ASSERT_THAT(listen(listener.get(), 5), SyscallSucceeds());

    int zero = 0;
    ASSERT_THAT(setsockopt(listener.get(), SOL_SOCKET, SO_RCVBUF, &zero, sizeof(zero)),
                SyscallSucceeds());
    int listener_rcvbuf = 0;
    optlen = sizeof(listener_rcvbuf);
    ASSERT_THAT(getsockopt(listener.get(), SOL_SOCKET, SO_RCVBUF, &listener_rcvbuf, &optlen),
                SyscallSucceeds());
    EXPECT_EQ(listener_rcvbuf, kLinuxMinRcvbuf);

    fbl::unique_fd client(socket(AF_UNIX, type, 0));
    ASSERT_TRUE(client.is_valid()) << strerror(errno);
    ASSERT_THAT(connect(client.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
                SyscallSucceeds());

    fbl::unique_fd accepted(accept(listener.get(), nullptr, nullptr));
    ASSERT_TRUE(accepted.is_valid()) << strerror(errno);

    int accepted_rcvbuf = 0;
    optlen = sizeof(accepted_rcvbuf);
    ASSERT_THAT(getsockopt(accepted.get(), SOL_SOCKET, SO_RCVBUF, &accepted_rcvbuf, &optlen),
                SyscallSucceeds());
    EXPECT_EQ(accepted_rcvbuf, default_rcvbuf);
  }
}

// This test verifies that we can concurrently attempt to create the same type of socket from
// multiple threads.
TEST(Socket, ConcurrentCreate) {
  std::atomic_int barrier{0};
  std::atomic_int child_ready{0};
  auto child = std::thread([&] {
    child_ready.store(1);
    while (barrier.load() == 0) {
    }
    fbl::unique_fd fd;
    EXPECT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);
  });
  while (child_ready.load() == 0) {
  }
  barrier.store(1);

  fbl::unique_fd fd;
  EXPECT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);
  child.join();
}

TEST(Socket, SocketCookie) {
  fbl::unique_fd fd;

  // Create a socket and get its cookie.
  EXPECT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);
  uint64_t cookie1 = 0;
  socklen_t optlen = sizeof(cookie1);
  ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, SO_COOKIE, &cookie1, &optlen), 0) << strerror(errno);
  EXPECT_EQ(optlen, sizeof(cookie1));

  // Create another socket verify that it has a different cookie value.
  EXPECT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_DGRAM, 0))) << strerror(errno);
  uint64_t cookie2 = 0;
  ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, SO_COOKIE, &cookie2, &optlen), 0) << strerror(errno);
  EXPECT_EQ(optlen, sizeof(cookie2));

  EXPECT_NE(cookie1, cookie2);
}

class LoopbackSocketBase {
 protected:
  void SetUpLoopbackSockets(int type, int protocol) {
    sockaddr_in addr = {
        .sin_family = AF_INET,
        .sin_addr = {htonl(INADDR_LOOPBACK)},
    };
    socklen_t addrlen = sizeof(addr);
    ASSERT_TRUE(recv_fd_ = fbl::unique_fd(socket(AF_INET, type, protocol))) << strerror(errno);
    ASSERT_EQ(bind(recv_fd_.get(), reinterpret_cast<sockaddr*>(&addr), addrlen), 0)
        << strerror(errno);
    ASSERT_EQ(getsockname(recv_fd_.get(), reinterpret_cast<sockaddr*>(&addr), &addrlen), 0)
        << strerror(errno);
    ASSERT_EQ(addrlen, sizeof(addr));
    if (type == SOCK_STREAM) {
      ASSERT_EQ(listen(recv_fd_.get(), 0), 0) << strerror(errno);
      listen_fd_ = std::move(recv_fd_);
    }

    ASSERT_TRUE(send_fd_ = fbl::unique_fd(socket(AF_INET, type, protocol))) << strerror(errno);
    ASSERT_EQ(connect(send_fd_.get(), reinterpret_cast<const sockaddr*>(&addr), sizeof(addr)), 0)
        << strerror(errno);

    if (type == SOCK_STREAM) {
      ASSERT_TRUE(recv_fd_ = fbl::unique_fd(accept(listen_fd_.get(), nullptr, nullptr)))
          << strerror(errno);
    } else if (protocol == IPPROTO_ICMP) {
      // ICMP sockets only get the packet on the sending socket since sockets do not
      // receive ICMP requests, only replies. Note that the netstack internally
      // responds to ICMP requests without any user-application needing to handle
      // requests.
      ASSERT_TRUE(recv_fd_ = fbl::unique_fd(dup(send_fd_.get()))) << strerror(errno);
    }
  }

  void TearDownLoopbackSockets() {
    send_fd_.reset();
    recv_fd_.reset();
    listen_fd_.reset();
  }

  fbl::unique_fd recv_fd_;
  fbl::unique_fd listen_fd_;
  fbl::unique_fd send_fd_;
};

class SocketFault : public FaultTest,
                    public LoopbackSocketBase,
                    public testing::WithParamInterface<std::pair<int, int>> {
 protected:
  void SetUp() override {
    const auto [type, protocol] = GetParam();
    ASSERT_NO_FATAL_FAILURE(SetUpLoopbackSockets(type, protocol));
  }

  void TearDown() override { TearDownLoopbackSockets(); }

  void SetRecvFdNonBlocking() {
    int flags = fcntl(recv_fd_.get(), F_GETFL, 0);
    ASSERT_GE(flags, 0) << strerror(errno);
    ASSERT_EQ(fcntl(recv_fd_.get(), F_SETFL, flags | O_NONBLOCK), 0) << strerror(errno);
  }
};

// Test sending a packet from invalid memory.
TEST_P(SocketFault, WriteFromInvalidAddressFails) {
  for (void* ptr : {faulting_ptr_, reinterpret_cast<void*>(0x1000)}) {
    EXPECT_THAT(write(send_fd_.get(), ptr, kFaultingSize_), SyscallFailsWithErrno(EFAULT));
  }
}

// Test receiving a packet to invalid memory.
TEST_P(SocketFault, ReadIntoInvalidAddressFails) {
  // First send a valid message that we can read.
  //
  // We send an ICMP message since this test is generic over UDP/TCP/ICMP.
  // UDP/TCP do not care about the shape of the payload but ICMP does so we just
  // use an ICMP compatible payload for simplicity.
  constexpr icmphdr kSendIcmp = {
      .type = ICMP_ECHO,
  };
  static_assert(kFaultingSize_ >= sizeof(kSendIcmp));

  for (void* ptr : {faulting_ptr_, reinterpret_cast<void*>(0x1000)}) {
    ASSERT_EQ(write(send_fd_.get(), &kSendIcmp, sizeof(kSendIcmp)),
              static_cast<ssize_t>(sizeof(kSendIcmp)));

    pollfd p = {
        .fd = recv_fd_.get(),
        .events = POLLIN,
    };
    ASSERT_EQ(poll(&p, 1, -1), 1);
    ASSERT_EQ(p.revents, POLLIN);

    EXPECT_THAT(read(recv_fd_.get(), ptr, sizeof(kSendIcmp)), SyscallFailsWithErrno(EFAULT));
  }
}

TEST_P(SocketFault, ReadVIntoInvalidAddressFails) {
  // First send a valid message that we can read.
  //
  // We send an ICMP message since this test is generic over UDP/TCP/ICMP.
  // UDP/TCP do not care about the shape of the payload but ICMP does so we just
  // use an ICMP compatible payload for simplicity.
  constexpr icmphdr kSendIcmp = {
      .type = ICMP_ECHO,
  };
  ASSERT_EQ(write(send_fd_.get(), &kSendIcmp, sizeof(kSendIcmp)),
            static_cast<ssize_t>(sizeof(kSendIcmp)));

  pollfd p = {
      .fd = recv_fd_.get(),
      .events = POLLIN,
  };
  ASSERT_EQ(poll(&p, 1, -1), 1);
  ASSERT_EQ(p.revents, POLLIN);

  char base0[1];
  char base2[sizeof(kSendIcmp) - 1];
  iovec iov[] = {
      {
          .iov_base = base0,
          .iov_len = sizeof(base0),
      },
      {
          .iov_base = faulting_ptr_,
          .iov_len = sizeof(kFaultingSize_),
      },
      {
          .iov_base = base2,
          .iov_len = sizeof(base2),
      },
  };

  // Read once with iov holding the invalid pointer.
  ASSERT_EQ(readv(recv_fd_.get(), iov, std::size(iov)), -1);
  EXPECT_EQ(errno, EFAULT);

  // Read again after clearing the invalid buffer. This read will fail on UDP/ICMP
  // sockets since they deque the message before checking the validity of buffers
  // but TCP sockets will not remove bytes from the unread bytes held by the kernel
  // if any buffer faults. Note that what UDP/ICMP does is ~acceptable since they are
  // not meant to be a reliable protocol and the behaviour for TCP also makes sense
  // because when the socket returns EFAULT, there is no way to know how many
  // bytes the kernel write into our buffers. Since the kernel has no way to tell us
  // how many bytes were read when a fault occurred, it has no other option than to
  // keep the bytes before the fault to prevent userspace from dropping part of a
  // byte stream.
  ASSERT_NO_FATAL_FAILURE(SetRecvFdNonBlocking());
  const auto [type, protocol] = GetParam();
  iov[1] = iovec{};
  if (type == SOCK_STREAM) {
    ASSERT_EQ(readv(recv_fd_.get(), iov, std::size(iov)), static_cast<ssize_t>(sizeof(kSendIcmp)));
  } else {
    ASSERT_EQ(readv(recv_fd_.get(), iov, std::size(iov)), -1);
    EXPECT_EQ(errno, EAGAIN);
  }
}

TEST_P(SocketFault, WriteVFromInvalidAddressFails) {
  icmphdr kSendIcmp = {
      .type = ICMP_ECHO,
  };
  constexpr size_t kBase0Size = 1;
  iovec iov[] = {
      {
          .iov_base = &kSendIcmp,
          .iov_len = kBase0Size,
      },
      {
          .iov_base = faulting_ptr_,
          .iov_len = sizeof(kFaultingSize_),
      },
      {
          .iov_base = reinterpret_cast<char*>(&kSendIcmp) + kBase0Size,
          .iov_len = sizeof(kSendIcmp) - kBase0Size,
      },
  };
  ASSERT_EQ(writev(send_fd_.get(), iov, std::size(iov)), -1);
  EXPECT_EQ(errno, EFAULT);

  // Reading should fail since nothing should have been written.
  ASSERT_NO_FATAL_FAILURE(SetRecvFdNonBlocking());
  char recv_buf[sizeof(kSendIcmp)];
  ASSERT_EQ(read(recv_fd_.get(), &recv_buf, sizeof(recv_buf)), -1);
  EXPECT_EQ(errno, EAGAIN);
}

TEST_P(SocketFault, SendmsgENOBUFS) {
  int sockfd;
  sockfd = socket(AF_INET, SOCK_DGRAM, 0);
  ASSERT_GT(sockfd, 0) << strerror(errno);

  char data[] = "a";
  struct iovec iov[] = {{
      .iov_base = data,
      .iov_len = 1,
  }};
  char buf[CMSG_SPACE(0)];
  struct msghdr msg = {
      .msg_iov = iov,
      .msg_iovlen = 1,
      .msg_control = buf,
      .msg_controllen = UINT_MAX,
  };
  *CMSG_FIRSTHDR(&msg) = (struct cmsghdr){
      .cmsg_len = UINT_MAX,
      .cmsg_level = SOL_SOCKET,
      .cmsg_type = SCM_RIGHTS,
  };

  ASSERT_EQ(sendmsg(sockfd, &msg, 0), -1);
  ASSERT_EQ(errno, ENOBUFS);
}

class InetLoopbackSocketTest : public LoopbackSocketBase, public testing::TestWithParam<int> {
 protected:
  void SetUp() override { ASSERT_NO_FATAL_FAILURE(SetUpLoopbackSockets(GetParam(), 0)); }

  void TearDown() override { TearDownLoopbackSockets(); }
};

TEST_P(InetLoopbackSocketTest, SendmsgSolSocketCmsg) {
  auto send_cmsg = [&](int cmsg_type, const void* data, size_t data_len) -> ssize_t {
    char payload = 'a';
    iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
    std::vector<char> cmsg_buf(CMSG_SPACE(data_len), 0);
    msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf.data(),
        .msg_controllen = cmsg_buf.size(),
    };
    cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = cmsg_type;
    cmsg->cmsg_len = CMSG_LEN(data_len);
    if (data_len > 0) {
      std::memcpy(CMSG_DATA(cmsg), data, data_len);
    }
    return sendmsg(send_fd_.get(), &msg, 0);
  };

  auto expect_recv_without_cmsg = [&]() {
    char recv_buf = 0;
    iovec recv_iov = {.iov_base = &recv_buf, .iov_len = sizeof(recv_buf)};
    char recv_cmsg_buf[CMSG_SPACE(sizeof(struct ucred))] = {};
    msghdr recv_msg = {
        .msg_iov = &recv_iov,
        .msg_iovlen = 1,
        .msg_control = recv_cmsg_buf,
        .msg_controllen = sizeof(recv_cmsg_buf),
    };
    ASSERT_THAT(recvmsg(recv_fd_.get(), &recv_msg, 0), SyscallSucceedsWithValue(1));
    EXPECT_EQ('a', recv_buf);
    EXPECT_EQ(0u, recv_msg.msg_controllen);
  };

  // 1. SOL_SOCKET / SCM_RIGHTS with a valid open file descriptor (as used by LTP recvmsg01) is
  // silently ignored on AF_INET sockets.
  const int valid_fd = send_fd_.get();
  ASSERT_THAT(send_cmsg(SCM_RIGHTS, &valid_fd, sizeof(valid_fd)), SyscallSucceedsWithValue(1));
  ASSERT_NO_FATAL_FAILURE(expect_recv_without_cmsg());

  // 2. SOL_SOCKET / SCM_RIGHTS with an invalid file descriptor (-1) is also ignored without
  // inspecting the payload on AF_INET sockets.
  constexpr int kInvalidFd = -1;
  ASSERT_THAT(send_cmsg(SCM_RIGHTS, &kInvalidFd, sizeof(kInvalidFd)), SyscallSucceedsWithValue(1));
  ASSERT_NO_FATAL_FAILURE(expect_recv_without_cmsg());

  // 3. SOL_SOCKET / SCM_CREDENTIALS (both with a forged ucred payload and an empty payload) is
  // ignored without validating credentials on AF_INET sockets.
  constexpr struct ucred kForgedCred = {.pid = 0, .uid = 65534, .gid = 65534};
  ASSERT_THAT(send_cmsg(SCM_CREDENTIALS, &kForgedCred, sizeof(kForgedCred)),
              SyscallSucceedsWithValue(1));
  ASSERT_NO_FATAL_FAILURE(expect_recv_without_cmsg());

  ASSERT_THAT(send_cmsg(SCM_CREDENTIALS, nullptr, 0), SyscallSucceedsWithValue(1));
  ASSERT_NO_FATAL_FAILURE(expect_recv_without_cmsg());

  // 4. Unrecognized SOL_SOCKET cmsg_type values (such as SCM_SECURITY or an unknown type) are
  // rejected with EINVAL.
  constexpr int kScmSecurity = 0x03;
  for (int bad_type : {kScmSecurity, 0xdead}) {
    EXPECT_THAT(send_cmsg(bad_type, &valid_fd, sizeof(valid_fd)), SyscallFailsWithErrno(EINVAL));
  }

  // 5. When an ignored SCM_RIGHTS or SCM_CREDENTIALS precedes another cmsghdr in the same msghdr,
  // subsequent control messages are still processed rather than skipped.
  for (int ignored_type : {SCM_RIGHTS, SCM_CREDENTIALS}) {
    char payload = 'a';
    iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
    std::vector<char> cmsg_buf(CMSG_SPACE(sizeof(valid_fd)) + CMSG_SPACE(sizeof(valid_fd)), 0);
    msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf.data(),
        .msg_controllen = cmsg_buf.size(),
    };
    cmsghdr* first = CMSG_FIRSTHDR(&msg);
    ASSERT_NE(first, nullptr);
    first->cmsg_level = SOL_SOCKET;
    first->cmsg_type = ignored_type;
    first->cmsg_len = CMSG_LEN(sizeof(valid_fd));
    std::memcpy(CMSG_DATA(first), &valid_fd, sizeof(valid_fd));

    cmsghdr* second = CMSG_NXTHDR(&msg, first);
    ASSERT_NE(second, nullptr);
    second->cmsg_level = SOL_SOCKET;
    second->cmsg_type = 0xdead;
    second->cmsg_len = CMSG_LEN(sizeof(valid_fd));
    std::memcpy(CMSG_DATA(second), &valid_fd, sizeof(valid_fd));

    EXPECT_THAT(sendmsg(send_fd_.get(), &msg, 0), SyscallFailsWithErrno(EINVAL));
  }
}

INSTANTIATE_TEST_SUITE_P(SocketFault, SocketFault,
                         testing::Values(std::make_pair(SOCK_DGRAM, 0),
                                         std::make_pair(SOCK_DGRAM, IPPROTO_ICMP),
                                         std::make_pair(SOCK_STREAM, 0)));
INSTANTIATE_TEST_SUITE_P(InetLoopbackSocketTest, InetLoopbackSocketTest,
                         testing::Values(SOCK_DGRAM, SOCK_STREAM),
                         [](const testing::TestParamInfo<InetLoopbackSocketTest::ParamType>& info) {
                           return info.param == SOCK_STREAM ? "SOCK_STREAM" : "SOCK_DGRAM";
                         });

TEST(NetlinkSocket, SendmsgSolSocketCmsg) {
  fbl::unique_fd fd(socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  test_helper::NetlinkEncoder encoder(RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP);
  ifinfomsg ifi = {.ifi_family = AF_UNSPEC};
  encoder.Write(ifi);
  iovec iov = {};
  encoder.Finalize(iov);

  auto send_cmsg = [&](int cmsg_type, const void* data, size_t data_len) -> ssize_t {
    std::vector<char> cmsg_buf(CMSG_SPACE(data_len), 0);
    msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = cmsg_buf.data(),
        .msg_controllen = cmsg_buf.size(),
    };
    cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = cmsg_type;
    cmsg->cmsg_len = CMSG_LEN(data_len);
    if (data_len > 0) {
      std::memcpy(CMSG_DATA(cmsg), data, data_len);
    }
    return sendmsg(fd.get(), &msg, 0);
  };

  // 1. AF_NETLINK rejects SOL_SOCKET / SCM_RIGHTS with EINVAL rather than ignoring it.
  const int valid_fd = fd.get();
  EXPECT_THAT(send_cmsg(SCM_RIGHTS, &valid_fd, sizeof(valid_fd)), SyscallFailsWithErrno(EINVAL));

  // 2. AF_NETLINK validates SOL_SOCKET / SCM_CREDENTIALS: a truncated payload fails with EINVAL,
  // unprivileged credential forgery fails with EPERM, and the caller's own credentials succeed.
  EXPECT_THAT(send_cmsg(SCM_CREDENTIALS, nullptr, 0), SyscallFailsWithErrno(EINVAL));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&]() {
    test_helper::DropAllCapabilities();
    const struct ucred forged_cred = {
        .pid = getppid(),
        .uid = getuid(),
        .gid = getgid(),
    };
    EXPECT_THAT(send_cmsg(SCM_CREDENTIALS, &forged_cred, sizeof(forged_cred)),
                SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  const struct ucred self_cred = {
      .pid = getpid(),
      .uid = getuid(),
      .gid = getgid(),
  };
  EXPECT_THAT(send_cmsg(SCM_CREDENTIALS, &self_cred, sizeof(self_cred)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(iov.iov_len)));
}

class SndRcvBufSockOpt : public testing::TestWithParam<int> {};

// This test asserts that the value of SO_RCVBUF and SO_SNDBUF are doubled on
// set, and this doubled value is returned on get, as described in the Linux
// socket(7) man page.
TEST_P(SndRcvBufSockOpt, DoubledOnGet) {
  fbl::unique_fd fd;
  EXPECT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);

  int buf_size;
  socklen_t optlen = sizeof(buf_size);
  ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, GetParam(), &buf_size, &optlen), 0) << strerror(errno);

  ASSERT_EQ(setsockopt(fd.get(), SOL_SOCKET, GetParam(), &buf_size, optlen), 0) << strerror(errno);

  int new_buf_size;
  ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, GetParam(), &new_buf_size, &optlen), 0)
      << strerror(errno);
  ASSERT_EQ(new_buf_size, 2 * buf_size);
}

INSTANTIATE_TEST_SUITE_P(SndRcvBufSockOpt, SndRcvBufSockOpt, testing::Values(SO_SNDBUF, SO_RCVBUF),
                         [](const testing::TestParamInfo<int>& info) {
                           switch (info.param) {
                             case SO_SNDBUF:
                               return std::string("SO_SNDBUF");
                             case SO_RCVBUF:
                               return std::string("SO_RCVBUF");
                           }
                           return std::string("UNKNOWN(") + std::to_string(info.param) + ")";
                         });

struct PrivilegedSockOptParam {
  int domain;
  int type;
  int level;
  int optname;
};

class PrivilegedSockOptTest : public testing::TestWithParam<PrivilegedSockOptParam> {
 protected:
  void SetUp() override {
    if (!test_helper::HasCapability(CAP_NET_ADMIN) || !test_helper::HasCapability(CAP_NET_RAW)) {
      GTEST_SKIP()
          << "Need CAP_NET_ADMIN and CAP_NET_RAW to run capability-restricted sockopt tests";
    }

    auto param = GetParam();
    EXPECT_TRUE(fd_ = fbl::unique_fd(socket(param.domain, param.type, 0))) << strerror(errno);
  }

  fbl::unique_fd fd_;
};

std::string PrintPrivilegedSockOptParam(
    const testing::TestParamInfo<PrivilegedSockOptParam>& info) {
  auto param = info.param;
  std::string domain_str = (param.domain == AF_INET) ? "IPv4" : "IPv6";
  std::string type_str = (param.type == SOCK_STREAM) ? "TCP" : "UDP";
  std::string level_str = (param.level == SOL_SOCKET) ? "SOL_SOCKET" : "SOL_IP";
  std::string optname_str = (param.optname == SO_MARK) ? "SO_MARK" : "IP_TRANSPARENT";
  return domain_str + "_" + type_str + "_" + level_str + "_" + optname_str;
}

TEST_P(PrivilegedSockOptTest, SetAndGet) {
  auto param = GetParam();

  // Verify initial value is 0.
  int initial_val = -1;
  socklen_t optlen = sizeof(initial_val);
  ASSERT_EQ(getsockopt(fd_.get(), param.level, param.optname, &initial_val, &optlen), 0)
      << strerror(errno);
  ASSERT_EQ(initial_val, 0);

  // Set to 1.
  int val = 1;
  ASSERT_EQ(setsockopt(fd_.get(), param.level, param.optname, &val, sizeof(val)), 0)
      << strerror(errno);

  // Get and verify.
  int retrieved_val = 0;
  optlen = sizeof(retrieved_val);
  ASSERT_EQ(getsockopt(fd_.get(), param.level, param.optname, &retrieved_val, &optlen), 0)
      << strerror(errno);
  ASSERT_EQ(optlen, sizeof(val));
  ASSERT_EQ(val, retrieved_val);
}

TEST_P(PrivilegedSockOptTest, NoCapabilities) {
  auto param = GetParam();

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);
    test_helper::UnsetCapabilityEffective(CAP_NET_RAW);

    // `setsockopt` must fail with EPERM.
    int val = 1;
    EXPECT_EQ(setsockopt(fd_.get(), param.level, param.optname, &val, sizeof(val)), -1);
    EXPECT_EQ(errno, EPERM);
  });
}

TEST_P(PrivilegedSockOptTest, RawCapability) {
  auto param = GetParam();

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    // Drop the `NET_ADMIN` capability, but keep `NET_RAW`.
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);

    int val = 1;
    ASSERT_EQ(setsockopt(fd_.get(), param.level, param.optname, &val, sizeof(val)), 0)
        << strerror(errno);
  });
}

TEST_P(PrivilegedSockOptTest, AdminCapability) {
  auto param = GetParam();

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    // Drop the `NET_RAW` capability, but keep `NET_ADMIN`.
    test_helper::UnsetCapabilityEffective(CAP_NET_RAW);

    int val = 1;
    ASSERT_EQ(setsockopt(fd_.get(), param.level, param.optname, &val, sizeof(val)), 0)
        << strerror(errno);
  });
}

INSTANTIATE_TEST_SUITE_P(PrivilegedSockOpt, PrivilegedSockOptTest,
                         testing::Values(
                             // SO_MARK
                             PrivilegedSockOptParam{AF_INET, SOCK_STREAM, SOL_SOCKET, SO_MARK},
                             PrivilegedSockOptParam{AF_INET, SOCK_DGRAM, SOL_SOCKET, SO_MARK},
                             PrivilegedSockOptParam{AF_INET6, SOCK_STREAM, SOL_SOCKET, SO_MARK},
                             PrivilegedSockOptParam{AF_INET6, SOCK_DGRAM, SOL_SOCKET, SO_MARK},
                             // IP_TRANSPARENT
                             PrivilegedSockOptParam{AF_INET, SOCK_DGRAM, SOL_IP, IP_TRANSPARENT},
                             PrivilegedSockOptParam{AF_INET6, SOCK_DGRAM, SOL_IP, IP_TRANSPARENT}),
                         PrintPrivilegedSockOptParam);

class BpfTest : public testing::Test {
 protected:
  void SetUp() override {
    if (!test_helper::HasCapability(CAP_NET_RAW)) {
      GTEST_SKIP() << "Need CAP_NET_RAW to run BpfTest";
    }

    packet_socket_fd_ = fbl::unique_fd(socket(AF_PACKET, SOCK_RAW, 0));
    ASSERT_TRUE(packet_socket_fd_) << strerror(errno);
  }

  void AttachFilterAndBind(const sock_fprog& filter);
  void SendPacketAndCheckReceived(int domain, uint16_t dst_port, bool expected);

  fbl::unique_fd packet_socket_fd_;
};

void BpfTest::AttachFilterAndBind(const sock_fprog& filter) {
  // Attach the BPF filter before binding to ETH_P_ALL so no unfiltered packets
  // (e.g. asynchronous loopback ICMP errors from prior tests) can be queued
  // between bind() and setsockopt(SO_ATTACH_FILTER).
  ASSERT_EQ(
      setsockopt(packet_socket_fd_.get(), SOL_SOCKET, SO_ATTACH_FILTER, &filter, sizeof(filter)), 0)
      << strerror(errno);
  sockaddr_ll addr_ll = {
      .sll_family = AF_PACKET,
      .sll_protocol = htons(ETH_P_ALL),
  };
  ASSERT_EQ(bind(packet_socket_fd_.get(), reinterpret_cast<sockaddr*>(&addr_ll), sizeof(addr_ll)),
            0)
      << strerror(errno);
}

void BpfTest::SendPacketAndCheckReceived(int domain, uint16_t dst_port, bool expected) {
  sockaddr_in addr4 = {
      .sin_family = AF_INET,
      .sin_port = htons(dst_port),
      .sin_addr = {
          .s_addr = htonl(INADDR_LOOPBACK),
      },
  };
  sockaddr_in6 addr6 = {
      .sin6_family = AF_INET6,
      .sin6_port = htons(dst_port),
      .sin6_addr = IN6ADDR_LOOPBACK_INIT,
  };
  sockaddr* addr = domain == AF_INET6 ? reinterpret_cast<sockaddr*>(&addr6)
                                      : reinterpret_cast<sockaddr*>(&addr4);
  socklen_t addrlen = domain == AF_INET6 ? sizeof(addr6) : sizeof(addr4);

  const char data[] = "test message";
  fbl::unique_fd sendfd;
  ASSERT_TRUE(sendfd = fbl::unique_fd(socket(domain, SOCK_DGRAM, 0))) << strerror(errno);
  ASSERT_EQ(sendto(sendfd.get(), data, sizeof(data), 0, addr, addrlen),
            static_cast<int>(sizeof(data)))
      << strerror(errno);

  pollfd pfd = {
      .fd = packet_socket_fd_.get(),
      .events = POLLIN,
  };

  const int kPositiveCheckTimeoutMs = 10000;
  const int kNegativeCheckTimeoutMs = 1000;
  int timeout = expected ? kPositiveCheckTimeoutMs : kNegativeCheckTimeoutMs;
  int n = poll(&pfd, 1, timeout);
  ASSERT_GE(n, 0) << strerror(errno);
  if (expected) {
    ASSERT_EQ(n, 1);
    char buf[4096];
    ASSERT_GT(recv(packet_socket_fd_.get(), buf, sizeof(buf), 0), 0);

    // The packet was sent to loopback, so we expect to receive it twice.
    ASSERT_EQ(poll(&pfd, 1, 1000), 1);
    ASSERT_GT(recv(packet_socket_fd_.get(), buf, sizeof(buf), 0), 0);
  } else {
    ASSERT_EQ(n, 0);
  }
}

TEST_F(BpfTest, SoAttachFilter) {
  const uint16_t kTestDstPortIpv4 = 1234;
  const uint16_t kTestDstPortIpv6 = 1236;

  // This filter accepts IPv4 UDP packets on port kTestDstPortIpv4 and IPv6 UDP
  // packets on port kTestDstPortIpv6.
  static sock_filter filter_code[] = {
      // Load the protocol.
      BPF_STMT(BPF_LD | BPF_H | BPF_ABS, (__u32)SKF_AD_OFF + SKF_AD_PROTOCOL),

      // Check if this is IPv4, skip below otherwise.
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, ETHERTYPE_IP, 0, 8),

      // Check that the protocol is UDP.
      BPF_STMT(BPF_LD | BPF_B | BPF_ABS, (__u32)SKF_NET_OFF + 9),

      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, IPPROTO_UDP, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, 0),

      // Get the IP header length.
      BPF_STMT(BPF_LDX | BPF_B | BPF_MSH, (__u32)SKF_NET_OFF),

      // Check the destination port.
      BPF_STMT(BPF_LD | BPF_H | BPF_IND, (__u32)SKF_NET_OFF + 2),

      // Reject if not kTestDstPortIpv4.
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, kTestDstPortIpv4, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, 0),

      // Accept.
      BPF_STMT(BPF_RET | BPF_K, 0xFFFFFFFF),

      // Check if this is IPv6.
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, ETHERTYPE_IPV6, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, 0),

      // Check the protocol is UDP.
      BPF_STMT(BPF_LD | BPF_B | BPF_ABS, (__u32)SKF_NET_OFF + 6),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, IPPROTO_UDP, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, 0),

      // Load destination port, assuming standard, 40-byte IPv6 packet.
      BPF_STMT(BPF_LD | BPF_H | BPF_ABS, (__u32)SKF_NET_OFF + 42),

      // Check destination port.
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, kTestDstPortIpv6, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, 0),

      // Accept.
      BPF_STMT(BPF_RET | BPF_K, 0xFFFFFFFF),
  };

  static const sock_fprog filter = {
      sizeof(filter_code) / sizeof(filter_code[0]),
      filter_code,
  };

  ASSERT_NO_FATAL_FAILURE(AttachFilterAndBind(filter));

  ASSERT_NO_FATAL_FAILURE(SendPacketAndCheckReceived(AF_INET, kTestDstPortIpv4, true));
  ASSERT_NO_FATAL_FAILURE(SendPacketAndCheckReceived(AF_INET6, kTestDstPortIpv6, true));
  ASSERT_NO_FATAL_FAILURE(SendPacketAndCheckReceived(AF_INET, kTestDstPortIpv6, false));
  ASSERT_NO_FATAL_FAILURE(SendPacketAndCheckReceived(AF_INET6, kTestDstPortIpv4, false));
}

TEST_F(BpfTest, SoAttachFilterBpfLen) {
  constexpr uint16_t kTestDstPortIpv4 = 1235;

  static sock_filter filter_code[] = {
      // Check if this is IPv4.
      BPF_STMT(BPF_LD | BPF_H | BPF_ABS, (__u32)SKF_AD_OFF + SKF_AD_PROTOCOL),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, ETHERTYPE_IP, 0, 6),

      // Check that the protocol is UDP.
      BPF_STMT(BPF_LD | BPF_B | BPF_ABS, (__u32)SKF_NET_OFF + 9),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, IPPROTO_UDP, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, 0),

      // Get the IP header length.
      BPF_STMT(BPF_LDX | BPF_B | BPF_MSH, (__u32)SKF_NET_OFF),

      // Check the destination port.
      BPF_STMT(BPF_LD | BPF_H | BPF_IND, (__u32)SKF_NET_OFF + 2),
      BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, kTestDstPortIpv4, 1, 0),
      BPF_STMT(BPF_RET | BPF_K, 0),

      // Accept up to packet length loaded via BPF_LEN.
      BPF_STMT(BPF_LDX | BPF_W | BPF_LEN, 0),
      BPF_STMT(BPF_LD | BPF_W | BPF_LEN, 0),
      BPF_STMT(BPF_RET | BPF_A, 0),
  };

  static const sock_fprog filter = {
      sizeof(filter_code) / sizeof(filter_code[0]),
      filter_code,
  };

  ASSERT_NO_FATAL_FAILURE(AttachFilterAndBind(filter));

  ASSERT_NO_FATAL_FAILURE(SendPacketAndCheckReceived(AF_INET, kTestDstPortIpv4, true));
}

TEST_F(BpfTest, SoAttachFilterPktType) {
  constexpr uint16_t kTestDstPortIpv4 = 1237;

  auto make_filter = [](uint8_t packet_type) -> std::vector<sock_filter> {
    return {
        // Check packet type == packet_type.
        BPF_STMT(BPF_LD | BPF_B | BPF_ABS, (__u32)SKF_AD_OFF + SKF_AD_PKTTYPE),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, packet_type, 0, 8),

        // Check if this is IPv4.
        BPF_STMT(BPF_LD | BPF_H | BPF_ABS, (__u32)SKF_AD_OFF + SKF_AD_PROTOCOL),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, ETHERTYPE_IP, 0, 6),

        // Check that the protocol is UDP.
        BPF_STMT(BPF_LD | BPF_B | BPF_ABS, (__u32)SKF_NET_OFF + 9),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, IPPROTO_UDP, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, 0),

        // Get the IP header length.
        BPF_STMT(BPF_LDX | BPF_B | BPF_MSH, (__u32)SKF_NET_OFF),

        // Check the destination port.
        BPF_STMT(BPF_LD | BPF_H | BPF_IND, (__u32)SKF_NET_OFF + 2),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, kTestDstPortIpv4, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, 0),

        // Accept.
        BPF_STMT(BPF_RET | BPF_K, 0xFFFFFFFF),
    };
  };

  // This filter accepts IPv4 UDP packets on port kTestDstPortIpv4 only if they are PACKET_OUTGOING.
  std::vector<sock_filter> filter_outgoing_code = make_filter(PACKET_OUTGOING);
  const sock_fprog filter_outgoing = {
      .len = static_cast<unsigned short>(filter_outgoing_code.size()),
      .filter = filter_outgoing_code.data(),
  };

  ASSERT_NO_FATAL_FAILURE(AttachFilterAndBind(filter_outgoing));

  // Send a packet to loopback. When sent to loopback without a filter, the packet is captured twice
  // (once as PACKET_OUTGOING on egress, once as PACKET_HOST on ingress). With the filter above,
  // only the outgoing packet is received.
  sockaddr_in addr4 = {
      .sin_family = AF_INET,
      .sin_port = htons(kTestDstPortIpv4),
      .sin_addr = {
          .s_addr = htonl(INADDR_LOOPBACK),
      },
  };

  const char data[] = "test message";
  fbl::unique_fd sendfd;
  ASSERT_TRUE(sendfd = fbl::unique_fd(socket(AF_INET, SOCK_DGRAM, 0))) << strerror(errno);
  ASSERT_EQ(sendto(sendfd.get(), data, sizeof(data), 0, reinterpret_cast<sockaddr*>(&addr4),
                   sizeof(addr4)),
            static_cast<int>(sizeof(data)))
      << strerror(errno);

  pollfd pfd = {
      .fd = packet_socket_fd_.get(),
      .events = POLLIN,
  };

  ASSERT_EQ(poll(&pfd, 1, 10000), 1);
  char buf[4096];
  ASSERT_GT(recv(packet_socket_fd_.get(), buf, sizeof(buf), 0), 0);

  // The second packet (PACKET_HOST on ingress) should be dropped by the filter.
  ASSERT_EQ(poll(&pfd, 1, 1000), 0);

  // Now test with PACKET_HOST filter.
  std::vector<sock_filter> filter_host_code = make_filter(PACKET_HOST);
  const sock_fprog filter_host = {
      .len = static_cast<unsigned short>(filter_host_code.size()),
      .filter = filter_host_code.data(),
  };

  ASSERT_EQ(setsockopt(packet_socket_fd_.get(), SOL_SOCKET, SO_ATTACH_FILTER, &filter_host,
                       sizeof(filter_host)),
            0);

  ASSERT_EQ(sendto(sendfd.get(), data, sizeof(data), 0, reinterpret_cast<sockaddr*>(&addr4),
                   sizeof(addr4)),
            static_cast<int>(sizeof(data)))
      << strerror(errno);

  ASSERT_EQ(poll(&pfd, 1, 10000), 1);
  ASSERT_GT(recv(packet_socket_fd_.get(), buf, sizeof(buf), 0), 0);

  // Egress packet was dropped, only one packet (PACKET_HOST on ingress) received.
  ASSERT_EQ(poll(&pfd, 1, 1000), 0);
}

TEST(IpTables, IpTablesAdminCap) {
  if (!test_helper::HasCapability(CAP_NET_ADMIN)) {
    GTEST_SKIP() << "Need CAP_NET_ADMIN to access iptables";
  }

  fbl::unique_fd sock;
  ASSERT_TRUE(sock = fbl::unique_fd(socket(AF_INET, SOCK_RAW, IPPROTO_ICMP))) << strerror(errno);

  struct xt_get_revision optval = {};
  strncpy(optval.name, "REDIRECT", sizeof(optval.name));
  optval.revision = 0;

  socklen_t optval_size = sizeof(optval);
  ASSERT_EQ(getsockopt(sock.get(), SOL_IP, IPT_SO_GET_REVISION_TARGET, &optval, &optval_size), 0);

  test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);

  ASSERT_EQ(getsockopt(sock.get(), SOL_IP, IPT_SO_GET_REVISION_TARGET, &optval, &optval_size), -1);
  EXPECT_EQ(errno, EPERM);

  test_helper::SetCapabilityEffective(CAP_NET_ADMIN);
}

// Helper to override `/proc/sys/net/ipv4/ping_group_range`.
class IcmpPingGidOverride {
 public:
  static constexpr char FILE_NAME[] = "/proc/sys/net/ipv4/ping_group_range";

  IcmpPingGidOverride() {
    {
      // First check that the file is writable.
      std::ofstream outfile(FILE_NAME);
      can_override_ = outfile.is_open();
    }

    if (can_override_) {
      std::tie(original_min_gid_, original_max_gid_) = Get();
    }
  }
  ~IcmpPingGidOverride() {
    if (can_override_) {
      Set(original_min_gid_, original_max_gid_);
    }
  }

  bool can_override() { return can_override_; }

  std::pair<gid_t, gid_t> Get() {
    std::ifstream ping_group_range_file(FILE_NAME);
    EXPECT_TRUE(ping_group_range_file.is_open()) << strerror(errno);
    gid_t min, max;
    ping_group_range_file >> min >> max;
    return std::make_pair(min, max);
  }

  void Set(gid_t min, gid_t max) {
    std::ofstream ping_group_range_file(FILE_NAME);
    ASSERT_TRUE(ping_group_range_file.is_open()) << strerror(errno);
    ping_group_range_file << min << " " << max;
    ping_group_range_file.close();
    EXPECT_FALSE(ping_group_range_file.fail());
  }

  void SetMin(gid_t min) {
    std::ofstream ping_group_range_file(FILE_NAME);
    ASSERT_TRUE(ping_group_range_file.is_open()) << strerror(errno);
    ping_group_range_file << min;
    ping_group_range_file.close();
    EXPECT_FALSE(ping_group_range_file.fail());
  }

 private:
  bool can_override_ = false;
  gid_t original_min_gid_ = 0;
  gid_t original_max_gid_ = 0;
};

class IcmpPingSocket : public testing::Test {
 protected:
  void SetUp() override {
    if (!test_helper::HasCapability(CAP_SETGID)) {
      GTEST_SKIP() << "Need CAP_SET_GID to access iptables";
    }

    if (!gid_range_.can_override()) {
      GTEST_SKIP() << "Need writable " << IcmpPingGidOverride::FILE_NAME;
    }
  }

  int TryCreateSocket(bool use_v6 = false) {
    fbl::unique_fd sock(
        socket(use_v6 ? AF_INET6 : AF_INET, SOCK_DGRAM,
               use_v6 ? static_cast<int>(IPPROTO_ICMPV6) : static_cast<int>(IPPROTO_ICMP)));
    if (sock) {
      return 0;
    } else {
      return -errno;
    }
  }

  void TestWriteRangeFail(const char contents[]) {
    std::ofstream ping_group_range_file(IcmpPingGidOverride::FILE_NAME);
    ASSERT_TRUE(ping_group_range_file.is_open()) << strerror(errno);
    ping_group_range_file << contents;
    ping_group_range_file.close();
    EXPECT_TRUE(ping_group_range_file.fail());
  }

  void TryCreateSocketWithGid(gid_t gid, int expected_result, bool use_v6 = false) {
    SCOPED_TRACE(fxl::StringPrintf("GID: %d", gid));
    ASSERT_EQ(setegid(gid), 0) << strerror(errno);
    ASSERT_EQ(TryCreateSocket(use_v6), expected_result);
  }

  IcmpPingGidOverride gid_range_;
};

TEST_F(IcmpPingSocket, UpdateGidRange) {
  gid_range_.Set(10, 100);
  ASSERT_EQ(gid_range_.Get(), std::make_pair(10, 100));

  gid_range_.Set(10, 0);
  ASSERT_EQ(gid_range_.Get(), std::make_pair(1, 0));

  gid_range_.Set(10, 30);
  ASSERT_EQ(gid_range_.Get(), std::make_pair(10, 30));

  gid_range_.SetMin(20);
  ASSERT_EQ(gid_range_.Get(), std::make_pair(20, 30));

  gid_range_.SetMin(30);
  ASSERT_EQ(gid_range_.Get(), std::make_pair(30, 30));

  gid_range_.SetMin(31);
  ASSERT_EQ(gid_range_.Get(), std::make_pair(1, 0));
}

TEST_F(IcmpPingSocket, CreateSocket) {
  gid_t original_gid = getegid();

  gid_range_.Set(10, 100);

  TryCreateSocketWithGid(9, -EACCES);
  TryCreateSocketWithGid(10, 0);
  TryCreateSocketWithGid(50, 0);
  TryCreateSocketWithGid(100, 0);
  TryCreateSocketWithGid(101, -EACCES);

  ASSERT_EQ(setegid(original_gid), 0) << strerror(errno);
}

TEST_F(IcmpPingSocket, CreateSocketV6) {
  gid_t original_gid = getegid();

  gid_range_.Set(10, 100);

  TryCreateSocketWithGid(9, -EACCES, true);
  TryCreateSocketWithGid(10, 0, true);
  TryCreateSocketWithGid(50, 0, true);
  TryCreateSocketWithGid(100, 0, true);
  TryCreateSocketWithGid(101, -EACCES, true);

  ASSERT_EQ(setegid(original_gid), 0) << strerror(errno);
}

// Verifies that attempts to write an out-of-range value to the
// `ping_group_range` file are rejected. Starnix and current versions of Linux
// (e.g. 6.12) allow any values in range [0, 2^32-2] (i.e. any uint32_t, except
// UINT32_MAX). Older Linux versions (e.g. 5.15) allow only values in range
// [0, 2^31-1] (i.e. non-negative int32_t), which will cause this test to fail.
TEST_F(IcmpPingSocket, SetInvalid) {
  TestWriteRangeFail("---");
  // Min and max cannot be higher than 2^32-2.
  TestWriteRangeFail("0 4294967295");
  TestWriteRangeFail("0 4294967296");
  TestWriteRangeFail("4294967295 0");
  TestWriteRangeFail("4294967296 0");

  // We should be able to set both values to 2^32-2.
  gid_range_.Set(0, 4294967294);
  gid_range_.Set(4294967294, 0);
}

TEST(InetSocket, BindToDevice) {
  const int lo_index = static_cast<int>(if_nametoindex("lo"));
  ASSERT_GT(lo_index, 0) << strerror(errno);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([lo_index] {
    test_helper::DropAllCapabilities();

    constexpr char kLoopback[] = "lo";
    constexpr char kMissing[] = "no_such_dev";
    constexpr char kEmpty[] = "";
    const int kZeroIndex = 0;

    for (int domain : {AF_INET, AF_INET6}) {
      for (int type : {SOCK_STREAM, SOCK_DGRAM}) {
        SCOPED_TRACE(fxl::StringPrintf("domain=%d type=%d", domain, type));

        fbl::unique_fd sock(socket(domain, type, 0));
        ASSERT_TRUE(sock.is_valid()) << strerror(errno);

        // Clearing an unbound socket does not require CAP_NET_RAW.
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kEmpty, 0),
                    SyscallSucceeds());
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kEmpty, sizeof(kEmpty)),
                    SyscallSucceeds());
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, nullptr, 0),
                    SyscallSucceeds());
        EXPECT_THAT(
            setsockopt(sock.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &kZeroIndex, sizeof(kZeroIndex)),
            SyscallSucceeds());

        // Failed bind on an unbound socket must return ENODEV and leave it unbound.
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kMissing, sizeof(kMissing)),
                    SyscallFailsWithErrno(ENODEV));

        // Binding an unbound socket with a non-NUL-terminated device name succeeds without
        // CAP_NET_RAW and marks the socket as bound.
        fbl::unique_fd sock_unterminated(socket(domain, type, 0));
        ASSERT_TRUE(sock_unterminated.is_valid()) << strerror(errno);
        ASSERT_THAT(setsockopt(sock_unterminated.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback,
                               sizeof(kLoopback) - 1),
                    SyscallSucceeds());
        EXPECT_THAT(setsockopt(sock_unterminated.get(), SOL_SOCKET, SO_BINDTODEVICE, kEmpty, 0),
                    SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(setsockopt(sock_unterminated.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback,
                               sizeof(kLoopback) - 1),
                    SyscallFailsWithErrno(EPERM));

        // Binding an unbound socket via SO_BINDTODEVICE succeeds without CAP_NET_RAW (Linux 5.7+).
        ASSERT_THAT(
            setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
            SyscallSucceeds());

        // Once bound, rebinding (even to the same device) or clearing requires CAP_NET_RAW.
        EXPECT_THAT(
            setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
            SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kEmpty, sizeof(kEmpty)),
                    SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, nullptr, 0),
                    SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(
            setsockopt(sock.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &lo_index, sizeof(lo_index)),
            SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(
            setsockopt(sock.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &kZeroIndex, sizeof(kZeroIndex)),
            SyscallFailsWithErrno(EPERM));

        // Argument validation errors (EINVAL/EFAULT) take precedence over EPERM.
        uint16_t short_idx = 0;
        EXPECT_THAT(
            setsockopt(sock.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &short_idx, sizeof(short_idx)),
            SyscallFailsWithErrno(EINVAL));
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, nullptr, 4),
                    SyscallFailsWithErrno(EFAULT));
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTOIFINDEX, nullptr, sizeof(int)),
                    SyscallFailsWithErrno(EFAULT));

        // Binding a fresh unbound socket via SO_BINDTOIFINDEX also succeeds without CAP_NET_RAW,
        // and subsequently requires CAP_NET_RAW to rebind or clear.
        fbl::unique_fd sock_by_index(socket(domain, type, 0));
        ASSERT_TRUE(sock_by_index.is_valid()) << strerror(errno);
        ASSERT_THAT(setsockopt(sock_by_index.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &lo_index,
                               sizeof(lo_index)),
                    SyscallSucceeds());
        EXPECT_THAT(setsockopt(sock_by_index.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &lo_index,
                               sizeof(lo_index)),
                    SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(setsockopt(sock_by_index.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &kZeroIndex,
                               sizeof(kZeroIndex)),
                    SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(setsockopt(sock_by_index.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback,
                               sizeof(kLoopback)),
                    SyscallFailsWithErrno(EPERM));
        EXPECT_THAT(
            setsockopt(sock_by_index.get(), SOL_SOCKET, SO_BINDTODEVICE, kEmpty, sizeof(kEmpty)),
            SyscallFailsWithErrno(EPERM));
      }
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

void StartLoopbackTcpListenerAndConnect(const char* bind_device, bool reuse_addr,
                                        fbl::unique_fd& listener, fbl::unique_fd& client) {
  listener.reset(socket(AF_INET, SOCK_STREAM, 0));
  ASSERT_TRUE(listener.is_valid()) << strerror(errno);

  if (reuse_addr) {
    int one = 1;
    ASSERT_THAT(setsockopt(listener.get(), SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)),
                SyscallSucceeds());
  }

  if (bind_device != nullptr) {
    ASSERT_THAT(setsockopt(listener.get(), SOL_SOCKET, SO_BINDTODEVICE, bind_device,
                           static_cast<socklen_t>(strlen(bind_device) + 1)),
                SyscallSucceeds());
  }

  sockaddr_in addr = {
      .sin_family = AF_INET,
      .sin_port = 0,
      .sin_addr = {.s_addr = htonl(INADDR_LOOPBACK)},
  };
  ASSERT_THAT(bind(listener.get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)),
              SyscallSucceeds());
  socklen_t addr_len = sizeof(addr);
  ASSERT_THAT(getsockname(listener.get(), reinterpret_cast<sockaddr*>(&addr), &addr_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(listener.get(), 1), SyscallSucceeds());

  client.reset(socket(AF_INET, SOCK_STREAM, 0));
  ASSERT_TRUE(client.is_valid()) << strerror(errno);
  ASSERT_THAT(HANDLE_EINTR(connect(client.get(), reinterpret_cast<sockaddr*>(&addr), addr_len)),
              SyscallSucceeds());

  pollfd pfd = {.fd = listener.get(), .events = POLLIN, .revents = 0};
  ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 5000)), SyscallSucceedsWithValue(1));
  ASSERT_NE(static_cast<unsigned int>(pfd.revents) & static_cast<unsigned int>(POLLIN), 0u);
}

void CreateAcceptedLoopbackTcpSocket(const char* bind_device, fbl::unique_fd& listener,
                                     fbl::unique_fd& client, fbl::unique_fd& accepted) {
  ASSERT_NO_FATAL_FAILURE(
      StartLoopbackTcpListenerAndConnect(bind_device, /*reuse_addr=*/false, listener, client));
  accepted.reset(HANDLE_EINTR(accept(listener.get(), nullptr, nullptr)));
  ASSERT_TRUE(accepted.is_valid()) << strerror(errno);
}

TEST(InetSocket, BindToDeviceLengthCappedAtIfnamsiz) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::DropAllCapabilities();

    // Non-NUL-terminated buffer of length >= IFNAMSIZ (e.g. a struct ifreq without a NUL byte in
    // the first IFNAMSIZ bytes) must be truncated to IFNAMSIZ - 1 and fail with ENODEV rather
    // than EINVAL.
    char non_nul[IFNAMSIZ + 4];
    memset(non_nul, 'a', sizeof(non_nul));
    for (int type : {SOCK_DGRAM, SOCK_STREAM}) {
      SCOPED_TRACE(type);
      fbl::unique_fd sock(socket(AF_INET, type, 0));
      ASSERT_TRUE(sock.is_valid()) << strerror(errno);
      EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, non_nul, IFNAMSIZ),
                  SyscallFailsWithErrno(ENODEV));
      EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, non_nul, sizeof(non_nul)),
                  SyscallFailsWithErrno(ENODEV));
    }

    // optlen > IFNAMSIZ with "lo\0" placed exactly IFNAMSIZ - 1 readable bytes before a PROT_NONE
    // guard page must clamp the read to IFNAMSIZ - 1 and succeed without EFAULT.
    const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    auto mapping_res = test_helper::ScopedMMap::MMapAnon(2 * page_size);
    ASSERT_TRUE(mapping_res.is_ok()) << strerror(mapping_res.error_value());
    test_helper::ScopedMMap mapping = std::move(mapping_res.value());
    ASSERT_THAT(mprotect(static_cast<char*>(mapping.mapping()) + page_size, page_size, PROT_NONE),
                SyscallSucceeds());

    char* near_end = static_cast<char*>(mapping.mapping()) + page_size - (IFNAMSIZ - 1);
    memset(near_end, 0, IFNAMSIZ - 1);
    memcpy(near_end, "lo", 3);

    for (int type : {SOCK_DGRAM, SOCK_STREAM}) {
      SCOPED_TRACE(type);
      fbl::unique_fd sock(socket(AF_INET, type, 0));
      ASSERT_TRUE(sock.is_valid()) << strerror(errno);
      ASSERT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, near_end, IFNAMSIZ + 16),
                  SyscallSucceeds());
      EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0),
                  SyscallFailsWithErrno(EPERM));
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(InetSocket, BindToDeviceAcceptedSocketInheritsBinding) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::DropAllCapabilities();

    constexpr char kLoopback[] = "lo";
    fbl::unique_fd listener;
    fbl::unique_fd client;
    fbl::unique_fd accepted;
    ASSERT_NO_FATAL_FAILURE(CreateAcceptedLoopbackTcpSocket(kLoopback, listener, client, accepted));

    // Accepted sockets inherit the listener's device binding, so modifying or clearing it requires
    // CAP_NET_RAW.
    const int kZeroIndex = 0;
    EXPECT_THAT(setsockopt(accepted.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(
        setsockopt(accepted.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
        SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(
        setsockopt(accepted.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &kZeroIndex, sizeof(kZeroIndex)),
        SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(InetSocket, BindToDeviceQueuedAcceptPreservesSynTimeBinding) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_NET_RAW}));

  constexpr char kLoopback[] = "lo";

  // 1. Listener bound to "lo", connection queued, then listener cleared before accept(): accepted
  //    socket remains bound to "lo", so an unprivileged caller cannot clear or rebind it.
  //    Enable SO_REUSEADDR so Netstack3 permits updating the listener's bound device while a
  //    queued connection shares the same (addr, port).
  {
    fbl::unique_fd listener;
    fbl::unique_fd client;
    ASSERT_NO_FATAL_FAILURE(
        StartLoopbackTcpListenerAndConnect(kLoopback, /*reuse_addr=*/true, listener, client));
    ASSERT_THAT(setsockopt(listener.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallSucceeds());

    fbl::unique_fd accepted(HANDLE_EINTR(accept(listener.get(), nullptr, nullptr)));
    ASSERT_TRUE(accepted.is_valid()) << strerror(errno);

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([fd = accepted.get(), kLoopback] {
      test_helper::DropAllCapabilities();
      EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                  SyscallFailsWithErrno(EPERM));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  // 2. Listener unbound, connection queued, then listener bound to "lo" before accept(): accepted
  //    socket remains unbound, so an unprivileged caller can bind it once.
  {
    fbl::unique_fd listener;
    fbl::unique_fd client;
    ASSERT_NO_FATAL_FAILURE(
        StartLoopbackTcpListenerAndConnect(nullptr, /*reuse_addr=*/true, listener, client));
    ASSERT_THAT(
        setsockopt(listener.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
        SyscallSucceeds());

    fbl::unique_fd accepted(HANDLE_EINTR(accept(listener.get(), nullptr, nullptr)));
    ASSERT_TRUE(accepted.is_valid()) << strerror(errno);

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([fd = accepted.get(), kLoopback] {
      test_helper::DropAllCapabilities();
      ASSERT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                  SyscallSucceeds());
      EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallFailsWithErrno(EPERM));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

TEST(InetSocket, BindToDeviceWithCapNetRawCanRebindAndClear) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_NET_RAW}));

  const int lo_index = static_cast<int>(if_nametoindex("lo"));
  ASSERT_GT(lo_index, 0) << strerror(errno);

  constexpr char kLoopback[] = "lo";
  constexpr char kMissing[] = "no_such_dev";
  const int kZeroIndex = 0;

  for (int type : {SOCK_STREAM, SOCK_DGRAM}) {
    SCOPED_TRACE(type);

    fbl::unique_fd sock(socket(AF_INET, type, 0));
    ASSERT_TRUE(sock.is_valid()) << strerror(errno);

    // Bind, rebind, and fail to rebind to a missing device with CAP_NET_RAW.
    ASSERT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                SyscallSucceeds());
    EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                SyscallSucceeds());
    EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &lo_index, sizeof(lo_index)),
                SyscallSucceeds());
    EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kMissing, sizeof(kMissing)),
                SyscallFailsWithErrno(ENODEV));

    // After a failed privileged bind, the socket remains bound so an unprivileged child still gets
    // EPERM when attempting to clear it.
    {
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([fd = sock.get()] {
        test_helper::DropAllCapabilities();
        EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0),
                    SyscallFailsWithErrno(EPERM));
      });
      ASSERT_TRUE(helper.WaitForChildren());
    }

    // Clear via SO_BINDTODEVICE with CAP_NET_RAW; an unprivileged child can now bind it again.
    ASSERT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallSucceeds());
    {
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([fd = sock.get(), kLoopback] {
        test_helper::DropAllCapabilities();
        ASSERT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                    SyscallSucceeds());
        EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0),
                    SyscallFailsWithErrno(EPERM));
      });
      ASSERT_TRUE(helper.WaitForChildren());
    }

    // Clear via SO_BINDTOIFINDEX(0) with CAP_NET_RAW; an unprivileged child can bind by index.
    ASSERT_THAT(
        setsockopt(sock.get(), SOL_SOCKET, SO_BINDTOIFINDEX, &kZeroIndex, sizeof(kZeroIndex)),
        SyscallSucceeds());
    {
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([fd = sock.get(), lo_index] {
        test_helper::DropAllCapabilities();
        ASSERT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTOIFINDEX, &lo_index, sizeof(lo_index)),
                    SyscallSucceeds());
        EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTOIFINDEX, &lo_index, sizeof(lo_index)),
                    SyscallFailsWithErrno(EPERM));
      });
      ASSERT_TRUE(helper.WaitForChildren());
    }
  }

  // With CAP_NET_RAW, clearing an inherited device binding on an accepted TCP socket succeeds and
  // allows a subsequent unprivileged bind.
  fbl::unique_fd listener;
  fbl::unique_fd client;
  fbl::unique_fd accepted;
  ASSERT_NO_FATAL_FAILURE(CreateAcceptedLoopbackTcpSocket(kLoopback, listener, client, accepted));

  ASSERT_THAT(setsockopt(accepted.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallSucceeds());
  {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([fd = accepted.get(), kLoopback] {
      test_helper::DropAllCapabilities();
      ASSERT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                  SyscallSucceeds());
      EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallFailsWithErrno(EPERM));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

TEST(InetSocket, BindToDeviceConcurrentUnprivilegedBind) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::DropAllCapabilities();

    constexpr char kLoopback[] = "lo";
    for (int type : {SOCK_DGRAM, SOCK_STREAM}) {
      SCOPED_TRACE(type);
      for (int iter = 0; iter < 20; ++iter) {
        fbl::unique_fd sock(socket(AF_INET, type, 0));
        ASSERT_TRUE(sock.is_valid()) << strerror(errno);

        std::atomic<int> ready{0};
        std::atomic<bool> start{false};
        int res[2] = {-1, -1};
        int err[2] = {0, 0};

        auto worker = [&](int idx) {
          ready.fetch_add(1, std::memory_order_acq_rel);
          while (!start.load(std::memory_order_acquire)) {
            std::this_thread::yield();
          }
          res[idx] =
              setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback));
          err[idx] = res[idx] == 0 ? 0 : errno;
        };

        std::thread t0(worker, 0);
        std::thread t1(worker, 1);
        auto cleanup_threads = fit::defer([&] {
          start.store(true, std::memory_order_release);
          if (t0.joinable()) {
            t0.join();
          }
          if (t1.joinable()) {
            t1.join();
          }
        });
        while (ready.load(std::memory_order_acquire) < 2) {
          std::this_thread::yield();
        }
        cleanup_threads.call();

        int successes = (res[0] == 0 ? 1 : 0) + (res[1] == 0 ? 1 : 0);
        int eperms = ((res[0] == -1 && err[0] == EPERM) ? 1 : 0) +
                     ((res[1] == -1 && err[1] == EPERM) ? 1 : 0);
        EXPECT_EQ(successes, 1) << "res=[" << res[0] << "," << res[1] << "] err=[" << err[0] << ","
                                << err[1] << "]";
        EXPECT_EQ(eperms, 1) << "res=[" << res[0] << "," << res[1] << "] err=[" << err[0] << ","
                             << err[1] << "]";
        EXPECT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0),
                    SyscallFailsWithErrno(EPERM));
      }
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(InetSocket, BindToDeviceConcurrentPrivilegedAndUnprivileged) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_NET_RAW}));

  constexpr char kLoopback[] = "lo";
  for (int type : {SOCK_DGRAM, SOCK_STREAM}) {
    SCOPED_TRACE(type);
    fbl::unique_fd sock(socket(AF_INET, type, 0));
    ASSERT_TRUE(sock.is_valid()) << strerror(errno);

    test_helper::Rendezvous unpriv_ready = test_helper::MakeRendezvous();
    std::atomic<bool> stop{false};
    std::atomic<int> unexpected_errno{0};

    std::thread unpriv_thread([fd = sock.get(), kLoopback, poker = std::move(unpriv_ready.poker),
                               &stop, &unexpected_errno] mutable {
      test_helper::DropAllCapabilities();
      poker.poke();
      int i = 0;
      while (!stop.load(std::memory_order_acquire)) {
        int rc = (i++ % 2 == 0)
                     ? setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0)
                     : setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback));
        if (rc != 0 && errno != EPERM) {
          unexpected_errno.store(errno, std::memory_order_release);
          break;
        }
      }
    });
    auto cleanup_unpriv = fit::defer([&] {
      stop.store(true, std::memory_order_release);
      if (unpriv_thread.joinable()) {
        unpriv_thread.join();
      }
    });

    unpriv_ready.holder.hold();
    for (int i = 0; i < 50; ++i) {
      ASSERT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                  SyscallSucceeds());
      ASSERT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallSucceeds());
    }
    cleanup_unpriv.call();
    ASSERT_EQ(unexpected_errno.load(std::memory_order_acquire), 0);

    // Verify tracked state remains consistent with the socket after concurrent bind/clear traffic.
    ASSERT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                SyscallSucceeds());
    {
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([fd = sock.get()] {
        test_helper::DropAllCapabilities();
        EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0),
                    SyscallFailsWithErrno(EPERM));
      });
      ASSERT_TRUE(helper.WaitForChildren());
    }

    ASSERT_THAT(setsockopt(sock.get(), SOL_SOCKET, SO_BINDTODEVICE, "", 0), SyscallSucceeds());
    {
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([fd = sock.get(), kLoopback] {
        test_helper::DropAllCapabilities();
        ASSERT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, kLoopback, sizeof(kLoopback)),
                    SyscallSucceeds());
        EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "", 0),
                    SyscallFailsWithErrno(EPERM));
      });
      ASSERT_TRUE(helper.WaitForChildren());
    }
  }
}

class ReusePortSharingTest : public testing::Test {
 protected:
  void SetUp() override {
    if (!test_helper::HasCapability(CAP_SETUID)) {
      GTEST_SKIP() << "Need CAP_SETUID to access seteuid()";
    }
  }

  void SetReusePort(int fd) {
    int optval = 1;
    EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_REUSEPORT, &optval, sizeof(optval)),
                SyscallSucceeds());
  }
};

TEST_F(ReusePortSharingTest, ReusePortSharing) {
  struct sockaddr_in addr;
  addr.sin_family = AF_INET;
  addr.sin_port = htons(12345);
  addr.sin_addr.s_addr = htonl(INADDR_ANY);

  // Bind first socket from UID=1.
  EXPECT_THAT(seteuid(1), SyscallSucceeds());
  fbl::unique_fd sock1;
  EXPECT_TRUE(sock1 = fbl::unique_fd(socket(AF_INET, SOCK_DGRAM, 0))) << strerror(errno);
  SetReusePort(sock1.get());
  EXPECT_THAT(bind(sock1.get(), (struct sockaddr*)(&addr), sizeof(addr)), SyscallSucceeds());

  {
    // Should be able to bind another socket from the same UID.
    fbl::unique_fd sock2;
    EXPECT_TRUE(sock2 = fbl::unique_fd(socket(AF_INET, SOCK_DGRAM, 0))) << strerror(errno);
    SetReusePort(sock2.get());
    EXPECT_THAT(bind(sock2.get(), (struct sockaddr*)(&addr), sizeof(addr)), SyscallSucceeds());
  }

  // Restore `CAP_SETUID`, otherwise `seteuid()` will fail.
  test_helper::SetCapabilityEffective(CAP_SETUID);

  EXPECT_THAT(seteuid(2), SyscallSucceeds());

  fbl::unique_fd sock3;
  EXPECT_TRUE(sock3 = fbl::unique_fd(socket(AF_INET, SOCK_DGRAM, 0))) << strerror(errno);
  SetReusePort(sock3.get());

  // Should not be able to bind another socket from a different UID.
  EXPECT_THAT(bind(sock3.get(), (struct sockaddr*)(&addr), sizeof(addr)),
              SyscallFailsWithErrno(EADDRINUSE));

  // Restore original uid.
  EXPECT_THAT(setresuid(0, 0, 0), SyscallSucceeds());
}

TEST(InetSocket, UdpLocalBroadcast) {
  auto set_int_sockopt = [](int fd, int level, int optname, int val) {
    ASSERT_THAT(setsockopt(fd, level, optname, &val, sizeof(val)), SyscallSucceeds());
  };
  auto set_recv_timeout = [](int fd) {
    timeval tv = {.tv_sec = 5, .tv_usec = 0};
    ASSERT_THAT(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)), SyscallSucceeds());
  };

  // Bind two UDP sockets to 0.0.0.0:<port> with SO_REUSEADDR and SO_BROADCAST.
  fbl::unique_fd receiver1(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_TRUE(receiver1.is_valid()) << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(set_int_sockopt(receiver1.get(), SOL_SOCKET, SO_REUSEADDR, 1));
  ASSERT_NO_FATAL_FAILURE(set_int_sockopt(receiver1.get(), SOL_SOCKET, SO_BROADCAST, 1));
  ASSERT_NO_FATAL_FAILURE(set_recv_timeout(receiver1.get()));

  sockaddr_in bind_addr = {
      .sin_family = AF_INET,
      .sin_port = 0,
      .sin_addr = {.s_addr = htonl(INADDR_ANY)},
  };
  ASSERT_THAT(
      bind(receiver1.get(), reinterpret_cast<const sockaddr*>(&bind_addr), sizeof(bind_addr)),
      SyscallSucceeds());
  socklen_t bind_addr_len = sizeof(bind_addr);
  ASSERT_THAT(getsockname(receiver1.get(), reinterpret_cast<sockaddr*>(&bind_addr), &bind_addr_len),
              SyscallSucceeds());
  ASSERT_EQ(bind_addr_len, sizeof(bind_addr));
  ASSERT_NE(bind_addr.sin_port, 0);

  fbl::unique_fd receiver2(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_TRUE(receiver2.is_valid()) << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(set_int_sockopt(receiver2.get(), SOL_SOCKET, SO_REUSEADDR, 1));
  ASSERT_NO_FATAL_FAILURE(set_int_sockopt(receiver2.get(), SOL_SOCKET, SO_BROADCAST, 1));
  ASSERT_NO_FATAL_FAILURE(set_recv_timeout(receiver2.get()));
  ASSERT_THAT(
      bind(receiver2.get(), reinterpret_cast<const sockaddr*>(&bind_addr), sizeof(bind_addr)),
      SyscallSucceeds());

  sockaddr_in bcast_addr = {
      .sin_family = AF_INET,
      .sin_port = bind_addr.sin_port,
  };
  ASSERT_EQ(inet_pton(AF_INET, "127.255.255.255", &bcast_addr.sin_addr), 1);

  sockaddr_in6 bcast_addr6 = {
      .sin6_family = AF_INET6,
      .sin6_port = bind_addr.sin_port,
  };
  ASSERT_EQ(inet_pton(AF_INET6, "::ffff:127.255.255.255", &bcast_addr6.sin6_addr), 1);

  auto expect_received_by_both = [&](std::string_view expected_payload) {
    for (int fd : {receiver1.get(), receiver2.get()}) {
      char buf[64] = {};
      sockaddr_in src_addr = {};
      socklen_t src_addr_len = sizeof(src_addr);
      ssize_t n =
          recvfrom(fd, buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&src_addr), &src_addr_len);
      ASSERT_EQ(n, static_cast<ssize_t>(expected_payload.size())) << strerror(errno);
      EXPECT_EQ(std::string_view(buf, static_cast<size_t>(n)), expected_payload);
      EXPECT_EQ(src_addr_len, sizeof(src_addr));
      EXPECT_EQ(src_addr.sin_family, AF_INET);
      EXPECT_EQ(src_addr.sin_addr.s_addr, htonl(INADDR_LOOPBACK));
    }
  };

  fbl::unique_fd sender(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_TRUE(sender.is_valid()) << strerror(errno);

  // Sending or connecting to the loopback subnet broadcast address without
  // SO_BROADCAST must fail with EACCES.
  constexpr std::string_view kSendtoPayload = "local-broadcast-sendto";
  EXPECT_THAT(sendto(sender.get(), kSendtoPayload.data(), kSendtoPayload.size(), 0,
                     reinterpret_cast<const sockaddr*>(&bcast_addr), sizeof(bcast_addr)),
              SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(
      connect(sender.get(), reinterpret_cast<const sockaddr*>(&bcast_addr), sizeof(bcast_addr)),
      SyscallFailsWithErrno(EACCES));

  // Enable SO_BROADCAST and verify both receivers get datagrams sent via
  // unconnected sendto() as well as connect() + send().
  ASSERT_NO_FATAL_FAILURE(set_int_sockopt(sender.get(), SOL_SOCKET, SO_BROADCAST, 1));

  ASSERT_THAT(sendto(sender.get(), kSendtoPayload.data(), kSendtoPayload.size(), 0,
                     reinterpret_cast<const sockaddr*>(&bcast_addr), sizeof(bcast_addr)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kSendtoPayload.size())));
  ASSERT_NO_FATAL_FAILURE(expect_received_by_both(kSendtoPayload));

  ASSERT_THAT(
      connect(sender.get(), reinterpret_cast<const sockaddr*>(&bcast_addr), sizeof(bcast_addr)),
      SyscallSucceeds());
  constexpr std::string_view kConnectPayload = "local-broadcast-connect";
  ASSERT_THAT(send(sender.get(), kConnectPayload.data(), kConnectPayload.size(), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kConnectPayload.size())));
  ASSERT_NO_FATAL_FAILURE(expect_received_by_both(kConnectPayload));

  // Self-broadcast from one of the 0.0.0.0:<port> receivers must be delivered
  // to both itself and the peer socket.
  constexpr std::string_view kSelfPayload = "local-broadcast-self";
  ASSERT_THAT(sendto(receiver1.get(), kSelfPayload.data(), kSelfPayload.size(), 0,
                     reinterpret_cast<const sockaddr*>(&bcast_addr), sizeof(bcast_addr)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kSelfPayload.size())));
  ASSERT_NO_FATAL_FAILURE(expect_received_by_both(kSelfPayload));

  // Dual-stack IPv6 sockets also enforce SO_BROADCAST on connect() to an
  // IPv4-mapped broadcast address and deliver to both IPv4 receivers once enabled.
  fbl::unique_fd sender6(socket(AF_INET6, SOCK_DGRAM, 0));
  ASSERT_TRUE(sender6.is_valid()) << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(set_int_sockopt(sender6.get(), IPPROTO_IPV6, IPV6_V6ONLY, 0));
  EXPECT_THAT(
      connect(sender6.get(), reinterpret_cast<const sockaddr*>(&bcast_addr6), sizeof(bcast_addr6)),
      SyscallFailsWithErrno(EACCES));
  ASSERT_NO_FATAL_FAILURE(set_int_sockopt(sender6.get(), SOL_SOCKET, SO_BROADCAST, 1));
  ASSERT_THAT(
      connect(sender6.get(), reinterpret_cast<const sockaddr*>(&bcast_addr6), sizeof(bcast_addr6)),
      SyscallSucceeds());
  constexpr std::string_view kDualStackPayload = "local-broadcast-v6ds";
  ASSERT_THAT(send(sender6.get(), kDualStackPayload.data(), kDualStackPayload.size(), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kDualStackPayload.size())));
  ASSERT_NO_FATAL_FAILURE(expect_received_by_both(kDualStackPayload));
}

TEST(Socket, GetSockOptZeroSize) {
  fbl::unique_fd fd;
  ASSERT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);

  uint8_t buf = 'x';
  socklen_t optlen = 0;
  // This might return an error or succeed depending on the platform/kernel version,
  // but importantly, it shouldn't crash the kernel (b/356896105).
  getsockopt(fd.get(), SOL_SOCKET, SO_BINDTODEVICE, &buf, &optlen);

  // And the original TCP_CONGESTION option
  optlen = 0;
  getsockopt(fd.get(), SOL_TCP, TCP_CONGESTION, &buf, &optlen);
}

void VerifyGetsockoptTruncation(int fd, int level, int optname, socklen_t expected_full_size) {
  ASSERT_LE(expected_full_size, 248u);

  // First, get the full option value.
  uint8_t full_buf[256] = {0};
  socklen_t full_len = sizeof(full_buf);
  ASSERT_THAT(getsockopt(fd, level, optname, full_buf, &full_len), SyscallSucceeds());
  ASSERT_EQ(full_len, expected_full_size);

  uint8_t truncated_buf[256];
  constexpr uint8_t kPresetValue = 0xcd;

  // Test different truncation lengths.
  for (socklen_t optlen = 0; optlen <= expected_full_size + 8; ++optlen) {
    memset(truncated_buf, kPresetValue, sizeof(truncated_buf));

    socklen_t optlen_out = optlen;
    ASSERT_THAT(getsockopt(fd, level, optname, truncated_buf, &optlen_out), SyscallSucceeds())
        << "Failed for optlen=" << optlen;

    if (optlen > expected_full_size) {
      EXPECT_EQ(optlen_out, expected_full_size);
    } else {
      EXPECT_EQ(optlen_out, optlen);
    }

    // Verify that the first `optlen_out` bytes match the full option value.
    for (socklen_t i = 0; i < optlen_out; ++i) {
      EXPECT_EQ(truncated_buf[i], full_buf[i])
          << "Mismatch at index " << i << " for optlen=" << optlen;
    }

    // Verify that the bytes after `optlen_out` are untouched.
    for (size_t i = optlen_out; i < sizeof(truncated_buf); ++i) {
      EXPECT_EQ(truncated_buf[i], kPresetValue)
          << "Buffer overflow at index " << i << " for optlen=" << optlen;
    }
  }
}

TEST(GetsockoptTruncationTest, TcpNodelay) {
  fbl::unique_fd fd;
  ASSERT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);
  int one = 1;
  ASSERT_EQ(setsockopt(fd.get(), SOL_TCP, TCP_NODELAY, &one, sizeof(one)), 0) << strerror(errno);
  VerifyGetsockoptTruncation(fd.get(), SOL_TCP, TCP_NODELAY, sizeof(int));
}

TEST(GetsockoptTruncationTest, TcpReuseAddr) {
  fbl::unique_fd fd;
  ASSERT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);
  int one = 1;
  ASSERT_EQ(setsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)), 0)
      << strerror(errno);
  VerifyGetsockoptTruncation(fd.get(), SOL_SOCKET, SO_REUSEADDR, sizeof(int));
}

TEST(GetsockoptTruncationTest, UdpReuseAddr) {
  fbl::unique_fd fd;
  ASSERT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_DGRAM, 0))) << strerror(errno);
  int one = 1;
  ASSERT_EQ(setsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)), 0)
      << strerror(errno);
  VerifyGetsockoptTruncation(fd.get(), SOL_SOCKET, SO_REUSEADDR, sizeof(int));
}

TEST(GetsockoptTruncationTest, UnixReuseAddr) {
  fbl::unique_fd fd;
  ASSERT_TRUE(fd = fbl::unique_fd(socket(AF_UNIX, SOCK_STREAM, 0))) << strerror(errno);
  int one = 1;
  ASSERT_EQ(setsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)), 0)
      << strerror(errno);
  VerifyGetsockoptTruncation(fd.get(), SOL_SOCKET, SO_REUSEADDR, sizeof(int));
}

TEST(GetsockoptTruncationTest, RcvTimeo) {
  fbl::unique_fd fd;
  ASSERT_TRUE(fd = fbl::unique_fd(socket(AF_INET, SOCK_STREAM, 0))) << strerror(errno);
  struct timeval tv = {.tv_sec = 42, .tv_usec = 123456};
  ASSERT_EQ(setsockopt(fd.get(), SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)), 0) << strerror(errno);
  VerifyGetsockoptTruncation(fd.get(), SOL_SOCKET, SO_RCVTIMEO, sizeof(struct timeval));
}

void VerifyDefaultPeerCred(int fd) {
  struct ucred cred = {.pid = 123, .uid = 456, .gid = 789};
  socklen_t cred_len = sizeof(cred);
  ASSERT_THAT(getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &cred_len), SyscallSucceeds());
  EXPECT_EQ(cred_len, sizeof(cred));
  EXPECT_EQ(cred.pid, 0);
  EXPECT_EQ(cred.uid, std::numeric_limits<uid_t>::max());
  EXPECT_EQ(cred.gid, std::numeric_limits<gid_t>::max());

  ASSERT_NO_FATAL_FAILURE(
      VerifyGetsockoptTruncation(fd, SOL_SOCKET, SO_PEERCRED, sizeof(struct ucred)));

  socklen_t neg_len = static_cast<socklen_t>(-1);
  EXPECT_THAT(getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &neg_len),
              SyscallFailsWithErrno(EINVAL));

  socklen_t zero_len = 0;
  EXPECT_THAT(getsockopt(fd, SOL_SOCKET, SO_PEERCRED, nullptr, &zero_len), SyscallSucceeds());
  EXPECT_EQ(zero_len, 0u);

  socklen_t null_len = sizeof(cred);
  EXPECT_THAT(getsockopt(fd, SOL_SOCKET, SO_PEERCRED, nullptr, &null_len),
              SyscallFailsWithErrno(EFAULT));

  EXPECT_THAT(setsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, sizeof(cred)),
              SyscallFailsWithErrno(ENOPROTOOPT));
}

TEST(InetSocket, GetPeerCred) {
  for (int domain : {AF_INET, AF_INET6}) {
    struct sockaddr_storage loopback = {};
    socklen_t loopback_len = 0;
    if (domain == AF_INET) {
      auto* addr = reinterpret_cast<struct sockaddr_in*>(&loopback);
      addr->sin_family = AF_INET;
      addr->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
      loopback_len = sizeof(*addr);
    } else {
      auto* addr = reinterpret_cast<struct sockaddr_in6*>(&loopback);
      addr->sin6_family = AF_INET6;
      addr->sin6_addr = in6addr_loopback;
      loopback_len = sizeof(*addr);
    }

    for (int type : {SOCK_STREAM, SOCK_DGRAM}) {
      SCOPED_TRACE(testing::Message()
                   << "domain=" << (domain == AF_INET ? "AF_INET" : "AF_INET6")
                   << " type=" << (type == SOCK_STREAM ? "SOCK_STREAM" : "SOCK_DGRAM"));

      // Unconnected socket.
      fbl::unique_fd server(socket(domain, type, 0));
      ASSERT_TRUE(server.is_valid()) << strerror(errno);
      ASSERT_NO_FATAL_FAILURE(VerifyDefaultPeerCred(server.get()));

      // Bound and connected loopback pair (plus accepted peer for TCP).
      struct sockaddr_storage addr = loopback;
      socklen_t addr_len = loopback_len;
      ASSERT_THAT(bind(server.get(), reinterpret_cast<const struct sockaddr*>(&addr), addr_len),
                  SyscallSucceeds());
      ASSERT_THAT(getsockname(server.get(), reinterpret_cast<struct sockaddr*>(&addr), &addr_len),
                  SyscallSucceeds());
      if (type == SOCK_STREAM) {
        ASSERT_THAT(listen(server.get(), 1), SyscallSucceeds());
      }

      fbl::unique_fd client(socket(domain, type, 0));
      ASSERT_TRUE(client.is_valid()) << strerror(errno);
      ASSERT_THAT(connect(client.get(), reinterpret_cast<const struct sockaddr*>(&addr), addr_len),
                  SyscallSucceeds());

      ASSERT_NO_FATAL_FAILURE(VerifyDefaultPeerCred(server.get()));
      ASSERT_NO_FATAL_FAILURE(VerifyDefaultPeerCred(client.get()));

      if (type == SOCK_STREAM) {
        fbl::unique_fd accepted(accept(server.get(), nullptr, nullptr));
        ASSERT_TRUE(accepted.is_valid()) << strerror(errno);
        ASSERT_NO_FATAL_FAILURE(VerifyDefaultPeerCred(accepted.get()));
      }
    }
  }
}

TEST(PacketSocket, GetPeerCred) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_NET_RAW}));
  fbl::unique_fd packet(socket(AF_PACKET, SOCK_RAW, 0));
  ASSERT_TRUE(packet.is_valid()) << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(VerifyDefaultPeerCred(packet.get()));
}

TEST(NetlinkSocket, GetPeerCred) {
  fbl::unique_fd netlink(socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE));
  ASSERT_TRUE(netlink.is_valid()) << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(VerifyDefaultPeerCred(netlink.get()));
}

class ScmCredentialsTest : public testing::Test {
 protected:
  void SetUp() override {
    int one = 1;

    if (geteuid() != 0 && !test_helper::HasCapabilityEffective(CAP_SYS_ADMIN)) {
      GTEST_SKIP() << "Test requires root or CAP_SYS_ADMIN to setresuid/setresgid";
    }

    ASSERT_TRUE(sv_);
    setsockopt(sv_[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one));

    memset(cmsgbuf_, 0, sizeof(cmsgbuf_));
    msg_.msg_iov = &iov_;
    msg_.msg_iovlen = 1;
    msg_.msg_control = cmsgbuf_;
    msg_.msg_controllen = sizeof(cmsgbuf_);
  }

  struct SenderCredentials {
    uid_t uid, euid, suid;
    gid_t gid, egid, sgid;
  };

  struct Caps {
    bool has_cap_sys_admin = false;
    bool has_cap_setuid = false;
    bool has_cap_setgid = false;
  };

  void TestForgery(std::optional<pid_t> forged_pid, uid_t forged_uid, gid_t forged_gid,
                   SenderCredentials sender, Caps caps, fit::result<int> expected_result) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess(
        [this, forged_pid, forged_uid, forged_gid, sender, caps, expected_result] {
          ASSERT_EQ(0, prctl(PR_SET_KEEPCAPS, 1, 0, 0, 0));

          ASSERT_THAT(setresgid(sender.gid, sender.egid, sender.sgid), SyscallSucceeds());
          ASSERT_THAT(setresuid(sender.uid, sender.euid, sender.suid), SyscallSucceeds());

          if (caps.has_cap_sys_admin) {
            test_helper::SetCapabilityEffective(CAP_SYS_ADMIN);
          } else {
            test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
          }

          if (caps.has_cap_setuid) {
            test_helper::SetCapabilityEffective(CAP_SETUID);
          } else {
            test_helper::UnsetCapabilityEffective(CAP_SETUID);
          }

          if (caps.has_cap_setgid) {
            test_helper::SetCapabilityEffective(CAP_SETGID);
          } else {
            test_helper::UnsetCapabilityEffective(CAP_SETGID);
          }

          struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg_);
          cmsg->cmsg_level = SOL_SOCKET;
          cmsg->cmsg_type = SCM_CREDENTIALS;
          cmsg->cmsg_len = CMSG_LEN(sizeof(struct ucred));

          struct ucred cred;
          cred.pid = forged_pid.value_or(getpid());
          cred.uid = forged_uid;
          cred.gid = forged_gid;

          fbl::UnalignedStore(CMSG_DATA(cmsg), cred);

          EXPECT_THAT(sendmsg(sv_[0].get(), &msg_, 0), SyscallMatchesResult(expected_result));
        });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  test_helper::ScopedSocketPair sv_;
  char data_[1] = {'x'};
  struct iovec iov_ = {.iov_base = data_, .iov_len = 1};
  char cmsgbuf_[CMSG_SPACE(sizeof(struct ucred))] = {};
  struct msghdr msg_ = {};
};

TEST_F(ScmCredentialsTest, PidForgeryRequiresCapSysAdmin) {
  Caps no_caps = {};
  SenderCredentials sender = {
      .uid = 100, .euid = 100, .suid = 100, .gid = 200, .egid = 200, .sgid = 200};

  // PID mismatch rejected
  TestForgery(1, 100, 200, sender, no_caps, fit::error(EPERM));

  // PID mismatch allowed by CAP_SYS_ADMIN
  TestForgery(1, 100, 200, sender, {.has_cap_sys_admin = true}, fit::ok());
}

TEST_F(ScmCredentialsTest, ZombiePidForgeryFails) {
  Caps no_caps = {};
  SenderCredentials sender = {
      .uid = 100, .euid = 100, .suid = 100, .gid = 200, .egid = 200, .sgid = 200};

  pid_t zombie_pid;
  test_helper::ForkHelper helper;
  zombie_pid = helper.RunInForkedProcess([] { _exit(0); });

  fbl::unique_fd pid_fd(static_cast<int>(syscall(SYS_pidfd_open, zombie_pid, 0u)));
  ASSERT_THAT(pid_fd.get(), SyscallSucceeds());

  // The child's SIGCHLD can interrupt the wait, so retry on EINTR.
  pollfd pfd = {.fd = pid_fd.get(), .events = POLLIN};
  ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, -1)), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN);

  // Without CAP_SYS_ADMIN, it should fail with EPERM (forgery not allowed).
  TestForgery(zombie_pid, 100, 200, sender, no_caps, fit::error(EPERM));

  // With CAP_SYS_ADMIN, it fails with ESRCH because the process is a zombie.
  TestForgery(zombie_pid, 100, 200, sender, {.has_cap_sys_admin = true}, fit::error(ESRCH));

  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(ScmCredentialsTest, ForgeryUid) {
  Caps no_caps = {};
  SenderCredentials sender = {
      .uid = 100, .euid = 101, .suid = 102, .gid = 200, .egid = 200, .sgid = 200};

  // UID mismatch (matches none of ruid, euid, suid) rejected
  TestForgery(std::nullopt, 103, 200, sender, no_caps, fit::error(EPERM));

  // UID mismatch allowed by CAP_SETUID
  TestForgery(std::nullopt, 103, 200, sender, {.has_cap_setuid = true}, fit::ok());

  // Success if at least one UID matches
  TestForgery(std::nullopt, 100, 200, sender, no_caps, fit::ok());
  TestForgery(std::nullopt, 101, 200, sender, no_caps, fit::ok());
  TestForgery(std::nullopt, 102, 200, sender, no_caps, fit::ok());
}

TEST_F(ScmCredentialsTest, ForgeryGid) {
  Caps no_caps = {};
  SenderCredentials sender = {
      .uid = 100, .euid = 100, .suid = 100, .gid = 200, .egid = 201, .sgid = 202};

  // GID mismatch (matches none of rgid, egid, sgid) rejected
  TestForgery(std::nullopt, 100, 203, sender, no_caps, fit::error(EPERM));

  // GID mismatch allowed by CAP_SETGID
  TestForgery(std::nullopt, 100, 203, sender, {.has_cap_setgid = true}, fit::ok());

  // Success if at least one GID matches
  TestForgery(std::nullopt, 100, 200, sender, no_caps, fit::ok());
  TestForgery(std::nullopt, 100, 201, sender, no_caps, fit::ok());
  TestForgery(std::nullopt, 100, 202, sender, no_caps, fit::ok());
}

TEST(SocketCrossFamilyTest, CrossFamilyBindConnectSendto) {
  sockaddr_in addr_ipv4 = {};
  addr_ipv4.sin_family = AF_INET;
  addr_ipv4.sin_port = htons(0);
  addr_ipv4.sin_addr.s_addr = htonl(INADDR_LOOPBACK);

  sockaddr_in6 addr_ipv6 = {};
  addr_ipv6.sin6_family = AF_INET6;
  addr_ipv6.sin6_port = htons(0);
  addr_ipv6.sin6_addr = in6addr_loopback;

  sockaddr_un addr_unix = {};
  addr_unix.sun_family = AF_UNIX;
  const char abstract_name[] = "\0/abstract_name_unix_socket";
  memcpy(addr_unix.sun_path, abstract_name, sizeof(abstract_name) - 1);
  socklen_t addr_unix_short_len = offsetof(sockaddr_un, sun_path) + 5;  // 7 bytes (< 16)
  socklen_t addr_unix_med_len = offsetof(sockaddr_un, sun_path) + 20;   // 22 bytes (16 <= len < 24)
  socklen_t addr_unix_long_len =
      offsetof(sockaddr_un, sun_path) + sizeof(abstract_name) - 1;  // 29 bytes (>= 28)

  sockaddr addr_unspec = {};
  addr_unspec.sa_family = AF_UNSPEC;

  char buf[4] = {'t', 'e', 's', 't'};

  // 1. AF_INET SOCK_DGRAM
  {
    fbl::unique_fd fd(socket(AF_INET, SOCK_DGRAM, 0));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    // Earlier EBADF and EFAULT checks take precedence over sockaddr length and family validation.
    EXPECT_THAT(bind(-1, reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(connect(-1, reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(
        sendto(-1, buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
        SyscallFailsWithErrno(EBADF));
    sockaddr* bad_addr = reinterpret_cast<sockaddr*>(1);
    EXPECT_THAT(bind(fd.get(), bad_addr, sizeof(addr_ipv6)), SyscallFailsWithErrno(EFAULT));
    EXPECT_THAT(connect(fd.get(), bad_addr, sizeof(addr_ipv6)), SyscallFailsWithErrno(EFAULT));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, bad_addr, sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EFAULT));

    // With AF_INET6 address (28 bytes >= 16)
    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_ipv6),
                       sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EAFNOSUPPORT));

    // With AF_UNIX address of various lengths
    // Long (>= 16):
    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_unix),
                       addr_unix_long_len),
                SyscallFailsWithErrno(EAFNOSUPPORT));

    // Short (< sizeof(sockaddr_in) == 16):
    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_short_len),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_short_len),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_unix),
                       addr_unix_short_len),
                SyscallFailsWithErrno(EINVAL));
  }

  // 2. AF_INET6 SOCK_DGRAM
  {
    fbl::unique_fd fd(socket(AF_INET6, SOCK_DGRAM, 0));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    // With AF_INET address (16 bytes < SIN6_LEN_RFC2133 (24))
    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_ipv4), sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_ipv4),
                       sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));

    // With AF_UNIX long (29 bytes >= 24)
    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_unix),
                       addr_unix_long_len),
                SyscallFailsWithErrno(EINVAL));

    // With AF_UNIX med (22 bytes < 24)
    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_med_len),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_med_len),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_unix),
                       addr_unix_med_len),
                SyscallFailsWithErrno(EINVAL));
  }

  // 2b. AF_INET and AF_INET6 SOCK_STREAM
  {
    fbl::unique_fd fd4(socket(AF_INET, SOCK_STREAM, 0));
    ASSERT_TRUE(fd4.is_valid()) << strerror(errno);
    EXPECT_THAT(connect(fd4.get(), reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(connect(fd4.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(connect(fd4.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_short_len),
                SyscallFailsWithErrno(EINVAL));

    fbl::unique_fd fd6(socket(AF_INET6, SOCK_STREAM, 0));
    ASSERT_TRUE(fd6.is_valid()) << strerror(errno);
    EXPECT_THAT(connect(fd6.get(), reinterpret_cast<sockaddr*>(&addr_ipv4), sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(connect(fd6.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallFailsWithErrno(EAFNOSUPPORT));
    EXPECT_THAT(connect(fd6.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_med_len),
                SyscallFailsWithErrno(EINVAL));
  }

  // 3. AF_UNIX SOCK_DGRAM
  {
    fbl::unique_fd fd(socket(AF_UNIX, SOCK_DGRAM, 0));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_ipv4), sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_ipv4), sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_ipv4),
                       sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));

    EXPECT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_ipv6),
                       sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EINVAL));

    // Bind, connect, and sendto on AF_UNIX SOCK_DGRAM with explicit and null destination addresses.
    ASSERT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallSucceeds());
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_unix),
                       addr_unix_long_len),
                SyscallSucceedsWithValue(sizeof(buf)));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, nullptr, 0), SyscallFailsWithErrno(ENOTCONN));
    ASSERT_THAT(connect(fd.get(), reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallSucceeds());
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_unix),
                       addr_unix_long_len),
                SyscallSucceedsWithValue(sizeof(buf)));
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, nullptr, 0),
                SyscallSucceedsWithValue(sizeof(buf)));

    // Empty AF_UNIX address (addrlen == sizeof(sa_family_t)) on sendto fails with EINVAL.
    sockaddr_un addr_unix_empty = {};
    addr_unix_empty.sun_family = AF_UNIX;
    EXPECT_THAT(sendto(fd.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_unix_empty),
                       sizeof(sa_family_t)),
                SyscallFailsWithErrno(EINVAL));

    // Connected AF_UNIX SOCK_STREAM still rejects sendto with a destination address with EISCONN.
    test_helper::ScopedSocketPair stream_socks(SOCK_STREAM);
    ASSERT_TRUE(stream_socks);
    EXPECT_THAT(sendto(stream_socks[0].get(), buf, sizeof(buf), 0,
                       reinterpret_cast<sockaddr*>(&addr_unix), addr_unix_long_len),
                SyscallFailsWithErrno(EISCONN));

    // Unconnected AF_UNIX SOCK_STREAM rejects cross-family bind and connect with EINVAL,
    // and sendto with a destination address with EOPNOTSUPP.
    fbl::unique_fd ustream(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_TRUE(ustream.is_valid()) << strerror(errno);
    EXPECT_THAT(bind(ustream.get(), reinterpret_cast<sockaddr*>(&addr_ipv4), sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(connect(ustream.get(), reinterpret_cast<sockaddr*>(&addr_ipv4), sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(bind(ustream.get(), reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(connect(ustream.get(), reinterpret_cast<sockaddr*>(&addr_ipv6), sizeof(addr_ipv6)),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(sendto(ustream.get(), buf, sizeof(buf), 0, reinterpret_cast<sockaddr*>(&addr_ipv4),
                       sizeof(addr_ipv4)),
                SyscallFailsWithErrno(EOPNOTSUPP));
  }
}

TEST(UnixSocket, SendmsgCmsgLenExceedsControllenAtGuardPage) {
  test_helper::ScopedSocketPair fds(SOCK_DGRAM);
  ASSERT_TRUE(fds);
  fbl::unique_fd& sender = fds[0];

  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  void* mapping =
      mmap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(mapping, MAP_FAILED) << strerror(errno);
  auto unmap = fit::defer([mapping, page_size] { munmap(mapping, 2 * page_size); });

  auto* bytes = static_cast<uint8_t*>(mapping);
  ASSERT_THAT(mprotect(bytes + page_size, page_size, PROT_NONE), SyscallSucceeds());

  // Place cmsghdr flush against the PROT_NONE guard page with cmsg_len extending past
  // msg_controllen into the unmapped page. The kernel must reject cmsg_len > msg_controllen with
  // EINVAL rather than reading past msg_controllen and faulting with EFAULT.
  auto* cmsg = reinterpret_cast<cmsghdr*>(bytes + page_size - sizeof(cmsghdr));
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_RIGHTS;
  cmsg->cmsg_len = sizeof(cmsghdr) + page_size;

  char payload = 'x';
  iovec iov = {
      .iov_base = &payload,
      .iov_len = sizeof(payload),
  };
  msghdr msg = {};
  msg.msg_iov = &iov;
  msg.msg_iovlen = 1;
  msg.msg_control = cmsg;
  msg.msg_controllen = sizeof(cmsghdr);

  EXPECT_THAT(sendmsg(sender.get(), &msg, 0), SyscallFailsWithErrno(EINVAL));

  cmsg->cmsg_len = std::numeric_limits<decltype(cmsg->cmsg_len)>::max();
  EXPECT_THAT(sendmsg(sender.get(), &msg, 0), SyscallFailsWithErrno(EINVAL));
}

TEST(SocketTest, ExtremeSndbufAndRcvbufValuesDoNotOverflow) {
  auto check_socket = [](fbl::unique_fd fd) {
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    const int extreme_values[] = {
        -1,
        std::numeric_limits<int>::min(),
        std::numeric_limits<int>::max(),
        0x40000000,
    };
    for (int opt : {SO_SNDBUF, SO_RCVBUF}) {
      for (int val : extreme_values) {
        EXPECT_THAT(setsockopt(fd.get(), SOL_SOCKET, opt, &val, sizeof(val)), SyscallSucceeds())
            << "opt=" << opt << " val=" << val;
        int actual = 0;
        socklen_t actual_len = sizeof(actual);
        ASSERT_THAT(getsockopt(fd.get(), SOL_SOCKET, opt, &actual, &actual_len), SyscallSucceeds());
        EXPECT_GT(actual, 0);
      }
    }
  };

  test_helper::ScopedSocketPair unix_pair(SOCK_STREAM);
  ASSERT_TRUE(unix_pair);
  check_socket(std::move(unix_pair[0]));
  check_socket(fbl::unique_fd(socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE)));
}

TEST(SocketTest, SockoptNegativeOptlen) {
  for (int domain : {AF_INET, AF_UNIX}) {
    SCOPED_TRACE(domain);
    fbl::unique_fd fd(socket(domain, SOCK_STREAM, 0));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    const socklen_t negative_optlens[] = {
        static_cast<socklen_t>(-1),
        static_cast<socklen_t>(std::numeric_limits<int32_t>::min()),
    };
    for (socklen_t bad_len : negative_optlens) {
      int val = 1;
      EXPECT_THAT(setsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, &val, bad_len),
                  SyscallFailsWithErrno(EINVAL));

      socklen_t len = bad_len;
      EXPECT_THAT(getsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, &val, &len),
                  SyscallFailsWithErrno(EINVAL));
    }
  }
}

TEST(SocketTest, SockoptHugeOptlen) {
  // Passing `INT32_MAX` (~2 GiB) for `optlen` must not trigger unbounded kernel allocations
  // (https://fxbug.dev/375491719, https://fxbug.dev/375504915).
  constexpr socklen_t kMaxPositiveOptlen =
      static_cast<socklen_t>(std::numeric_limits<int32_t>::max());

  for (int domain : {AF_INET, AF_UNIX}) {
    SCOPED_TRACE(domain);
    fbl::unique_fd fd(socket(domain, SOCK_STREAM, 0));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_THAT(setsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, nullptr, kMaxPositiveOptlen),
                SyscallFailsWithErrno(EFAULT));

    socklen_t null_len = kMaxPositiveOptlen;
    EXPECT_THAT(getsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, nullptr, &null_len),
                SyscallFailsWithErrno(EFAULT));

    std::vector<uint8_t> page_buf(getpagesize(), 0);
    constexpr int kExpected = 1;
    std::memcpy(page_buf.data(), &kExpected, sizeof(kExpected));
    EXPECT_THAT(setsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, page_buf.data(), kMaxPositiveOptlen),
                SyscallSucceeds());

    int actual = -1;
    socklen_t actual_len = kMaxPositiveOptlen;
    ASSERT_THAT(getsockopt(fd.get(), SOL_SOCKET, SO_REUSEADDR, &actual, &actual_len),
                SyscallSucceeds());
    EXPECT_EQ(actual_len, sizeof(actual));
    EXPECT_EQ(actual, kExpected);
  }
}

void CheckSendtoAndSendmsgTooLarge(int fd, const struct sockaddr* addr, socklen_t addr_len,
                                   void* fault_buf, size_t too_large_len) {
  ASSERT_THAT(sendto(fd, fault_buf, too_large_len, 0, addr, addr_len),
              SyscallFailsWithErrno(EMSGSIZE));

  struct iovec iov[2] = {
      {.iov_base = fault_buf, .iov_len = too_large_len / 2},
      {.iov_base = fault_buf, .iov_len = too_large_len - (too_large_len / 2)},
  };
  struct msghdr msg = {};
  msg.msg_name = const_cast<struct sockaddr*>(addr);
  msg.msg_namelen = addr_len;
  msg.msg_iov = iov;
  msg.msg_iovlen = 2;
  ASSERT_THAT(sendmsg(fd, &msg, 0), SyscallFailsWithErrno(EMSGSIZE));
}

void CheckDatagramPayloadTooLarge(int domain, int protocol, const struct sockaddr* addr,
                                  socklen_t addr_len, void* fault_buf, size_t too_large_len) {
  fbl::unique_fd fd(socket(domain, SOCK_DGRAM, protocol));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  ASSERT_NO_FATAL_FAILURE(
      CheckSendtoAndSendmsgTooLarge(fd.get(), addr, addr_len, fault_buf, too_large_len));

  ASSERT_THAT(connect(fd.get(), addr, addr_len), SyscallSucceeds());
  ASSERT_THAT(send(fd.get(), fault_buf, too_large_len, 0), SyscallFailsWithErrno(EMSGSIZE));
  ASSERT_THAT(write(fd.get(), fault_buf, too_large_len), SyscallFailsWithErrno(EMSGSIZE));
}

TEST(SocketTest, UdpPayloadTooLargeRejectsBeforeFault) {
  constexpr size_t kMaxIpPayloadLen = std::numeric_limits<uint16_t>::max();
  constexpr size_t kTooLargeLen = kMaxIpPayloadLen + size_t{1};
  void* fault_buf = mmap(nullptr, kTooLargeLen, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(fault_buf, MAP_FAILED) << strerror(errno);
  auto unmap = fit::defer([&] { munmap(fault_buf, kTooLargeLen); });

  sockaddr_in addr4 = {
      .sin_family = AF_INET,
      .sin_port = htons(12345),
      .sin_addr = {.s_addr = htonl(INADDR_LOOPBACK)},
  };
  sockaddr_in6 addr6 = {
      .sin6_family = AF_INET6,
      .sin6_port = htons(12345),
      .sin6_addr = IN6ADDR_LOOPBACK_INIT,
  };
  struct {
    int domain;
    const sockaddr* addr;
    socklen_t addr_len;
    size_t max_payload;
  } udp_cases[] = {
      // Max IPv4 UDP payload: 65535 - 20 (IPv4) - 8 (UDP) = 65507.
      {
          .domain = AF_INET,
          .addr = reinterpret_cast<const sockaddr*>(&addr4),
          .addr_len = sizeof(addr4),
          .max_payload = 65507,
      },
      // Max IPv6 UDP payload: 65535 - 8 (UDP) = 65527 (Payload Length excludes the 40B IPv6
      // header).
      {
          .domain = AF_INET6,
          .addr = reinterpret_cast<const sockaddr*>(&addr6),
          .addr_len = sizeof(addr6),
          .max_payload = 65527,
      },
  };
  for (const auto& c : udp_cases) {
    SCOPED_TRACE(c.domain);
    fbl::unique_fd fd(socket(c.domain, SOCK_DGRAM, IPPROTO_UDP));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_THAT(sendto(fd.get(), fault_buf, c.max_payload, 0, c.addr, c.addr_len),
                SyscallFailsWithErrno(EFAULT));

    EXPECT_THAT(sendto(fd.get(), fault_buf, kMaxIpPayloadLen, 0, c.addr, c.addr_len),
                SyscallFailsWithErrno(EMSGSIZE));
    EXPECT_THAT(sendto(fd.get(), fault_buf, kTooLargeLen, 0, c.addr, c.addr_len),
                SyscallFailsWithErrno(EMSGSIZE));

    // Also verify default protocol `0` resolves to UDP for the pre-check.
    fbl::unique_fd default_proto_fd(socket(c.domain, SOCK_DGRAM, 0));
    ASSERT_TRUE(default_proto_fd.is_valid()) << strerror(errno);
    EXPECT_THAT(sendto(default_proto_fd.get(), fault_buf, c.max_payload + 1, 0, c.addr, c.addr_len),
                SyscallFailsWithErrno(EMSGSIZE));
    default_proto_fd.reset();
    fd.reset();

    CheckDatagramPayloadTooLarge(c.domain, IPPROTO_UDP, c.addr, c.addr_len, fault_buf,
                                 c.max_payload + 1);
  }
}

void BindLoopback(int domain, int type, fbl::unique_fd& fd, sockaddr_storage& bound_addr,
                  socklen_t& bound_len) {
  fd.reset(socket(domain, type, 0));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  sockaddr_storage bind_addr = {};
  socklen_t bind_len = 0;
  if (domain == AF_INET) {
    auto* in = reinterpret_cast<sockaddr_in*>(&bind_addr);
    in->sin_family = AF_INET;
    in->sin_port = 0;
    in->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind_len = sizeof(*in);
  } else {
    auto* in6 = reinterpret_cast<sockaddr_in6*>(&bind_addr);
    in6->sin6_family = AF_INET6;
    in6->sin6_port = 0;
    in6->sin6_addr = IN6ADDR_LOOPBACK_INIT;
    bind_len = sizeof(*in6);
  }

  ASSERT_THAT(bind(fd.get(), reinterpret_cast<sockaddr*>(&bind_addr), bind_len), SyscallSucceeds());
  bound_len = sizeof(bound_addr);
  ASSERT_THAT(getsockname(fd.get(), reinterpret_cast<sockaddr*>(&bound_addr), &bound_len),
              SyscallSucceeds());
}

void CreateUdpLoopbackPair(int domain, bool connect_receiver, fbl::unique_fd& sender,
                           fbl::unique_fd& receiver) {
  sockaddr_storage receiver_addr = {};
  socklen_t receiver_len = 0;
  ASSERT_NO_FATAL_FAILURE(BindLoopback(domain, SOCK_DGRAM, receiver, receiver_addr, receiver_len));

  sockaddr_storage sender_addr = {};
  socklen_t sender_len = 0;
  ASSERT_NO_FATAL_FAILURE(BindLoopback(domain, SOCK_DGRAM, sender, sender_addr, sender_len));

  ASSERT_THAT(connect(sender.get(), reinterpret_cast<sockaddr*>(&receiver_addr), receiver_len),
              SyscallSucceeds());
  if (connect_receiver) {
    ASSERT_THAT(connect(receiver.get(), reinterpret_cast<sockaddr*>(&sender_addr), sender_len),
                SyscallSucceeds());
  }
}

void CreateTcpLoopbackPair(int domain, fbl::unique_fd& sender, fbl::unique_fd& receiver) {
  fbl::unique_fd listener;
  sockaddr_storage listen_addr = {};
  socklen_t listen_len = 0;
  ASSERT_NO_FATAL_FAILURE(BindLoopback(domain, SOCK_STREAM, listener, listen_addr, listen_len));
  ASSERT_THAT(listen(listener.get(), 1), SyscallSucceeds());

  sender.reset(socket(domain, SOCK_STREAM, 0));
  ASSERT_TRUE(sender.is_valid()) << strerror(errno);
  ASSERT_THAT(
      HANDLE_EINTR(connect(sender.get(), reinterpret_cast<sockaddr*>(&listen_addr), listen_len)),
      SyscallSucceeds());

  receiver.reset(HANDLE_EINTR(accept(listener.get(), nullptr, nullptr)));
  ASSERT_TRUE(receiver.is_valid()) << strerror(errno);

  int one = 1;
  ASSERT_THAT(setsockopt(sender.get(), SOL_TCP, TCP_NODELAY, &one, sizeof(one)), SyscallSucceeds());
}

void SendAll(int fd, std::string_view data) {
  size_t sent = 0;
  while (sent < data.size()) {
    ssize_t n = HANDLE_EINTR(send(fd, data.data() + sent, data.size() - sent, 0));
    ASSERT_THAT(n, SyscallSucceeds());
    ASSERT_GT(n, 0);
    sent += static_cast<size_t>(n);
  }
}

void WaitForReadableBytes(int fd, int expected) {
  constexpr int kMaxAttempts = 5000;
  for (int i = 0; i < kMaxAttempts; ++i) {
    pollfd pfd = {.fd = fd, .events = POLLIN, .revents = 0};
    ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 1000)), SyscallSucceedsWithValue(1));
    int queued = 0;
    ASSERT_THAT(ioctl(fd, FIONREAD, &queued), SyscallSucceeds());
    if (queued >= expected) {
      return;
    }
    ASSERT_THAT(HANDLE_EINTR(poll(nullptr, 0, 1)), SyscallSucceeds());
  }
  FAIL() << "Timed out waiting for " << expected << " readable bytes on TCP socket";
}

TEST(SocketTest, UdpRecvmsgTruncation) {
  constexpr std::string_view kPayload = "0123456789";

  for (int domain : {AF_INET, AF_INET6}) {
    SCOPED_TRACE(domain);
    fbl::unique_fd sender;
    fbl::unique_fd receiver;
    ASSERT_NO_FATAL_FAILURE(
        CreateUdpLoopbackPair(domain, /*connect_receiver=*/false, sender, receiver));

    // 1. Truncated recvmsg without MSG_TRUNC input flag sets MSG_TRUNC in msg_flags and returns
    //    the truncated byte count.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kPayload.data(), kPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
    {
      char buf[4] = {};
      iovec iov = {.iov_base = buf, .iov_len = sizeof(buf)};
      msghdr msg = {};
      msg.msg_iov = &iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, 0)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(buf))));
      EXPECT_EQ(std::string_view(buf, sizeof(buf)), kPayload.substr(0, sizeof(buf)));
      EXPECT_EQ(msg.msg_flags, MSG_TRUNC);

      // The remainder of the truncated datagram must have been discarded.
      char drain = 0;
      EXPECT_THAT(recv(receiver.get(), &drain, sizeof(drain), MSG_DONTWAIT),
                  SyscallFailsWithErrno(EAGAIN));
    }

    // 2. Truncated recvmsg with MSG_TRUNC input flag sets MSG_TRUNC in msg_flags and returns the
    //    full original datagram length.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kPayload.data(), kPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
    {
      char buf[4] = {};
      iovec iov = {.iov_base = buf, .iov_len = sizeof(buf)};
      msghdr msg = {};
      msg.msg_iov = &iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
      EXPECT_EQ(std::string_view(buf, sizeof(buf)), kPayload.substr(0, sizeof(buf)));
      EXPECT_EQ(msg.msg_flags, MSG_TRUNC);
    }

    // 3. MSG_PEEK (with and without MSG_TRUNC) reports truncation without consuming the datagram.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kPayload.data(), kPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
    {
      char small_buf[4] = {};
      iovec small_iov = {.iov_base = small_buf, .iov_len = sizeof(small_buf)};
      msghdr msg = {};
      msg.msg_iov = &small_iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_PEEK)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(small_buf))));
      EXPECT_EQ(std::string_view(small_buf, sizeof(small_buf)),
                kPayload.substr(0, sizeof(small_buf)));
      EXPECT_EQ(msg.msg_flags, MSG_TRUNC);

      memset(small_buf, 0, sizeof(small_buf));
      msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_PEEK | MSG_TRUNC)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
      EXPECT_EQ(std::string_view(small_buf, sizeof(small_buf)),
                kPayload.substr(0, sizeof(small_buf)));
      EXPECT_EQ(msg.msg_flags, MSG_TRUNC);

      // 4. Exact-size buffer reads the peeked datagram without setting MSG_TRUNC.
      char exact_buf[10] = {};
      static_assert(sizeof(exact_buf) == kPayload.size());
      iovec exact_iov = {.iov_base = exact_buf, .iov_len = sizeof(exact_buf)};
      msg.msg_iov = &exact_iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, 0)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
      EXPECT_EQ(std::string_view(exact_buf, sizeof(exact_buf)), kPayload);
      EXPECT_EQ(msg.msg_flags, 0);
    }

    // 5. Zero-byte user buffer on a non-empty datagram sets MSG_TRUNC.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kPayload.data(), kPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
    {
      char scratch = 0;
      iovec zero_iov = {.iov_base = &scratch, .iov_len = 0};
      msghdr msg = {};
      msg.msg_iov = &zero_iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_PEEK)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(msg.msg_flags, MSG_TRUNC);

      msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_PEEK | MSG_TRUNC)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
      EXPECT_EQ(msg.msg_flags, MSG_TRUNC);

      // Empty msg_iov (msg_iovlen == 0) must also set MSG_TRUNC and consume the datagram.
      msghdr empty_msg = {};
      empty_msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &empty_msg, 0)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(empty_msg.msg_flags, MSG_TRUNC);

      char drain = 0;
      EXPECT_THAT(recv(receiver.get(), &drain, sizeof(drain), MSG_DONTWAIT),
                  SyscallFailsWithErrno(EAGAIN));
    }

    // 6. Exact-size buffer with MSG_TRUNC input flag does not set MSG_TRUNC in msg_flags.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kPayload.data(), kPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
    {
      char exact_buf[10] = {};
      iovec exact_iov = {.iov_base = exact_buf, .iov_len = sizeof(exact_buf)};
      msghdr msg = {};
      msg.msg_iov = &exact_iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
      EXPECT_EQ(std::string_view(exact_buf, sizeof(exact_buf)), kPayload);
      EXPECT_EQ(msg.msg_flags, 0);
    }

    // 7. Zero-byte datagram does not set MSG_TRUNC (with non-empty or zero-byte buffers).
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), "", 0, 0)), SyscallSucceedsWithValue(0));
    {
      char buf[4] = {};
      iovec iov = {.iov_base = buf, .iov_len = sizeof(buf)};
      msghdr msg = {};
      msg.msg_iov = &iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, 0)), SyscallSucceedsWithValue(0));
      EXPECT_EQ(msg.msg_flags, 0);
    }

    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), "", 0, 0)), SyscallSucceedsWithValue(0));
    {
      msghdr empty_msg = {};
      empty_msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &empty_msg, 0)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(empty_msg.msg_flags, 0);
    }
  }
}

TEST(SocketTest, UdpRecvmmsgTruncation) {
  constexpr std::string_view kLongPayload = "0123456789";
  constexpr std::string_view kExactPayload = "abcd";
  constexpr std::string_view kShortPayload = "xy";

  for (int domain : {AF_INET, AF_INET6}) {
    SCOPED_TRACE(domain);
    fbl::unique_fd sender;
    fbl::unique_fd receiver;
    ASSERT_NO_FATAL_FAILURE(
        CreateUdpLoopbackPair(domain, /*connect_receiver=*/false, sender, receiver));

    // 1. recvmmsg without MSG_TRUNC input flag sets MSG_TRUNC only on truncated messages and
    //    records truncated msg_len.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kLongPayload.data(), kLongPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kLongPayload.size())));
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kExactPayload.data(), kExactPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kExactPayload.size())));

    char buf0[4] = {};
    char buf1[4] = {};
    iovec iov0 = {.iov_base = buf0, .iov_len = sizeof(buf0)};
    iovec iov1 = {.iov_base = buf1, .iov_len = sizeof(buf1)};
    mmsghdr msgs[2] = {};
    msgs[0].msg_hdr.msg_iov = &iov0;
    msgs[0].msg_hdr.msg_iovlen = 1;
    msgs[0].msg_hdr.msg_flags = -1;
    msgs[1].msg_hdr.msg_iov = &iov1;
    msgs[1].msg_hdr.msg_iovlen = 1;
    msgs[1].msg_hdr.msg_flags = -1;

    ASSERT_THAT(HANDLE_EINTR(recvmmsg(receiver.get(), msgs, 2, 0, nullptr)),
                SyscallSucceedsWithValue(2));
    EXPECT_EQ(msgs[0].msg_len, sizeof(buf0));
    EXPECT_EQ(std::string_view(buf0, sizeof(buf0)), kLongPayload.substr(0, sizeof(buf0)));
    EXPECT_EQ(msgs[0].msg_hdr.msg_flags, MSG_TRUNC);
    EXPECT_EQ(msgs[1].msg_len, kExactPayload.size());
    EXPECT_EQ(std::string_view(buf1, kExactPayload.size()), kExactPayload);
    EXPECT_EQ(msgs[1].msg_hdr.msg_flags, 0);

    // 2. recvmmsg with MSG_TRUNC input flag records full original msg_len for truncated messages.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kLongPayload.data(), kLongPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kLongPayload.size())));
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kShortPayload.data(), kShortPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kShortPayload.size())));

    memset(buf0, 0, sizeof(buf0));
    memset(buf1, 0, sizeof(buf1));
    msgs[0].msg_hdr.msg_flags = -1;
    msgs[0].msg_len = 0;
    msgs[1].msg_hdr.msg_flags = -1;
    msgs[1].msg_len = 0;

    ASSERT_THAT(HANDLE_EINTR(recvmmsg(receiver.get(), msgs, 2, MSG_TRUNC, nullptr)),
                SyscallSucceedsWithValue(2));
    EXPECT_EQ(msgs[0].msg_len, kLongPayload.size());
    EXPECT_EQ(std::string_view(buf0, sizeof(buf0)), kLongPayload.substr(0, sizeof(buf0)));
    EXPECT_EQ(msgs[0].msg_hdr.msg_flags, MSG_TRUNC);
    EXPECT_EQ(msgs[1].msg_len, kShortPayload.size());
    EXPECT_EQ(std::string_view(buf1, kShortPayload.size()), kShortPayload);
    EXPECT_EQ(msgs[1].msg_hdr.msg_flags, 0);
  }
}

TEST(SocketTest, UdpConnectedReadTruncation) {
  constexpr std::string_view kLongPayload = "0123456789";
  constexpr std::string_view kNextPayload = "wxyz";

  for (int domain : {AF_INET, AF_INET6}) {
    SCOPED_TRACE(domain);
    fbl::unique_fd sender;
    fbl::unique_fd receiver;
    ASSERT_NO_FATAL_FAILURE(
        CreateUdpLoopbackPair(domain, /*connect_receiver=*/true, sender, receiver));

    // Connected UDP read() with an undersized buffer must return the truncated byte count
    // (not the full datagram length) and discard the unread tail of the datagram.
    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kLongPayload.data(), kLongPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kLongPayload.size())));
    char small_buf[4] = {};
    ASSERT_THAT(HANDLE_EINTR(read(receiver.get(), small_buf, sizeof(small_buf))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(small_buf))));
    EXPECT_EQ(std::string_view(small_buf, sizeof(small_buf)),
              kLongPayload.substr(0, sizeof(small_buf)));

    ASSERT_THAT(HANDLE_EINTR(send(sender.get(), kNextPayload.data(), kNextPayload.size(), 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kNextPayload.size())));
    char next_buf[16] = {};
    ASSERT_THAT(HANDLE_EINTR(read(receiver.get(), next_buf, sizeof(next_buf))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kNextPayload.size())));
    EXPECT_EQ(std::string_view(next_buf, kNextPayload.size()), kNextPayload);
  }
}

TEST(SocketTest, TcpMsgTrunc) {
  constexpr std::string_view kPayload = "0123456789";

  for (int domain : {AF_INET, AF_INET6}) {
    SCOPED_TRACE(domain);
    fbl::unique_fd sender;
    fbl::unique_fd receiver;
    ASSERT_NO_FATAL_FAILURE(CreateTcpLoopbackPair(domain, sender, receiver));

    // 1. Short recvmsg(..., 0) and read() with undersized buffers return only the bytes read,
    //    do not set MSG_TRUNC, and preserve remaining bytes in the stream.
    ASSERT_NO_FATAL_FAILURE(SendAll(sender.get(), kPayload));
    ASSERT_NO_FATAL_FAILURE(
        WaitForReadableBytes(receiver.get(), static_cast<int>(kPayload.size())));
    {
      char buf[4] = {};
      iovec iov = {.iov_base = buf, .iov_len = sizeof(buf)};
      msghdr msg = {};
      msg.msg_iov = &iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, 0)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(buf))));
      EXPECT_EQ(std::string_view(buf, sizeof(buf)), "0123");
      EXPECT_EQ(msg.msg_flags, 0);

      char read_buf[3] = {};
      ASSERT_THAT(HANDLE_EINTR(read(receiver.get(), read_buf, sizeof(read_buf))),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(read_buf))));
      EXPECT_EQ(std::string_view(read_buf, sizeof(read_buf)), "456");

      char rest_buf[16] = {};
      iovec rest_iov = {.iov_base = rest_buf, .iov_len = sizeof(rest_buf)};
      msg.msg_iov = &rest_iov;
      msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, 0)), SyscallSucceedsWithValue(3));
      EXPECT_EQ(std::string_view(rest_buf, 3), "789");
      EXPECT_EQ(msg.msg_flags, 0);

      char drain = 0;
      EXPECT_THAT(recv(receiver.get(), &drain, sizeof(drain), MSG_DONTWAIT),
                  SyscallFailsWithErrno(EAGAIN));
    }

    // 2. Input MSG_TRUNC and MSG_TRUNC | MSG_PEEK on TCP with undersized buffers return
    //    min(buf_len, available) (not full queued length) and leave msg_flags == 0.
    //    On Linux, MSG_TRUNC on SOCK_STREAM discards bytes without copying into the user buffer;
    //    zxio currently ignores MSG_TRUNC on stream sockets (https://fxbug.dev/42146893).
    ASSERT_NO_FATAL_FAILURE(SendAll(sender.get(), kPayload));
    ASSERT_NO_FATAL_FAILURE(
        WaitForReadableBytes(receiver.get(), static_cast<int>(kPayload.size())));
    {
      // recvmsg with MSG_TRUNC | MSG_PEEK does not consume bytes.
      char buf[4];
      memset(buf, 'X', sizeof(buf));
      iovec iov = {.iov_base = buf, .iov_len = sizeof(buf)};
      msghdr msg = {};
      msg.msg_iov = &iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC | MSG_PEEK)),
                  SyscallSucceedsWithValue(4));
      EXPECT_EQ(msg.msg_flags, 0);
      if (!test_helper::IsStarnix()) {
        // TODO(https://fxbug.dev/42146893): Assert unchanged buffer on Starnix once zxio supports
        // MSG_TRUNC discard-without-copy on stream sockets.
        EXPECT_EQ(std::string_view(buf, sizeof(buf)), "XXXX");
      }

      char peek_buf[16] = {};
      ASSERT_THAT(HANDLE_EINTR(recv(receiver.get(), peek_buf, sizeof(peek_buf), MSG_PEEK)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
      EXPECT_EQ(std::string_view(peek_buf, kPayload.size()), kPayload);

      // recvmsg with MSG_TRUNC consumes only buf_len bytes.
      memset(buf, 'X', sizeof(buf));
      msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC)),
                  SyscallSucceedsWithValue(4));
      EXPECT_EQ(msg.msg_flags, 0);
      if (!test_helper::IsStarnix()) {
        EXPECT_EQ(std::string_view(buf, sizeof(buf)), "XXXX");
      }

      // recvfrom with MSG_TRUNC | MSG_PEEK and MSG_TRUNC (remaining: "456789").
      char small[2];
      memset(small, 'X', sizeof(small));
      ASSERT_THAT(HANDLE_EINTR(recvfrom(receiver.get(), small, sizeof(small), MSG_TRUNC | MSG_PEEK,
                                        nullptr, nullptr)),
                  SyscallSucceedsWithValue(2));
      if (!test_helper::IsStarnix()) {
        EXPECT_EQ(std::string_view(small, sizeof(small)), "XX");
      }
      memset(small, 'X', sizeof(small));
      ASSERT_THAT(
          HANDLE_EINTR(recvfrom(receiver.get(), small, sizeof(small), MSG_TRUNC, nullptr, nullptr)),
          SyscallSucceedsWithValue(2));
      if (!test_helper::IsStarnix()) {
        EXPECT_EQ(std::string_view(small, sizeof(small)), "XX");
      }

      // recv with MSG_TRUNC | MSG_PEEK and MSG_TRUNC (remaining: "6789").
      memset(small, 'X', sizeof(small));
      ASSERT_THAT(HANDLE_EINTR(recv(receiver.get(), small, sizeof(small), MSG_TRUNC | MSG_PEEK)),
                  SyscallSucceedsWithValue(2));
      if (!test_helper::IsStarnix()) {
        EXPECT_EQ(std::string_view(small, sizeof(small)), "XX");
      }
      memset(small, 'X', sizeof(small));
      ASSERT_THAT(HANDLE_EINTR(recv(receiver.get(), small, sizeof(small), MSG_TRUNC)),
                  SyscallSucceedsWithValue(2));
      if (!test_helper::IsStarnix()) {
        EXPECT_EQ(std::string_view(small, sizeof(small)), "XX");
      }

      // Verify remaining bytes are "89".
      memset(peek_buf, 0, sizeof(peek_buf));
      ASSERT_THAT(HANDLE_EINTR(recv(receiver.get(), peek_buf, sizeof(peek_buf), MSG_PEEK)),
                  SyscallSucceedsWithValue(2));
      EXPECT_EQ(std::string_view(peek_buf, 2), "89");
    }

    // 3. Empty buffers (iov_len == 0 and msg_iovlen == 0) with MSG_TRUNC return 0, leave
    //    msg_flags == 0, and do not consume the remaining "89".
    {
      char scratch = 'X';
      iovec zero_iov = {.iov_base = &scratch, .iov_len = 0};
      msghdr msg = {};
      msg.msg_iov = &zero_iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(msg.msg_flags, 0);

      msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC | MSG_PEEK)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(msg.msg_flags, 0);

      msghdr empty_msg = {};
      empty_msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &empty_msg, MSG_TRUNC)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(empty_msg.msg_flags, 0);

      empty_msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &empty_msg, 0)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(empty_msg.msg_flags, 0);

      ASSERT_THAT(HANDLE_EINTR(recv(receiver.get(), &scratch, 0, MSG_TRUNC)),
                  SyscallSucceedsWithValue(0));
      EXPECT_EQ(scratch, 'X');
    }

    // 4. Oversized buffers with MSG_TRUNC and MSG_TRUNC | MSG_PEEK return only the available
    //    bytes (2) and leave msg_flags == 0.
    {
      constexpr std::string_view kBigFill = "XXXXXXXXXXXXXXXX";
      char big[16];
      static_assert(kBigFill.size() == sizeof(big));
      memset(big, 'X', sizeof(big));
      iovec iov = {.iov_base = big, .iov_len = sizeof(big)};
      msghdr msg = {};
      msg.msg_iov = &iov;
      msg.msg_iovlen = 1;
      msg.msg_flags = -1;

      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC | MSG_PEEK)),
                  SyscallSucceedsWithValue(2));
      EXPECT_EQ(msg.msg_flags, 0);
      if (!test_helper::IsStarnix()) {
        EXPECT_EQ(std::string_view(big, sizeof(big)), kBigFill);
      }

      memset(big, 'X', sizeof(big));
      msg.msg_flags = -1;
      ASSERT_THAT(HANDLE_EINTR(recvmsg(receiver.get(), &msg, MSG_TRUNC)),
                  SyscallSucceedsWithValue(2));
      EXPECT_EQ(msg.msg_flags, 0);
      if (!test_helper::IsStarnix()) {
        EXPECT_EQ(std::string_view(big, sizeof(big)), kBigFill);
      }

      char drain = 0;
      EXPECT_THAT(recv(receiver.get(), &drain, sizeof(drain), MSG_DONTWAIT),
                  SyscallFailsWithErrno(EAGAIN));
    }
  }
}

TEST(SocketTest, PingPayloadTooLargeRejectsBeforeFault) {
  constexpr size_t kMaxPingPrecheckLen = std::numeric_limits<uint16_t>::max();
  constexpr size_t kTooLargeLen = kMaxPingPrecheckLen + size_t{1};
  void* fault_buf = mmap(nullptr, kTooLargeLen, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(fault_buf, MAP_FAILED) << strerror(errno);
  auto unmap = fit::defer([&] { munmap(fault_buf, kTooLargeLen); });

  IcmpPingGidOverride gid_range;
  if (gid_range.can_override()) {
    gid_t gid = getegid();
    gid_range.Set(gid, gid);
  } else if (test_helper::IsStarnix()) {
    FAIL() << "Expected writable " << IcmpPingGidOverride::FILE_NAME << " on Starnix";
  }

  sockaddr_in addr4 = {
      .sin_family = AF_INET,
      .sin_port = 0,
      .sin_addr = {.s_addr = htonl(INADDR_LOOPBACK)},
  };
  sockaddr_in6 addr6 = {
      .sin6_family = AF_INET6,
      .sin6_port = 0,
      .sin6_addr = IN6ADDR_LOOPBACK_INIT,
  };
  struct {
    int domain;
    int protocol;
    const sockaddr* addr;
    socklen_t addr_len;
  } icmp_cases[] = {
      {
          .domain = AF_INET,
          .protocol = IPPROTO_ICMP,
          .addr = reinterpret_cast<const sockaddr*>(&addr4),
          .addr_len = sizeof(addr4),
      },
      {
          .domain = AF_INET6,
          .protocol = IPPROTO_ICMPV6,
          .addr = reinterpret_cast<const sockaddr*>(&addr6),
          .addr_len = sizeof(addr6),
      },
  };
  size_t tested_icmp = 0;
  for (const auto& c : icmp_cases) {
    SCOPED_TRACE(c.domain);
    fbl::unique_fd probe(socket(c.domain, SOCK_DGRAM, c.protocol));
    if (!test_helper::IsStarnix() && !probe.is_valid() &&
        (errno == EACCES || errno == EPERM || errno == EPROTONOSUPPORT)) {
      continue;
    }
    ASSERT_TRUE(probe.is_valid()) << strerror(errno);
    ++tested_icmp;

    // Both Linux `ping_common_sendmsg()` and Starnix pre-check `len > 0xFFFF`
    // before reading the user buffer, so `0xFFFF` faults before returning.
    EXPECT_THAT(sendto(probe.get(), fault_buf, kMaxPingPrecheckLen, 0, c.addr, c.addr_len),
                SyscallFailsWithErrno(EFAULT));
    probe.reset();

    CheckDatagramPayloadTooLarge(c.domain, c.protocol, c.addr, c.addr_len, fault_buf, kTooLargeLen);
  }
  if (tested_icmp == 0) {
    GTEST_SKIP() << "ICMP ping sockets are not permitted in this environment";
  }
}

TEST(SocketTest, RawPayloadTooLargeRejectsBeforeFault) {
  if (!test_helper::HasCapability(CAP_NET_RAW)) {
    GTEST_SKIP() << "Need CAP_NET_RAW to test SOCK_RAW sockets";
  }

  constexpr size_t kMaxRawPrecheckLen = std::numeric_limits<uint16_t>::max();
  constexpr size_t kTooLargeLen = kMaxRawPrecheckLen + size_t{1};
  void* fault_buf = mmap(nullptr, kTooLargeLen, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(fault_buf, MAP_FAILED) << strerror(errno);
  auto unmap = fit::defer([&] { munmap(fault_buf, kTooLargeLen); });

  sockaddr_in addr4 = {
      .sin_family = AF_INET,
      .sin_port = 0,
      .sin_addr = {.s_addr = htonl(INADDR_LOOPBACK)},
  };
  sockaddr_in6 addr6 = {
      .sin6_family = AF_INET6,
      .sin6_port = 0,
      .sin6_addr = IN6ADDR_LOOPBACK_INIT,
  };
  struct {
    int domain;
    const sockaddr* addr;
    socklen_t addr_len;
    size_t max_payload;
  } raw_cases[] = {
      {
          .domain = AF_INET,
          .addr = reinterpret_cast<const sockaddr*>(&addr4),
          .addr_len = sizeof(addr4),
          // Without IP_HDRINCL, kernel adds a 20-byte IPv4 header: 65535 - 20 = 65515.
          .max_payload = kMaxRawPrecheckLen - 20,
      },
      {
          .domain = AF_INET6,
          .addr = reinterpret_cast<const sockaddr*>(&addr6),
          .addr_len = sizeof(addr6),
          .max_payload = kMaxRawPrecheckLen,
      },
  };
  for (const auto& c : raw_cases) {
    SCOPED_TRACE(c.domain);
    fbl::unique_fd fd(socket(c.domain, SOCK_RAW, IPPROTO_UDP));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_THAT(sendto(fd.get(), fault_buf, c.max_payload, 0, c.addr, c.addr_len),
                SyscallFailsWithErrno(EFAULT));
    CheckSendtoAndSendmsgTooLarge(fd.get(), c.addr, c.addr_len, fault_buf, kTooLargeLen);
  }
}

TEST(SocketTest, PacketPayloadTooLargeRejectsBeforeFault) {
  if (!test_helper::HasCapability(CAP_NET_RAW)) {
    GTEST_SKIP() << "Need CAP_NET_RAW to test AF_PACKET sockets";
  }

  unsigned int lo_index = if_nametoindex("lo");
  ASSERT_NE(lo_index, 0u) << strerror(errno);

  // Larger than both Zircon channel limit (64 KiB) and Linux loopback MTU + L2 header.
  constexpr size_t kTooLargeLen = size_t{128} * 1024;
  void* fault_buf = mmap(nullptr, kTooLargeLen, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(fault_buf, MAP_FAILED) << strerror(errno);
  auto unmap = fit::defer([&] { munmap(fault_buf, kTooLargeLen); });

  sockaddr_ll addr = {
      .sll_family = AF_PACKET,
      .sll_protocol = htons(ETH_P_IP),
      .sll_ifindex = static_cast<int>(lo_index),
  };

  for (int type : {SOCK_RAW, SOCK_DGRAM}) {
    SCOPED_TRACE(type);
    fbl::unique_fd fd(socket(AF_PACKET, type, 0));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    CheckSendtoAndSendmsgTooLarge(fd.get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr),
                                  fault_buf, kTooLargeLen);
  }
}

struct AttachFilterSocketParam {
  int domain;
  int type;
  int protocol;
  bool requires_net_admin;
  const char* name;
};

class SocketAttachFilterTest : public testing::TestWithParam<AttachFilterSocketParam> {
 protected:
  void SetUp() override {
    if (!test_helper::HasCapability(CAP_NET_ADMIN)) {
      GTEST_SKIP() << "Need CAP_NET_ADMIN to test SO_ATTACH_FILTER capability checks";
    }
    auto param = GetParam();
    fd_ = fbl::unique_fd(socket(param.domain, param.type, param.protocol));
    ASSERT_TRUE(fd_.is_valid()) << strerror(errno);
  }

  int fd() const { return fd_.get(); }

  void CheckInvalidFilterArgs(std::optional<int> expected_fprog_errno_override = std::nullopt) {
    // Malformed optval pointer/length is validated before checking CAP_NET_ADMIN.
    EXPECT_THAT(setsockopt(fd(), SOL_SOCKET, SO_ATTACH_FILTER, nullptr, 0),
                SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(setsockopt(fd(), SOL_SOCKET, SO_ATTACH_FILTER, nullptr, sizeof(sock_fprog)),
                SyscallFailsWithErrno(EFAULT));

    const long page_size = sysconf(_SC_PAGESIZE);
    ASSERT_GT(page_size, 0);
    void* unmapped = mmap(nullptr, static_cast<size_t>(page_size), PROT_NONE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(unmapped, MAP_FAILED) << strerror(errno);
    auto cleanup = fit::defer([&] { munmap(unmapped, static_cast<size_t>(page_size)); });

    sock_filter invalid_insn[] = {{0xffff, 0, 0, 0}};
    struct {
      const char* name;
      sock_fprog prog;
      int expected_errno;
    } cases[] = {
        {"zero_len", {.len = 0, .filter = nullptr}, EINVAL},
        {"null_filter", {.len = 1, .filter = nullptr}, EINVAL},
        {"unmapped_filter", {.len = 1, .filter = static_cast<sock_filter*>(unmapped)}, EFAULT},
        {"invalid_insn", {.len = 1, .filter = invalid_insn}, EINVAL},
    };
    for (const auto& c : cases) {
      SCOPED_TRACE(c.name);
      EXPECT_THAT(setsockopt(fd(), SOL_SOCKET, SO_ATTACH_FILTER, &c.prog, sizeof(c.prog)),
                  SyscallFailsWithErrno(expected_fprog_errno_override.value_or(c.expected_errno)));
    }
  }

 private:
  fbl::unique_fd fd_;
};

std::string PrintAttachFilterSocketParam(
    const testing::TestParamInfo<AttachFilterSocketParam>& info) {
  return info.param.name;
}

TEST_P(SocketAttachFilterTest, AttachFilterWithNetAdmin) { CheckInvalidFilterArgs(); }

TEST_P(SocketAttachFilterTest, AttachFilterWithoutNetAdmin) {
  auto param = GetParam();
  if (param.requires_net_admin && !test_helper::IsStarnix() &&
      !test_helper::IsKernelVersionAtLeast(7, 1)) {
    GTEST_SKIP() << "Restricting TCP SO_ATTACH_FILTER to CAP_NET_ADMIN requires Linux >= 7.1";
  }

  sock_filter insn[] = {BPF_STMT(BPF_RET | BPF_K, 0xffff)};
  sock_fprog valid_prog = {.len = 1, .filter = insn};

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);

    if (param.requires_net_admin) {
      CheckInvalidFilterArgs(EPERM);
      EXPECT_THAT(setsockopt(fd(), SOL_SOCKET, SO_ATTACH_FILTER, &valid_prog, sizeof(valid_prog)),
                  SyscallFailsWithErrno(EPERM));
    } else {
      CheckInvalidFilterArgs();
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(SocketAttachFilterTest, AttachValidFilter) {
  auto param = GetParam();
  sock_filter insn[] = {BPF_STMT(BPF_RET | BPF_K, 0xffff)};
  sock_fprog valid_prog = {.len = 1, .filter = insn};

  EXPECT_THAT(setsockopt(fd(), SOL_SOCKET, SO_ATTACH_FILTER, &valid_prog, sizeof(valid_prog)),
              SyscallSucceeds());

  if (!param.requires_net_admin) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);
      EXPECT_THAT(setsockopt(fd(), SOL_SOCKET, SO_ATTACH_FILTER, &valid_prog, sizeof(valid_prog)),
                  SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

INSTANTIATE_TEST_SUITE_P(
    SocketAttachFilter, SocketAttachFilterTest,
    testing::Values(AttachFilterSocketParam{AF_INET, SOCK_STREAM, 0, true, "IPv4_Stream_Default"},
                    AttachFilterSocketParam{AF_INET, SOCK_STREAM, IPPROTO_TCP, true, "IPv4_TCP"},
                    AttachFilterSocketParam{AF_INET6, SOCK_STREAM, 0, true, "IPv6_Stream_Default"},
                    AttachFilterSocketParam{AF_INET6, SOCK_STREAM, IPPROTO_TCP, true, "IPv6_TCP"},
                    AttachFilterSocketParam{AF_INET, SOCK_DGRAM, 0, false, "IPv4_UDP"},
                    AttachFilterSocketParam{AF_INET6, SOCK_DGRAM, 0, false, "IPv6_UDP"}),
    PrintAttachFilterSocketParam);

ssize_t SendFdMsgRaw(int sock_fd, int fd_to_send, const void* payload, size_t payload_len,
                     int flags = 0) {
  struct iovec iov = {.iov_base = const_cast<void*>(payload), .iov_len = payload_len};
  alignas(struct cmsghdr) char control[CMSG_SPACE(sizeof(int))] = {};
  struct msghdr msg = {};
  if (payload_len > 0) {
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
  }
  msg.msg_control = control;
  msg.msg_controllen = sizeof(control);

  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_RIGHTS;
  cmsg->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(cmsg), &fd_to_send, sizeof(int));

  return HANDLE_EINTR(sendmsg(sock_fd, &msg, flags));
}

void SendFdMsg(int sock_fd, int fd_to_send, const void* payload, size_t payload_len) {
  ASSERT_THAT(SendFdMsgRaw(sock_fd, fd_to_send, payload, payload_len),
              SyscallSucceedsWithValue(static_cast<ssize_t>(payload_len)));
}

void ExpectZeroLengthFdDiscarded(int sock_fd) {
  test_helper::ScopedPipe pipe(O_NONBLOCK | O_CLOEXEC);
  ASSERT_TRUE(pipe.ReadSide().is_valid());
  ASSERT_NO_FATAL_FAILURE(SendFdMsg(sock_fd, pipe.WriteSide().get(), nullptr, 0));
  pipe.WriteSide().reset();

  char c = 0;
  EXPECT_THAT(HANDLE_EINTR(read(pipe.ReadSide().get(), &c, sizeof(c))),
              SyscallSucceedsWithValue(0));
}

void ExpectScmRightsReleasedOnClose(int sender_fd, fbl::unique_fd& close_fd) {
  test_helper::ScopedPipe pipe(O_NONBLOCK | O_CLOEXEC);
  ASSERT_TRUE(pipe.ReadSide().is_valid());

  char byte = 'a';
  ASSERT_NO_FATAL_FAILURE(SendFdMsg(sender_fd, pipe.WriteSide().get(), &byte, sizeof(byte)));
  pipe.WriteSide().reset();

  char c = 0;
  EXPECT_THAT(read(pipe.ReadSide().get(), &c, 1), SyscallFailsWithErrno(EAGAIN));

  close_fd.reset();
  EXPECT_THAT(read(pipe.ReadSide().get(), &c, 1), SyscallSucceedsWithValue(0));
}

TEST(UnixSocket, ScmRightsReleasedOnReceiverClose) {
  for (int socket_type : {SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(socket_type);
    test_helper::ScopedSocketPair sockets(socket_type);
    ASSERT_TRUE(sockets);
    // Closing the receiver while the sender stays open must drop queued SCM_RIGHTS immediately.
    ASSERT_NO_FATAL_FAILURE(ExpectScmRightsReleasedOnClose(sockets[0].get(), sockets[1]));
  }
}

void ConnectPendingUnixClient(int socket_type, const char* name_prefix, fbl::unique_fd& listener,
                              fbl::unique_fd& client) {
  fbl::unique_fd listener_fd(socket(AF_UNIX, socket_type, 0));
  ASSERT_THAT(listener_fd.get(), SyscallSucceeds());

  struct sockaddr_un addr = {};
  addr.sun_family = AF_UNIX;
  std::string abstract_name = fxl::StringPrintf("%s_%d_%d", name_prefix, getpid(), socket_type);
  ASSERT_LT(abstract_name.size() + 1, sizeof(addr.sun_path));
  addr.sun_path[0] = '\0';
  memcpy(addr.sun_path + 1, abstract_name.data(), abstract_name.size());
  socklen_t addr_len =
      static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + 1 + abstract_name.size());

  ASSERT_THAT(bind(listener_fd.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(listener_fd.get(), 4), SyscallSucceeds());

  fbl::unique_fd client_fd(socket(AF_UNIX, socket_type, 0));
  ASSERT_THAT(client_fd.get(), SyscallSucceeds());
  ASSERT_THAT(connect(client_fd.get(), reinterpret_cast<struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());

  listener = std::move(listener_fd);
  client = std::move(client_fd);
}

TEST(UnixSocket, ScmRightsReleasedOnListenerClose) {
  for (int socket_type : {SOCK_STREAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(socket_type);
    fbl::unique_fd listener, client;
    ASSERT_NO_FATAL_FAILURE(
        ConnectPendingUnixClient(socket_type, "starnix_listener_close_rights", listener, client));

    // Closing the listener without accepting must release SCM_RIGHTS queued on pending sockets.
    ASSERT_NO_FATAL_FAILURE(ExpectScmRightsReleasedOnClose(client.get(), listener));
  }
}

TEST(UnixSocket, ListenerCloseResetsIdleUnacceptedClient) {
  for (int socket_type : {SOCK_STREAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(socket_type);
    fbl::unique_fd listener, client;
    ASSERT_NO_FATAL_FAILURE(
        ConnectPendingUnixClient(socket_type, "starnix_listener_close_reset", listener, client));

    // Closing a listener with an idle pending connection must reset the client with ECONNRESET.
    listener.reset();
    char buf = 0;
    EXPECT_THAT(HANDLE_EINTR(recv(client.get(), &buf, sizeof(buf), 0)),
                SyscallFailsWithErrno(ECONNRESET));
    EXPECT_THAT(HANDLE_EINTR(recv(client.get(), &buf, sizeof(buf), 0)),
                SyscallSucceedsWithValue(0));
  }
}

TEST(UnixSocket, SeqpacketZeroLengthUnreadMessageResetsPeerOnClose) {
  test_helper::ScopedSocketPair sockets(SOCK_SEQPACKET);
  ASSERT_TRUE(sockets);

  char buf = 0;
  ASSERT_THAT(HANDLE_EINTR(send(sockets[0].get(), &buf, 0, 0)), SyscallSucceedsWithValue(0));
  sockets[1].reset();

  EXPECT_THAT(HANDLE_EINTR(recv(sockets[0].get(), &buf, sizeof(buf), 0)),
              SyscallFailsWithErrno(ECONNRESET));
  EXPECT_THAT(HANDLE_EINTR(recv(sockets[0].get(), &buf, sizeof(buf), 0)),
              SyscallSucceedsWithValue(0));
}

TEST(UnixSocket, ZeroLengthNonStreamSendWithFdWakesPollAndDeliversFd) {
  for (int socket_type : {SOCK_DGRAM, SOCK_SEQPACKET}) {
    SCOPED_TRACE(socket_type);
    test_helper::ScopedSocketPair sockets(socket_type);
    ASSERT_TRUE(sockets);

    test_helper::ScopedPipe pipe;
    ASSERT_TRUE(pipe.ReadSide().is_valid());

    // Verify a blocking poll() waiter is woken by a zero-length send with SCM_RIGHTS.
    const pid_t poller_tid = static_cast<pid_t>(syscall(SYS_gettid));
    std::thread sender([&, poller_tid] {
      ASSERT_TRUE(test_helper::WaitForTaskState(
          getpid(), poller_tid, [](std::string_view state) { return state == "S"; }));
      ASSERT_NO_FATAL_FAILURE(SendFdMsg(sockets[1].get(), pipe.WriteSide().get(), nullptr, 0));
      pipe.WriteSide().reset();
    });
    auto join_sender = fit::defer([&] {
      if (sender.joinable()) {
        sender.join();
      }
    });

    struct pollfd pfd = {.fd = sockets[0].get(), .events = POLLIN, .revents = 0};
    ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 10000)), SyscallSucceedsWithValue(1));
    EXPECT_EQ(pfd.revents, POLLIN);
    sender.join();

    // Non-blocking poll must also report POLLIN while the zero-length message is queued.
    pfd.revents = 0;
    ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(1));
    EXPECT_EQ(pfd.revents, POLLIN);

    alignas(struct cmsghdr) char recv_control[CMSG_SPACE(sizeof(int))] = {};
    struct msghdr recv_msg = {};
    recv_msg.msg_control = recv_control;
    recv_msg.msg_controllen = sizeof(recv_control);
    ASSERT_THAT(HANDLE_EINTR(recvmsg(sockets[0].get(), &recv_msg, MSG_CMSG_CLOEXEC)),
                SyscallSucceedsWithValue(0));

    struct cmsghdr* cmsg = CMSG_FIRSTHDR(&recv_msg);
    ASSERT_NE(cmsg, nullptr);
    ASSERT_EQ(cmsg->cmsg_level, SOL_SOCKET);
    ASSERT_EQ(cmsg->cmsg_type, SCM_RIGHTS);
    ASSERT_EQ(cmsg->cmsg_len, CMSG_LEN(sizeof(int)));
    int received_fd = -1;
    memcpy(&received_fd, CMSG_DATA(cmsg), sizeof(int));
    fbl::unique_fd received_write_end(received_fd);
    ASSERT_TRUE(received_write_end.is_valid());

    // After receiving the zero-length message, POLLIN must be cleared.
    pfd.revents = 0;
    EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(0));

    char sent = 'k';
    ASSERT_THAT(HANDLE_EINTR(write(received_write_end.get(), &sent, sizeof(sent))),
                SyscallSucceedsWithValue(1));
    char received = 0;
    ASSERT_THAT(HANDLE_EINTR(read(pipe.ReadSide().get(), &received, sizeof(received))),
                SyscallSucceedsWithValue(1));
    EXPECT_EQ(received, sent);
  }
}

TEST(UnixSocket, StreamZeroLengthSendDiscardsFd) {
  test_helper::ScopedSocketPair sockets(SOCK_STREAM);
  ASSERT_TRUE(sockets);

  // Zero-length sendmsg with SCM_RIGHTS on SOCK_STREAM must succeed returning 0, immediately
  // release the passed file description, leave the receiver unreadable, and not spoof EOF.
  ASSERT_NO_FATAL_FAILURE(ExpectZeroLengthFdDiscarded(sockets[0].get()));

  struct pollfd pfd = {.fd = sockets[1].get(), .events = POLLIN, .revents = 0};
  EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(0));

  char buf[16] = {};
  struct iovec riov = {.iov_base = buf, .iov_len = sizeof(buf)};
  alignas(struct cmsghdr) char recv_control[CMSG_SPACE(sizeof(int))] = {};
  struct msghdr recv_msg = {};
  recv_msg.msg_iov = &riov;
  recv_msg.msg_iovlen = 1;
  recv_msg.msg_control = recv_control;
  recv_msg.msg_controllen = sizeof(recv_control);
  EXPECT_THAT(HANDLE_EINTR(recvmsg(sockets[1].get(), &recv_msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC)),
              SyscallFailsWithErrno(EAGAIN));

  // Closing the receiver after a zero-length SCM_RIGHTS send must produce clean EOF rather than
  // ECONNRESET because no unread message was queued.
  sockets[1].reset();
  char c = 0;
  EXPECT_THAT(HANDLE_EINTR(recv(sockets[0].get(), &c, sizeof(c), 0)), SyscallSucceedsWithValue(0));
}

TEST(UnixSocket, StreamZeroLengthSendPreservesCoalescing) {
  test_helper::ScopedSocketPair sockets(SOCK_STREAM);
  ASSERT_TRUE(sockets);

  // Interleaving a zero-length SCM_RIGHTS send between payload writes must discard the FD
  // immediately and allow the surrounding stream bytes to coalesce without delivering any cmsg.
  ASSERT_THAT(HANDLE_EINTR(write(sockets[0].get(), "a", 1)), SyscallSucceedsWithValue(1));
  ASSERT_NO_FATAL_FAILURE(ExpectZeroLengthFdDiscarded(sockets[0].get()));
  ASSERT_THAT(HANDLE_EINTR(write(sockets[0].get(), "b", 1)), SyscallSucceedsWithValue(1));

  char buf[16] = {};
  struct iovec riov = {.iov_base = buf, .iov_len = sizeof(buf)};
  alignas(struct cmsghdr) char recv_control[CMSG_SPACE(sizeof(int))] = {};
  struct msghdr recv_msg = {};
  recv_msg.msg_iov = &riov;
  recv_msg.msg_iovlen = 1;
  recv_msg.msg_control = recv_control;
  recv_msg.msg_controllen = sizeof(recv_control);
  ASSERT_THAT(HANDLE_EINTR(recvmsg(sockets[1].get(), &recv_msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC)),
              SyscallSucceedsWithValue(2));
  EXPECT_EQ(std::string_view(buf, 2), "ab");
  EXPECT_EQ(CMSG_FIRSTHDR(&recv_msg), nullptr);
}

TEST(UnixSocket, StreamZeroLengthSendSucceedsWhenBufferFull) {
  test_helper::ScopedSocketPair sockets(SOCK_STREAM);
  ASSERT_TRUE(sockets);

  int sndbuf = 4096;
  ASSERT_THAT(setsockopt(sockets[0].get(), SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf)),
              SyscallSucceeds());
  std::vector<char> chunk(4096, 'z');
  size_t filled = 0;
  while (true) {
    ssize_t n = HANDLE_EINTR(send(sockets[0].get(), chunk.data(), chunk.size(), MSG_DONTWAIT));
    if (n > 0) {
      filled += static_cast<size_t>(n);
    } else {
      ASSERT_THAT(n, SyscallFailsWithErrno(EAGAIN));
      break;
    }
  }
  ASSERT_GT(filled, 0u);

  // Even when SO_SNDBUF is completely full, zero-length sendmsg with SCM_RIGHTS must succeed
  // immediately without blocking and discard the passed FD.
  ASSERT_NO_FATAL_FAILURE(ExpectZeroLengthFdDiscarded(sockets[0].get()));
}

TEST(UnixSocket, StreamZeroLengthSendDiscardsCredentials) {
  test_helper::ScopedSocketPair sockets(SOCK_STREAM);
  ASSERT_TRUE(sockets);

  int one = 1;
  ASSERT_THAT(setsockopt(sockets[0].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());
  ASSERT_THAT(setsockopt(sockets[1].get(), SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)),
              SyscallSucceeds());

  // Plain zero-length write and explicit zero-length SCM_CREDENTIALS must enqueue nothing.
  ASSERT_THAT(HANDLE_EINTR(write(sockets[0].get(), "", 0)), SyscallSucceedsWithValue(0));

  alignas(struct cmsghdr) char cred_control[CMSG_SPACE(sizeof(struct ucred))] = {};
  struct msghdr cred_msg = {};
  cred_msg.msg_control = cred_control;
  cred_msg.msg_controllen = sizeof(cred_control);
  struct cmsghdr* cmsg = CMSG_FIRSTHDR(&cred_msg);
  ASSERT_NE(cmsg, nullptr);
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_CREDENTIALS;
  cmsg->cmsg_len = CMSG_LEN(sizeof(struct ucred));
  struct ucred my_creds = {.pid = getpid(), .uid = geteuid(), .gid = getegid()};
  memcpy(CMSG_DATA(cmsg), &my_creds, sizeof(my_creds));
  ASSERT_THAT(HANDLE_EINTR(sendmsg(sockets[0].get(), &cred_msg, 0)), SyscallSucceedsWithValue(0));

  struct pollfd pfd = {.fd = sockets[1].get(), .events = POLLIN, .revents = 0};
  EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(0));

  char buf[16] = {};
  struct iovec riov = {.iov_base = buf, .iov_len = sizeof(buf)};
  alignas(struct cmsghdr) char
      recv_control[CMSG_SPACE(sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))] = {};
  struct msghdr recv_msg = {};
  recv_msg.msg_iov = &riov;
  recv_msg.msg_iovlen = 1;
  recv_msg.msg_control = recv_control;
  recv_msg.msg_controllen = sizeof(recv_control);
  EXPECT_THAT(HANDLE_EINTR(recvmsg(sockets[1].get(), &recv_msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC)),
              SyscallFailsWithErrno(EAGAIN));

  // A forked child's zero-length sendmsg (with SCM_RIGHTS + SCM_CREDENTIALS) interleaved between
  // parent's writes must discard the FD and must not break credential coalescing of "ab".
  test_helper::ScopedPipe pipe(O_NONBLOCK | O_CLOEXEC);
  ASSERT_TRUE(pipe.ReadSide().is_valid());
  ASSERT_THAT(HANDLE_EINTR(write(sockets[0].get(), "a", 1)), SyscallSucceedsWithValue(1));
  {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      alignas(struct cmsghdr) char
          child_ctrl[CMSG_SPACE(sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))] = {};
      struct msghdr child_msg = {};
      child_msg.msg_control = child_ctrl;
      child_msg.msg_controllen = sizeof(child_ctrl);

      struct cmsghdr* c = CMSG_FIRSTHDR(&child_msg);
      ASSERT_NE(c, nullptr);
      c->cmsg_level = SOL_SOCKET;
      c->cmsg_type = SCM_RIGHTS;
      c->cmsg_len = CMSG_LEN(sizeof(int));
      int fd_to_send = pipe.WriteSide().get();
      memcpy(CMSG_DATA(c), &fd_to_send, sizeof(int));

      c = CMSG_NXTHDR(&child_msg, c);
      ASSERT_NE(c, nullptr);
      c->cmsg_level = SOL_SOCKET;
      c->cmsg_type = SCM_CREDENTIALS;
      c->cmsg_len = CMSG_LEN(sizeof(struct ucred));
      struct ucred child_creds = {.pid = getpid(), .uid = geteuid(), .gid = getegid()};
      memcpy(CMSG_DATA(c), &child_creds, sizeof(child_creds));

      EXPECT_THAT(HANDLE_EINTR(sendmsg(sockets[0].get(), &child_msg, 0)),
                  SyscallSucceedsWithValue(0));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
  pipe.WriteSide().reset();
  char c = 0;
  EXPECT_THAT(HANDLE_EINTR(read(pipe.ReadSide().get(), &c, sizeof(c))),
              SyscallSucceedsWithValue(0));

  ASSERT_THAT(HANDLE_EINTR(write(sockets[0].get(), "b", 1)), SyscallSucceedsWithValue(1));
  recv_msg.msg_controllen = sizeof(recv_control);
  ASSERT_THAT(HANDLE_EINTR(recvmsg(sockets[1].get(), &recv_msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC)),
              SyscallSucceedsWithValue(2));
  EXPECT_EQ(std::string_view(buf, 2), "ab");
  std::optional<struct ucred> received_cred;
  for (struct cmsghdr* hdr = CMSG_FIRSTHDR(&recv_msg); hdr; hdr = CMSG_NXTHDR(&recv_msg, hdr)) {
    ASSERT_EQ(hdr->cmsg_level, SOL_SOCKET);
    EXPECT_NE(hdr->cmsg_type, SCM_RIGHTS);
    if (hdr->cmsg_type == SCM_CREDENTIALS) {
      ASSERT_EQ(hdr->cmsg_len, CMSG_LEN(sizeof(struct ucred)));
      struct ucred cred = {};
      memcpy(&cred, CMSG_DATA(hdr), sizeof(cred));
      received_cred = cred;
    }
  }
  ASSERT_TRUE(received_cred.has_value());
  EXPECT_EQ(received_cred->pid, getpid());
}

TEST(UnixSocket, StreamZeroLengthBoundClientBeforeAndAfterAccept) {
  // Bound SOCK_STREAM client writing zero bytes (with or without SCM_RIGHTS) before and after
  // accept() must discard passed FDs and must not enqueue empty messages carrying the sender's
  // address or pre-accept credentials.
  fbl::unique_fd listener(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_THAT(listener.get(), SyscallSucceeds());
  struct sockaddr_un srv_addr = {};
  socklen_t srv_len =
      MakeAbstractUnixAddr(fxl::StringPrintf("starnix_zerolen_srv_%d", getpid()), &srv_addr);
  ASSERT_THAT(bind(listener.get(), reinterpret_cast<struct sockaddr*>(&srv_addr), srv_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(listener.get(), 4), SyscallSucceeds());

  fbl::unique_fd client(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_THAT(client.get(), SyscallSucceeds());
  struct sockaddr_un cli_addr = {};
  socklen_t cli_len =
      MakeAbstractUnixAddr(fxl::StringPrintf("starnix_zerolen_cli_%d", getpid()), &cli_addr);
  ASSERT_THAT(bind(client.get(), reinterpret_cast<struct sockaddr*>(&cli_addr), cli_len),
              SyscallSucceeds());
  ASSERT_THAT(connect(client.get(), reinterpret_cast<struct sockaddr*>(&srv_addr), srv_len),
              SyscallSucceeds());

  ASSERT_THAT(HANDLE_EINTR(write(client.get(), "", 0)), SyscallSucceedsWithValue(0));
  ASSERT_NO_FATAL_FAILURE(ExpectZeroLengthFdDiscarded(client.get()));

  fbl::unique_fd accepted(HANDLE_EINTR(accept(listener.get(), nullptr, nullptr)));
  ASSERT_THAT(accepted.get(), SyscallSucceeds());
  ASSERT_THAT(HANDLE_EINTR(write(client.get(), "", 0)), SyscallSucceedsWithValue(0));
  ASSERT_NO_FATAL_FAILURE(ExpectZeroLengthFdDiscarded(client.get()));

  struct pollfd acc_pfd = {.fd = accepted.get(), .events = POLLIN, .revents = 0};
  EXPECT_THAT(HANDLE_EINTR(poll(&acc_pfd, 1, 0)), SyscallSucceedsWithValue(0));
  char buf[16] = {};
  EXPECT_THAT(HANDLE_EINTR(recv(accepted.get(), buf, sizeof(buf), MSG_DONTWAIT)),
              SyscallFailsWithErrno(EAGAIN));
}

TEST(UnixSocket, StreamZeroLengthSendValidatesErrors) {
  // Invalid FD in SCM_RIGHTS must still fail with EBADF on a zero-length send.
  test_helper::ScopedSocketPair sockets(SOCK_STREAM);
  ASSERT_TRUE(sockets);
  EXPECT_THAT(SendFdMsgRaw(sockets[0].get(), -1, nullptr, 0), SyscallFailsWithErrno(EBADF));

  // Unconnected SOCK_STREAM must fail with ENOTCONN on a zero-length send with SCM_RIGHTS.
  fbl::unique_fd unconnected(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_THAT(unconnected.get(), SyscallSucceeds());
  test_helper::ScopedPipe pipe(O_NONBLOCK | O_CLOEXEC);
  ASSERT_TRUE(pipe.ReadSide().is_valid());
  EXPECT_THAT(SendFdMsgRaw(unconnected.get(), pipe.WriteSide().get(), nullptr, 0),
              SyscallFailsWithErrno(ENOTCONN));

  // Closed peer must fail with EPIPE on a zero-length send with SCM_RIGHTS.
  sockets[1].reset();
  EXPECT_THAT(SendFdMsgRaw(sockets[0].get(), pipe.WriteSide().get(), nullptr, 0, MSG_NOSIGNAL),
              SyscallFailsWithErrno(EPIPE));
}

TEST(UnixSocket, DatagramConnectTypeMismatchUsesPeerAddress) {
  test_helper::ScopedTempDir temp_dir;
  auto make_path_addr = [](const std::string& path, struct sockaddr_un* addr) -> socklen_t {
    memset(addr, 0, sizeof(*addr));
    addr->sun_family = AF_UNIX;
    EXPECT_LT(path.size(), sizeof(addr->sun_path));
    size_t copy_len = std::min(path.size(), sizeof(addr->sun_path) - 1);
    memcpy(addr->sun_path, path.data(), copy_len);
    return static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + copy_len + 1);
  };

  for (bool listen_server : {false, true}) {
    SCOPED_TRACE(listen_server ? "listening_server" : "bound_server");

    fbl::unique_fd abstract_stream(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_THAT(abstract_stream.get(), SyscallSucceeds());
    struct sockaddr_un abstract_srv_addr = {};
    socklen_t abstract_srv_len = MakeAbstractUnixAddr(
        fxl::StringPrintf("starnix_dgram_mismatch_srv_%d_%d", getpid(), listen_server ? 1 : 0),
        &abstract_srv_addr);
    ASSERT_THAT(bind(abstract_stream.get(), reinterpret_cast<struct sockaddr*>(&abstract_srv_addr),
                     abstract_srv_len),
                SyscallSucceeds());

    fbl::unique_fd path_stream(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_THAT(path_stream.get(), SyscallSucceeds());
    struct sockaddr_un path_srv_addr = {};
    std::string srv_path =
        fxl::StringPrintf("%s/stream_%d", temp_dir.path().c_str(), listen_server ? 1 : 0);
    socklen_t path_srv_len = make_path_addr(srv_path, &path_srv_addr);
    ASSERT_THAT(
        bind(path_stream.get(), reinterpret_cast<struct sockaddr*>(&path_srv_addr), path_srv_len),
        SyscallSucceeds());

    if (listen_server) {
      ASSERT_THAT(listen(abstract_stream.get(), 1), SyscallSucceeds());
      ASSERT_THAT(listen(path_stream.get(), 1), SyscallSucceeds());
    }

    // Unbound datagram client: abstract stream peer -> ECONNREFUSED, path stream peer ->
    // EPROTOTYPE.
    fbl::unique_fd unbound_dgram(socket(AF_UNIX, SOCK_DGRAM, 0));
    ASSERT_THAT(unbound_dgram.get(), SyscallSucceeds());
    EXPECT_THAT(connect(unbound_dgram.get(), reinterpret_cast<struct sockaddr*>(&abstract_srv_addr),
                        abstract_srv_len),
                SyscallFailsWithErrno(ECONNREFUSED));
    EXPECT_THAT(connect(unbound_dgram.get(), reinterpret_cast<struct sockaddr*>(&path_srv_addr),
                        path_srv_len),
                SyscallFailsWithErrno(EPROTOTYPE));

    // Abstract-bound datagram client connecting to a path-bound stream peer must still return
    // EPROTOTYPE (determined by the peer's address, not the client's).
    fbl::unique_fd abstract_dgram(socket(AF_UNIX, SOCK_DGRAM, 0));
    ASSERT_THAT(abstract_dgram.get(), SyscallSucceeds());
    struct sockaddr_un abstract_cli_addr = {};
    socklen_t abstract_cli_len = MakeAbstractUnixAddr(
        fxl::StringPrintf("starnix_dgram_mismatch_cli_%d_%d", getpid(), listen_server ? 1 : 0),
        &abstract_cli_addr);
    ASSERT_THAT(bind(abstract_dgram.get(), reinterpret_cast<struct sockaddr*>(&abstract_cli_addr),
                     abstract_cli_len),
                SyscallSucceeds());
    EXPECT_THAT(connect(abstract_dgram.get(), reinterpret_cast<struct sockaddr*>(&path_srv_addr),
                        path_srv_len),
                SyscallFailsWithErrno(EPROTOTYPE));

    // Path-bound datagram client connecting to an abstract stream peer must still return
    // ECONNREFUSED (determined by the peer's address, not the client's).
    fbl::unique_fd path_dgram(socket(AF_UNIX, SOCK_DGRAM, 0));
    ASSERT_THAT(path_dgram.get(), SyscallSucceeds());
    struct sockaddr_un path_cli_addr = {};
    std::string cli_path =
        fxl::StringPrintf("%s/dgram_%d", temp_dir.path().c_str(), listen_server ? 1 : 0);
    socklen_t path_cli_len = make_path_addr(cli_path, &path_cli_addr);
    ASSERT_THAT(
        bind(path_dgram.get(), reinterpret_cast<struct sockaddr*>(&path_cli_addr), path_cli_len),
        SyscallSucceeds());
    EXPECT_THAT(connect(path_dgram.get(), reinterpret_cast<struct sockaddr*>(&abstract_srv_addr),
                        abstract_srv_len),
                SyscallFailsWithErrno(ECONNREFUSED));
  }
}

TEST(UnixSocket, RebindAlreadyBoundSocketDoesNotCreateNode) {
  test_helper::ScopedTempDir temp_dir;
  ASSERT_FALSE(temp_dir.path().empty());

  const std::string initial_path = temp_dir.path() + "/initial_sock";
  const std::string empty_dir = temp_dir.path() + "/empty_dir";
  ASSERT_THAT(mkdir(empty_dir.c_str(), 0755), SyscallSucceeds());
  const std::string second_path = empty_dir + "/second_sock";

  auto make_unix_addr = [](const std::string& path, struct sockaddr_un* addr, socklen_t* addr_len) {
    ASSERT_LT(path.size(), sizeof(addr->sun_path));
    memset(addr, 0, sizeof(*addr));
    addr->sun_family = AF_UNIX;
    memcpy(addr->sun_path, path.c_str(), path.size() + 1);
    *addr_len = static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + path.size() + 1);
  };

  struct sockaddr_un initial_addr = {};
  socklen_t initial_len = 0;
  ASSERT_NO_FATAL_FAILURE(make_unix_addr(initial_path, &initial_addr, &initial_len));

  struct sockaddr_un second_addr = {};
  socklen_t second_len = 0;
  ASSERT_NO_FATAL_FAILURE(make_unix_addr(second_path, &second_addr, &second_len));

  fbl::unique_fd sock(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(sock.is_valid()) << strerror(errno);
  ASSERT_THAT(
      bind(sock.get(), reinterpret_cast<const struct sockaddr*>(&initial_addr), initial_len),
      SyscallSucceeds());

  // Rebinding an already-bound socket to a new path fails with EINVAL without creating a node or
  // preventing rmdir() on the enclosing directory.
  EXPECT_THAT(bind(sock.get(), reinterpret_cast<const struct sockaddr*>(&second_addr), second_len),
              SyscallFailsWithErrno(EINVAL));
  struct stat st = {};
  EXPECT_THAT(stat(second_path.c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(rmdir(empty_dir.c_str()), SyscallSucceeds());

  // Rebinding an already-bound socket into a non-writable directory without CAP_DAC_OVERRIDE
  // fails with EACCES rather than EINVAL (after directory permission checks).
  const std::string ro_dir = temp_dir.path() + "/ro_dir";
  ASSERT_THAT(mkdir(ro_dir.c_str(), 0555), SyscallSucceeds());
  ASSERT_THAT(chmod(ro_dir.c_str(), 0555), SyscallSucceeds());
  const std::string ro_path = ro_dir + "/ro_sock";
  struct sockaddr_un ro_addr = {};
  socklen_t ro_len = 0;
  ASSERT_NO_FATAL_FAILURE(make_unix_addr(ro_path, &ro_addr, &ro_len));

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&] {
    if (test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE)) {
      test_helper::DropAllCapabilities();
    }
    EXPECT_THAT(bind(sock.get(), reinterpret_cast<const struct sockaddr*>(&ro_addr), ro_len),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(stat(ro_path.c_str(), &st), SyscallFailsWithErrno(ENOENT));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
  EXPECT_THAT(rmdir(ro_dir.c_str()), SyscallSucceeds());

  // Targeting an existing path with an already-bound socket still fails with EADDRINUSE.
  EXPECT_THAT(
      bind(sock.get(), reinterpret_cast<const struct sockaddr*>(&initial_addr), initial_len),
      SyscallFailsWithErrno(EADDRINUSE));
}

}  // namespace
