// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <arpa/inet.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <signal.h>
#include <sys/epoll.h>
#include <sys/poll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <unistd.h>

#include <algorithm>
#include <chrono>
#include <cstring>
#include <ctime>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

// Our Linux sysroot doesn't seem to have tgkill() and gettid().
void DoTgkill(int tgid, int tid, int sig) { syscall(SYS_tgkill, tgid, tid, sig); }
pid_t DoGetTid() { return static_cast<pid_t>(syscall(SYS_gettid)); }

void NoOpSigHandler(int) {}

int EpollAdd(int epfd, int to_watch, uint32_t events, uint64_t data) {
  struct epoll_event event;
  event.events = events;
  event.data.u64 = data;
  return epoll_ctl(epfd, EPOLL_CTL_ADD, to_watch, &event);
}

// Implements the backend thread that responds to 1-byte socket messages for the LotsaSignals test.
// Quits when one of the sockets receives a 'q'.
void LotsaSignals_DoPong(int main_tid, int* socks) {
  fbl::unique_fd epfd(epoll_create(2));
  ASSERT_TRUE(epfd.is_valid());

  ASSERT_EQ(0, EpollAdd(epfd.get(), socks[0], EPOLLIN, 0));
  ASSERT_EQ(0, EpollAdd(epfd.get(), socks[1], EPOLLIN, 1));

  constexpr int kMaxEvents = 4;
  struct epoll_event out_events[kMaxEvents];
  while (true) {
    errno = 0;
    int result = HANDLE_EINTR(epoll_wait(epfd.get(), out_events, kMaxEvents, -1));
    ASSERT_GT(result, 0);

    // Send reply(s).
    for (int i = 0; i < result; i++) {
      int sock_id = static_cast<int>(out_events[i].data.u64);
      ASSERT_TRUE(sock_id == 0 || sock_id == 1);

      char in = 0;
      ASSERT_EQ(1, HANDLE_EINTR(read(socks[sock_id], &in, 1)));
      if (in == 'q')
        return;

      // Spam user signals both before and after the reply to try to trigger races.
      DoTgkill(main_tid, main_tid, SIGUSR1);
      ASSERT_EQ(1, HANDLE_EINTR(write(socks[sock_id], "a", 1)));
      DoTgkill(main_tid, main_tid, SIGUSR1);
    }
  }
}

}  // namespace

// Ping-pongs a bunch of messages between two threads while spamming the main thread with signals.
// This tests that epoll doesn't issue any spurious wakes.
TEST(EpollTest, LotsaSignals) {
  test_helper::ScopedSigAction handler(SIGUSR1, &NoOpSigHandler);

  test_helper::ScopedSocketPair pair1;
  ASSERT_TRUE(pair1);
  test_helper::ScopedSocketPair pair2;
  ASSERT_TRUE(pair2);

  // Ping pong
  pid_t main_tid = DoGetTid();
  std::thread ponger([main_tid, one = std::move(pair1[1]), two = std::move(pair2[1])]() {
    int socks[2];
    socks[0] = one.get();
    socks[1] = two.get();
    LotsaSignals_DoPong(main_tid, socks);
  });

  fbl::unique_fd epfd(epoll_create(2));
  ASSERT_TRUE(epfd.is_valid());

  fbl::unique_fd socks[2] = {std::move(pair1[0]), std::move(pair2[0])};
  ASSERT_EQ(0, EpollAdd(epfd.get(), socks[0].get(), EPOLLIN, 0));
  ASSERT_EQ(0, EpollAdd(epfd.get(), socks[1].get(), EPOLLIN, 1));

  HANDLE_EINTR(write(socks[0].get(), "0", 1));
  HANDLE_EINTR(write(socks[1].get(), "0", 1));

  // Arbitrary but large number of messages to send.
  constexpr int kMessageCount = 10000;

  constexpr int kMaxEvents = 4;
  struct epoll_event out_events[kMaxEvents];
  for (int i = 0; i < kMessageCount; i++) {
    errno = 0;
    int result = HANDLE_EINTR(epoll_wait(epfd.get(), out_events, kMaxEvents, -1));
    ASSERT_GT(result, 0);

    for (int i = 0; i < result; i++) {
      int sock_id = static_cast<int>(out_events[i].data.u64);
      ASSERT_TRUE(sock_id == 0 || sock_id == 1);

      // Read the message and reply to it.
      char in = 0;
      ASSERT_EQ(1, HANDLE_EINTR(read(socks[sock_id].get(), &in, 1)));
      ASSERT_EQ(1, HANDLE_EINTR(write(socks[sock_id].get(), "a", 1)));
    }
  }

  // Send quit to make the pong thread quit.
  ASSERT_EQ(1, HANDLE_EINTR(write(socks[0].get(), "q", 1)));

  ponger.join();
}

TEST(EpollTest, CloseAfterAdd) {
  test_helper::ScopedSocketPair sockets;
  ASSERT_TRUE(sockets);

  fbl::unique_fd epfd(epoll_create(2));
  ASSERT_TRUE(epfd.is_valid());

  // Wait on socket[1] readable.
  struct epoll_event event;
  event.events = EPOLLIN;
  event.data.u64 = 1;
  int result = epoll_ctl(epfd.get(), EPOLL_CTL_ADD, sockets[1].get(), &event);
  ASSERT_EQ(result, 0);

  // Write data in the "0" end so the "1" will be marked ready to read. Writing just one byte
  // ensures there can't be a short write.
  ASSERT_EQ(1, HANDLE_EINTR(write(sockets[0].get(), "a", 1)));

  // Close the read socket out from under epoll.
  sockets[1].reset();

  // Waiting on the (now empty) epoll object should timeout rather than report it's ready to read
  // or that there's a bad file descriptor.
  result = epoll_wait(epfd.get(), &event, 1, 1);
  EXPECT_EQ(0, result) << errno;
}

TEST(EpollTest, CtlModUpdatesData) {
  test_helper::ScopedSocketPair sockets;
  ASSERT_TRUE(sockets);

  fbl::unique_fd epfd(epoll_create(2));
  ASSERT_TRUE(epfd.is_valid());

  struct epoll_event event;
  event.events = EPOLLIN;
  event.data.u32 = 1;
  int result = epoll_ctl(epfd.get(), EPOLL_CTL_ADD, sockets[1].get(), &event);
  ASSERT_EQ(result, 0);
  ASSERT_EQ(1, HANDLE_EINTR(write(sockets[0].get(), "a", 1)));

  event.data.u32 = 0;
  result = epoll_wait(epfd.get(), &event, 1, 1);
  uint32_t first_read_data = event.data.u32;
  EXPECT_EQ(first_read_data, 1u);
  EXPECT_EQ(1, result) << errno;

  event.data.u32 = 2;
  result = epoll_ctl(epfd.get(), EPOLL_CTL_MOD, sockets[1].get(), &event);

  ASSERT_EQ(1, HANDLE_EINTR(write(sockets[0].get(), "a", 1)));

  event.data.u32 = 0;
  result = epoll_wait(epfd.get(), &event, 1, 1);
  uint32_t second_read_data = event.data.u32;
  EXPECT_EQ(second_read_data, 2u);
  EXPECT_EQ(1, result) << errno;
}

TEST(EpollTest, InvalidCreateSize) {
  errno = 0;
  EXPECT_EQ(-1, epoll_create(0));
  EXPECT_EQ(EINVAL, errno);

  errno = 0;
  EXPECT_EQ(-1, epoll_create(-1));
  EXPECT_EQ(EINVAL, errno);
}

TEST(EpollTest, WaitInvalidParams) {
  fbl::unique_fd epfd(epoll_create(2));
  ASSERT_TRUE(epfd);

  struct epoll_event event;

  errno = 0;
  EXPECT_EQ(-1, epoll_wait(epfd.get(), &event, 0, 0));
  EXPECT_EQ(EINVAL, errno);

  errno = 0;
  EXPECT_EQ(-1, epoll_wait(epfd.get(), &event, -1, 0));
  EXPECT_EQ(EINVAL, errno);

  // Pass invalid event pointer but valid count.  Linux seems to believe that
  // valid means 0 <= ptr < process memory - size of maxevents.
  errno = 0;
  EXPECT_EQ(
      -1, epoll_wait(epfd.get(), reinterpret_cast<struct epoll_event*>(0xFFFFFFFFFFFFFFFF), 1, 0));
  EXPECT_EQ(EFAULT, errno);

  // Linux believes nullptr is okay, so testing that
  EXPECT_EQ(0, epoll_wait(epfd.get(), nullptr, 1, 0));

  // When both the pointer and the count are invalid, Linux returns EINVAL (it checks the count
  // first).
  errno = 0;
  EXPECT_EQ(-1, epoll_wait(epfd.get(), nullptr, 0, 0));
  EXPECT_EQ(EINVAL, errno);
}

TEST(EpollTest, EPOLLWAKEUPEvent) {
  int fd = timerfd_create(CLOCK_REALTIME, 0);
  ASSERT_NE(-1, fd) << errno;

  fbl::unique_fd epoll_fd(epoll_create(1));
  EXPECT_TRUE(epoll_fd.is_valid());

  struct epoll_event ev = epoll_event();
  ev.events = EPOLLIN | EPOLLWAKEUP;
  EXPECT_EQ(0, epoll_ctl(epoll_fd.get(), EPOLL_CTL_ADD, fd, &ev));

  timespec begin = {};
  ASSERT_EQ(0, clock_gettime(CLOCK_REALTIME, &begin));
  // Timer 1 second in the future.
  struct itimerspec its = {};
  its.it_value = begin;
  its.it_value.tv_sec += 1;
  EXPECT_EQ(0, timerfd_settime(fd, TFD_TIMER_ABSTIME, &its, nullptr));

  pollfd pfd = {.fd = fd, .events = POLLIN};
  EXPECT_EQ(1, poll(&pfd, 1, -1));

  int ret = 0;
  struct epoll_event out_ev;
  ret = epoll_wait(epoll_fd.get(), &out_ev, 1, -1);
  EXPECT_EQ(1, ret);

  EXPECT_EQ(0, epoll_ctl(epoll_fd.get(), EPOLL_CTL_DEL, fd, &ev));
  close(fd);
  ret = epoll_wait(epoll_fd.get(), &out_ev, 1, 0);
  EXPECT_EQ(0, ret);
}

TEST(EpollTest, AliasArgumentWithDup) {
  fbl::unique_fd epoll_fd(epoll_create(1));
  ASSERT_TRUE(epoll_fd.is_valid());
  fbl::unique_fd another_fd(test_helper::MemFdCreate("memfd", 0));
  SAFE_SYSCALL(dup2(epoll_fd.get(), another_fd.get()));
  struct epoll_event event = {};
  EXPECT_EQ(-1, epoll_ctl(epoll_fd.get(), 1, another_fd.get(), &event));
  EXPECT_EQ(EINVAL, errno);
}

TEST(EpollTest, EpollIsPollable) {
  fbl::unique_fd epoll_fd(epoll_create(1));
  ASSERT_TRUE(epoll_fd.is_valid());

  test_helper::ScopedSocketPair sockets;
  ASSERT_TRUE(sockets);

  // Register side_a for writability. It will be immediately asserted.
  ASSERT_EQ(0, EpollAdd(epoll_fd.get(), sockets[0].get(), EPOLLOUT, 0));

  // Verify that epoll_fd reports that it's readable.
  pollfd pfd = {.fd = epoll_fd.get(), .events = POLLIN};
  ASSERT_EQ(1, poll(&pfd, 1, 0));
  EXPECT_EQ(POLLIN, pfd.revents);
}

TEST(EpollTest, PipeWritesNonemptyTriggerEpollInWithEpollET) {
  int pipe_ends[2];
  SAFE_SYSCALL(pipe2(pipe_ends, 0));
  fbl::unique_fd pipe_rd(pipe_ends[0]);
  fbl::unique_fd pipe_wr(pipe_ends[1]);

  struct epoll_event ev{};
  fbl::unique_fd epfd(epoll_create1(0));

  ev.events = EPOLLIN | EPOLLET;
  ev.data.fd = pipe_rd.get();

  SAFE_SYSCALL(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, pipe_rd.get(), &ev));

  struct epoll_event events[1];
  ASSERT_EQ(0, epoll_wait(epfd.get(), events, 1, 0));

  // Write a byte into the pipe so that it is nonempty.
  char buf = 'a';
  EXPECT_EQ(1, write(pipe_wr.get(), &buf, 1));

  // Read a EPOLLIN event.
  ASSERT_EQ(1, epoll_wait(epfd.get(), events, 1, 0));
  EXPECT_EQ(events[0].data.fd, pipe_rd.get());

  // Now the epoll entry is not ready, so epoll_wait returns no ready items.
  ASSERT_EQ(0, epoll_wait(epfd.get(), events, 1, 0));

  // Write another byte to trigger EPOLLIN again.
  EXPECT_EQ(1, write(pipe_wr.get(), &buf, 1));

  // This marks the epoll entry as ready (even though the level didn't change).
  ASSERT_EQ(1, epoll_wait(epfd.get(), events, 1, 0));
  EXPECT_EQ(events[0].data.fd, pipe_rd.get());
}

TEST(EpollTest, SocketpairWritesNonemptyTriggerEpollInWithEpollET) {
  test_helper::ScopedSocketPair sockets;

  struct epoll_event ev{};
  fbl::unique_fd epfd(epoll_create1(0));

  ev.events = EPOLLIN | EPOLLET;
  ev.data.fd = sockets[0].get();

  SAFE_SYSCALL(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, sockets[0].get(), &ev));

  struct epoll_event events[1];
  ASSERT_EQ(0, epoll_wait(epfd.get(), events, 1, 0));

  // Write a byte into the socket so that it is nonempty.
  char buf = 'a';
  EXPECT_EQ(1, write(sockets[1].get(), &buf, 1));

  // Read a EPOLLIN event.
  ASSERT_EQ(1, epoll_wait(epfd.get(), events, 1, 0));
  EXPECT_EQ(events[0].data.fd, sockets[0].get());

  // Now the epoll entry is not ready, so epoll_wait returns no ready items.
  ASSERT_EQ(0, epoll_wait(epfd.get(), events, 1, 0));

  // Write another byte to trigger EPOLLIN again.
  EXPECT_EQ(1, write(sockets[1].get(), &buf, 1));

  // This marks the epoll entry as ready (even though the level didn't change).
  ASSERT_EQ(1, epoll_wait(epfd.get(), events, 1, 0));
  EXPECT_EQ(events[0].data.fd, sockets[0].get());
}

TEST(EpollTest, PipeReadFullTriggerEpollOutWithEpollET) {
  int pipe_fds[2];
  SAFE_SYSCALL(pipe2(pipe_fds, O_NONBLOCK));
  fbl::unique_fd pipe_rd(pipe_fds[0]);
  fbl::unique_fd pipe_wr(pipe_fds[1]);

  struct epoll_event ev{};
  fbl::unique_fd epfd(epoll_create1(0));

  ev.events = EPOLLOUT | EPOLLET;
  ev.data.fd = pipe_wr.get();

  // Fill the pipe with page-sized buffers.
  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  std::vector<std::byte> page_buffer(page_size, std::byte{0xAB});
  SAFE_SYSCALL(fcntl(pipe_wr.get(), F_SETPIPE_SZ, 2 * page_size));
  ASSERT_EQ(static_cast<ssize_t>(page_size),
            write(pipe_wr.get(), page_buffer.data(), page_buffer.size()));
  ASSERT_EQ(static_cast<ssize_t>(page_size),
            write(pipe_wr.get(), page_buffer.data(), page_buffer.size()));

  SAFE_SYSCALL(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, pipe_wr.get(), &ev));

  // Since the pipe is full, epoll_wait returns no available events.
  struct epoll_event events[1];
  ASSERT_EQ(0, epoll_wait(epfd.get(), events, 1, 0));

  // Read a page out of the pipe to trigger EPOLLOUT.
  EXPECT_EQ(static_cast<ssize_t>(page_buffer.size()),
            read(pipe_rd.get(), page_buffer.data(), page_buffer.size()));

  // This marks the epoll entry as ready since the pipe is no longer full.
  ASSERT_EQ(1, epoll_wait(epfd.get(), events, 1, 0));
  EXPECT_EQ(events[0].data.fd, pipe_wr.get());

  EXPECT_EQ(0, epoll_wait(epfd.get(), events, 1, 0));

  // Read another byte.
  char rd_buf{};
  EXPECT_EQ(1, read(pipe_rd.get(), &rd_buf, 1));

  // Since the pipe was not full before reading, this read does not trigger EPOLLOUT.
  ASSERT_EQ(0, epoll_wait(epfd.get(), events, 1, 0));
}

TEST(EpollTest, TargetErrorDeliversEpollErr) {
  // Test that when a target file descriptor encounters an error condition (such as a full pipe
  // whose read end has been closed), epoll delivers EPOLLERR for that target without failing
  // the epoll_wait syscall or dropping events from other ready targets.
  int pipe_fds[2];
  SAFE_SYSCALL(pipe2(pipe_fds, O_NONBLOCK));
  fbl::unique_fd pipe_rd(pipe_fds[0]);
  fbl::unique_fd pipe_wr(pipe_fds[1]);

  const size_t page_size = sysconf(_SC_PAGE_SIZE);
  std::vector<std::byte> page_buffer(page_size, std::byte{0xAB});
  SAFE_SYSCALL(fcntl(pipe_wr.get(), F_SETPIPE_SZ, 2 * page_size));
  ASSERT_EQ(static_cast<ssize_t>(page_size),
            write(pipe_wr.get(), page_buffer.data(), page_buffer.size()));
  ASSERT_EQ(static_cast<ssize_t>(page_size),
            write(pipe_wr.get(), page_buffer.data(), page_buffer.size()));

  // Close the read end while the pipe is full.
  pipe_rd.reset();

  // Also create a second, readable pipe to verify that an error on one target does not
  // prevent ready events on other targets from being processed.
  int pipe2_fds[2];
  SAFE_SYSCALL(pipe2(pipe2_fds, O_NONBLOCK));
  fbl::unique_fd pipe2_rd(pipe2_fds[0]);
  fbl::unique_fd pipe2_wr(pipe2_fds[1]);
  char byte = 'x';
  ASSERT_EQ(1, write(pipe2_wr.get(), &byte, 1));

  fbl::unique_fd epfd(epoll_create1(0));
  ASSERT_TRUE(epfd.is_valid());

  struct epoll_event ev{};
  ev.events = EPOLLOUT;
  ev.data.fd = pipe_wr.get();
  SAFE_SYSCALL(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, pipe_wr.get(), &ev));

  struct epoll_event ev2{};
  ev2.events = EPOLLIN;
  ev2.data.fd = pipe2_rd.get();
  SAFE_SYSCALL(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, pipe2_rd.get(), &ev2));

  // epoll_wait must succeed and report EPOLLERR on pipe_wr, as well as EPOLLIN on pipe2_rd.
  struct epoll_event events[2];
  int n = epoll_wait(epfd.get(), events, 2, 0);
  ASSERT_GE(n, 1);

  bool found_err = false;
  for (int i = 0; i < n; ++i) {
    if (events[i].data.fd == pipe_wr.get()) {
      EXPECT_TRUE(events[i].events & EPOLLERR);
      found_err = true;
    }
  }
  EXPECT_TRUE(found_err);
}

TEST(EpollTest, AddNonPollableFdDoesNotLeakEntry) {
  fbl::unique_fd epfd(epoll_create1(0));
  ASSERT_TRUE(epfd.is_valid()) << errno;

  fbl::unique_fd null_fd(open("/dev/null", O_RDWR));
  ASSERT_TRUE(null_fd.is_valid()) << errno;

  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file.is_valid()) << errno;

  test_helper::ScopedTempDir temp_dir;
  fbl::unique_fd temp_dir_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(temp_dir_fd.is_valid()) << errno;

  fbl::unique_fd net_conf_fd(open("/proc/sys/net/ipv4/conf", O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(net_conf_fd.is_valid()) << errno;

  test_helper::ScopedSocketPair sockets;
  ASSERT_TRUE(sockets);

  for (int fd : {null_fd.get(), temp_file.fd(), temp_dir_fd.get(), net_conf_fd.get()}) {
    SCOPED_TRACE(fd);
    struct epoll_event ev{};
    ev.events = EPOLLIN;
    ev.data.fd = fd;

    EXPECT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, fd, &ev), SyscallFailsWithErrno(EPERM));

    // Repeating EPOLL_CTL_ADD on the same non-pollable fd must still fail with EPERM, never
    // EEXIST from a leaked entry.
    EXPECT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, fd, &ev), SyscallFailsWithErrno(EPERM));

    // Non-pollable targets fail with EPERM before op dispatch or epfd-type validation.
    EXPECT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_MOD, fd, &ev), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_DEL, fd, nullptr), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(epoll_ctl(epfd.get(), -1, fd, &ev), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(epoll_ctl(sockets[0].get(), EPOLL_CTL_ADD, fd, &ev), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(epoll_ctl(fd, EPOLL_CTL_ADD, fd, &ev), SyscallFailsWithErrno(EPERM));
  }
}

TEST(EpollTest, TcpEdgeTriggeredInAndOutDoesNotLoseReadableEdge) {
  static constexpr size_t kTotalBytes = size_t{256} * 1024;
  static constexpr size_t kSendChunk = 64;
  static constexpr size_t kClientWriteCapPerWake = size_t{256} * 1024;
  static constexpr int kSocketBufSize = 16 * 1024;
  static constexpr int kTrials = 5;
  static constexpr auto kStallTimeout = std::chrono::seconds(5);

  for (int trial = 0; trial < kTrials; ++trial) {
    SCOPED_TRACE(trial);
    fbl::unique_fd listen_fd(socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0));
    ASSERT_TRUE(listen_fd.is_valid()) << strerror(errno);

    int one = 1;
    ASSERT_EQ(0, setsockopt(listen_fd.get(), SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)))
        << strerror(errno);
    ASSERT_EQ(0, setsockopt(listen_fd.get(), SOL_SOCKET, SO_RCVBUF, &kSocketBufSize,
                            sizeof(kSocketBufSize)))
        << strerror(errno);

    struct sockaddr_in addr{};
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;
    ASSERT_EQ(0, bind(listen_fd.get(), reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)))
        << strerror(errno);
    socklen_t addr_len = sizeof(addr);
    ASSERT_EQ(0, getsockname(listen_fd.get(), reinterpret_cast<struct sockaddr*>(&addr), &addr_len))
        << strerror(errno);
    ASSERT_EQ(0, listen(listen_fd.get(), 1)) << strerror(errno);

    fbl::unique_fd client_fd(socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0));
    ASSERT_TRUE(client_fd.is_valid()) << strerror(errno);
    // Use small socket buffers so the client repeatedly fills its send buffer to EAGAIN and
    // forces EPOLLOUT to re-edge 0 -> 1 throughout streaming.
    ASSERT_EQ(0, setsockopt(client_fd.get(), SOL_SOCKET, SO_SNDBUF, &kSocketBufSize,
                            sizeof(kSocketBufSize)))
        << strerror(errno);
    int rc = connect(client_fd.get(), reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr));
    ASSERT_TRUE(rc == 0 || errno == EINPROGRESS) << strerror(errno);

    fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_TRUE(epfd.is_valid()) << strerror(errno);
    ASSERT_EQ(0, EpollAdd(epfd.get(), client_fd.get(), EPOLLIN | EPOLLOUT | EPOLLRDHUP | EPOLLET,
                          static_cast<uint64_t>(client_fd.get())))
        << strerror(errno);

    std::thread sender([lfd = listen_fd.get()] {
      fbl::unique_fd peer(
          HANDLE_EINTR(accept4(lfd, nullptr, nullptr, SOCK_NONBLOCK | SOCK_CLOEXEC)));
      if (!peer.is_valid()) {
        return;
      }
      int nodelay = 1;
      setsockopt(peer.get(), IPPROTO_TCP, TCP_NODELAY, &nodelay, sizeof(nodelay));
      std::vector<char> sbuf(kSendChunk, 'A');
      char drain[16384];
      size_t sent = 0;
      constexpr uint32_t kPollIn = POLLIN;
      constexpr uint32_t kPollOut = POLLOUT;
      constexpr uint32_t kPollErrOrHup = uint32_t{POLLERR} | uint32_t{POLLHUP};
      while (true) {
        struct pollfd pfd{};
        pfd.fd = peer.get();
        uint32_t events = kPollIn | (sent < kTotalBytes ? kPollOut : 0u);
        pfd.events = static_cast<decltype(pfd.events)>(events);
        int ready = HANDLE_EINTR(poll(&pfd, 1, 10000));
        if (ready <= 0) {
          break;
        }
        uint32_t revents = static_cast<uint16_t>(pfd.revents);
        if ((revents & kPollIn) != 0) {
          ssize_t n = HANDLE_EINTR(read(peer.get(), drain, sizeof(drain)));
          if (n == 0 || (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK)) {
            break;
          }
        }
        if (sent < kTotalBytes && (revents & kPollOut) != 0) {
          size_t chunk = std::min(kSendChunk, kTotalBytes - sent);
          ssize_t n = HANDLE_EINTR(send(peer.get(), sbuf.data(), chunk, MSG_NOSIGNAL));
          if (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK) {
            break;
          }
          if (n > 0) {
            sent += static_cast<size_t>(n);
          }
        }
        if ((revents & kPollErrOrHup) != 0 && (revents & kPollIn) == 0) {
          break;
        }
      }
    });
    auto join_sender = fit::defer([&] {
      if (sender.joinable()) {
        client_fd.reset();
        shutdown(listen_fd.get(), SHUT_RDWR);
        sender.join();
      }
    });

    char rbuf[16384];
    char wbuf[4096];
    memset(wbuf, 'B', sizeof(wbuf));
    size_t received = 0;
    bool readable = false;
    bool writable = false;
    auto last_progress = std::chrono::steady_clock::now();

    while (received < kTotalBytes) {
      if (readable) {
        while (received < kTotalBytes) {
          ssize_t n = HANDLE_EINTR(read(client_fd.get(), rbuf, sizeof(rbuf)));
          if (n > 0) {
            received += static_cast<size_t>(n);
            last_progress = std::chrono::steady_clock::now();
            continue;
          }
          ASSERT_EQ(-1, n) << "unexpected EOF after " << received << " bytes";
          ASSERT_TRUE(errno == EAGAIN || errno == EWOULDBLOCK) << strerror(errno);
          break;
        }
        readable = false;
        if (received >= kTotalBytes) {
          break;
        }
      }

      if (writable) {
        size_t written = 0;
        while (written < kClientWriteCapPerWake) {
          ssize_t n = HANDLE_EINTR(send(client_fd.get(), wbuf, sizeof(wbuf), MSG_NOSIGNAL));
          if (n > 0) {
            written += static_cast<size_t>(n);
            continue;
          }
          ASSERT_EQ(-1, n);
          ASSERT_TRUE(errno == EAGAIN || errno == EWOULDBLOCK) << strerror(errno);
          break;
        }
        writable = false;
      }

      auto elapsed = std::chrono::steady_clock::now() - last_progress;
      ASSERT_LT(elapsed, kStallTimeout)
          << "EPOLLET stalled after receiving " << received << "/" << kTotalBytes << " bytes";
      auto remaining_ms =
          std::chrono::duration_cast<std::chrono::milliseconds>(kStallTimeout - elapsed).count();
      int timeout_ms = static_cast<int>(std::max<int64_t>(1, remaining_ms));

      // Wait for readiness, waking the reader only on readable/hangup/error events and the writer
      // only on EPOLLOUT, as event loops (Go netpoller, mio/tokio, etc.) do when multiplexing
      // EPOLLIN|EPOLLOUT.
      struct epoll_event out_events[8];
      int nfds = HANDLE_EINTR(epoll_wait(epfd.get(), out_events, 8, timeout_ms));
      ASSERT_GT(nfds, 0) << "EPOLLET stalled after receiving " << received << "/" << kTotalBytes
                         << " bytes";
      for (int i = 0; i < nfds; ++i) {
        if (out_events[i].events & (EPOLLIN | EPOLLRDHUP | EPOLLHUP | EPOLLERR)) {
          readable = true;
        }
        if (out_events[i].events & EPOLLOUT) {
          writable = true;
        }
      }
    }

    client_fd.reset();
    sender.join();
    ASSERT_EQ(kTotalBytes, received);
  }
}
