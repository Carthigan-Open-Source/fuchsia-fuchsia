// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/stdcompat/string_view.h>
#include <poll.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/klog.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <charconv>
#include <chrono>
#include <string>
#include <string_view>
#include <utility>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/prctl.h>
#include <linux/securebits.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

// See "The symbolic names are defined in the kernel source, but are
// not exported to user space; you will either need to use the numbers,
// or define the names yourself" at syslog(2).
constexpr int SYSLOG_ACTION_CLOSE = 0;
constexpr int SYSLOG_ACTION_OPEN = 1;
constexpr int SYSLOG_ACTION_READ = 2;
constexpr int SYSLOG_ACTION_READ_ALL = 3;
constexpr int SYSLOG_ACTION_READ_CLEAR = 4;
constexpr int SYSLOG_ACTION_CLEAR = 5;
constexpr int SYSLOG_ACTION_CONSOLE_OFF = 6;
constexpr int SYSLOG_ACTION_CONSOLE_ON = 7;
constexpr int SYSLOG_ACTION_CONSOLE_LEVEL = 8;
constexpr int SYSLOG_ACTION_SIZE_UNREAD = 9;
constexpr int SYSLOG_ACTION_SIZE_BUFFER = 10;

// Reads a single record from `/dev/kmsg`, retrying on `EINTR` and `EPIPE` up to
// a fixed attempt limit. Per Linux's Documentation/ABI/testing/dev-kmsg, when
// messages get overwritten in the circular buffer while `/dev/kmsg` is kept
// open, the next `read()` returns `-1` with `errno == EPIPE` and updates the
// seek position to the next available record for subsequent reads.
ssize_t ReadDevKmsgRecord(int fd, char *buf, size_t buf_size) {
  constexpr int kMaxAttempts = 10;
  int attempts = 0;
  while (attempts < kMaxAttempts) {
    ssize_t size_read = read(fd, buf, buf_size);
    if (size_read != -1) {
      return size_read;
    }
    if (errno != EINTR && errno != EPIPE) {
      break;
    }
    ++attempts;
  }
  return -1;
}

std::string MakeUniqueTag(std::string_view prefix) {
  const auto unique_tag = std::chrono::steady_clock::now().time_since_epoch().count();
  return std::string(prefix) + "-" + std::to_string(getpid()) + "-" + std::to_string(unique_tag);
}

void WriteKmsg(int fd, std::string_view msg) {
  ASSERT_THAT(write(fd, msg.data(), msg.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(msg.size())));
}

// Polls `SYSLOG_ACTION_READ_ALL` until `predicate(snapshot)` returns true or `deadline` expires.
template <typename Predicate>
void WaitForSyslogReadAll(std::chrono::steady_clock::time_point deadline, Predicate &&predicate) {
  int buf_size = klogctl(SYSLOG_ACTION_SIZE_BUFFER, nullptr, 0);
  ASSERT_THAT(buf_size, SyscallSucceedsWithValue(::testing::Gt(0)));
  std::string buf(static_cast<size_t>(buf_size), '\0');

  while (std::chrono::steady_clock::now() < deadline) {
    int n = klogctl(SYSLOG_ACTION_READ_ALL, buf.data(), static_cast<int>(buf.size()));
    ASSERT_THAT(n, SyscallSucceedsWithValue(::testing::Ge(0)));
    if (predicate(std::string_view(buf.data(), static_cast<size_t>(n)))) {
      return;
    }
    usleep(1000);
  }
  FAIL() << "Timed out waiting for SYSLOG_ACTION_READ_ALL condition";
}

// Longer than Starnix's 10-second synchronous Archivist timeout (`ARCHIVIST_SYNC_TIMEOUT`) so
// slow emulator or sanitizer runs do not spuriously exhaust test deadlines.
constexpr auto kLogWaitTimeout = std::chrono::seconds(15);

int RemainingTimeoutMs(std::chrono::steady_clock::time_point deadline) {
  auto now = std::chrono::steady_clock::now();
  auto remaining_ms = std::chrono::duration_cast<std::chrono::milliseconds>(deadline - now).count();
  return static_cast<int>(std::max<int64_t>(1, remaining_ms));
}

// Drains non-blocking `/dev/kmsg` records until `EAGAIN` or until `on_record` returns `false`.
// Fails the test if `deadline` expires first.
template <typename Callback>
void DrainDevKmsgNonBlocking(int fd, std::chrono::steady_clock::time_point deadline,
                             Callback &&on_record) {
  char buf[8192];
  while (std::chrono::steady_clock::now() < deadline) {
    ssize_t n = HANDLE_EINTR(read(fd, buf, sizeof(buf)));
    if (n < 0) {
      if (errno == EPIPE) {
        continue;
      }
      ASSERT_THAT(n, SyscallFailsWithErrno(EAGAIN));
      return;
    }
    ASSERT_GT(n, 0);
    if (!on_record(std::string_view(buf, static_cast<size_t>(n)))) {
      return;
    }
  }
  FAIL() << "Timed out draining /dev/kmsg";
}

// Reads a single record from an `O_NONBLOCK` `/dev/kmsg` FD up to `deadline`, retrying on `EAGAIN`
// and `EPIPE` (recording ring-buffer overruns in `saw_overrun` if provided) and returning
// `ETIMEDOUT` once `deadline` elapses.
ssize_t ReadKmsgWithDeadline(int fd, void *buf, size_t buf_size,
                             std::chrono::steady_clock::time_point deadline,
                             bool *saw_overrun = nullptr) {
  if (saw_overrun != nullptr) {
    *saw_overrun = false;
  }
  for (;;) {
    ssize_t n = HANDLE_EINTR(read(fd, buf, buf_size));
    if (n >= 0) {
      return n;
    }
    if (errno == EPIPE) {
      if (saw_overrun != nullptr) {
        *saw_overrun = true;
      }
      if (std::chrono::steady_clock::now() < deadline) {
        continue;
      }
      errno = ETIMEDOUT;
      return -1;
    }
    if (errno != EAGAIN) {
      return -1;
    }
    if (std::chrono::steady_clock::now() >= deadline) {
      errno = ETIMEDOUT;
      return -1;
    }
    struct pollfd pfd = {
        .fd = fd,
        .events = POLLIN,
        .revents = 0,
    };
    int pr = poll(&pfd, 1, RemainingTimeoutMs(deadline));
    if (pr < 0 && errno != EINTR) {
      return -1;
    }
    // Linux sets `POLLIN | POLLERR` on ring-buffer overrun, so only treat `POLLERR`/`POLLHUP` as
    // terminal `EIO` when `POLLIN` is clear.
    if (pr > 0 && (pfd.revents & POLLIN) == 0 &&
        (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) != 0) {
      errno = EIO;
      return -1;
    }
  }
}

struct ParsedKmsgRecord {
  unsigned int prefix = 0;
  uint64_t seq = 0;
  std::string record;
  size_t msg_offset = 0;

  std::string_view body() const { return std::string_view(record).substr(msg_offset); }
};

void ReadParsedKmsgRecord(int fd, std::chrono::steady_clock::time_point deadline,
                          ParsedKmsgRecord *out, bool *saw_overrun = nullptr) {
  char buf[8192];
  ssize_t n = ReadKmsgWithDeadline(fd, buf, sizeof(buf), deadline, saw_overrun);
  ASSERT_THAT(n, SyscallSucceedsWithValue(::testing::Gt(0)));
  out->record.assign(buf, static_cast<size_t>(n));

  std::string_view sv(out->record);
  const char *ptr = sv.data();
  const char *end = ptr + sv.size();
  auto parse_comma_uint = [&](auto *val) -> bool {
    auto [next, ec] = std::from_chars(ptr, end, *val);
    if (ec != std::errc() || next == ptr || next >= end || *next != ',') {
      return false;
    }
    ptr = next + 1;
    return true;
  };
  uint64_t ts_us = 0;
  ASSERT_TRUE(parse_comma_uint(&out->prefix) && parse_comma_uint(&out->seq) &&
              parse_comma_uint(&ts_us))
      << "Unexpected /dev/kmsg header: " << out->record;
  const size_t flags_start = static_cast<size_t>(ptr - sv.data());
  const size_t semi = sv.find(';', flags_start);
  const size_t newline = sv.find('\n', flags_start);
  ASSERT_TRUE(semi != std::string_view::npos && semi > flags_start && newline == sv.size() - 1 &&
              semi < newline)
      << "Unexpected /dev/kmsg record: " << out->record;
  out->msg_offset = semi + 1;
}

void WaitForParsedKmsgRecord(int fd, std::string_view needle,
                             std::chrono::steady_clock::time_point deadline,
                             ParsedKmsgRecord *out) {
  while (std::chrono::steady_clock::now() < deadline) {
    ASSERT_NO_FATAL_FAILURE(ReadParsedKmsgRecord(fd, deadline, out));
    if (cpp23::contains(out->body(), needle)) {
      return;
    }
  }
  FAIL() << "Timed out waiting for /dev/kmsg record containing: " << needle;
}

class SyslogTest : public ::testing::Test {
 public:
  void SetUp() override {
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (getuid() != 0) {
      GTEST_SKIP() << "Can only be run as root";
    }
  }
};

TEST_F(SyslogTest, ReadDevKmsg) {
  int kmsg_fd = open("/dev/kmsg", O_RDWR);
  if (kmsg_fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg for writing: %s\n", strerror(errno));
    FAIL();
  }
  const char *message = "Hello from the dev/kmsg test\n";
  write(kmsg_fd, message, strlen(message));

  char read_buffer[4096];
  do {
    ssize_t size_read = ReadDevKmsgRecord(kmsg_fd, read_buffer, sizeof(read_buffer) - 1);
    ASSERT_GT(size_read, 0) << (size_read < 0 ? strerror(errno) : "unexpected EOF");
    read_buffer[size_read] = '\0';
  } while (strstr(read_buffer, "Hello from the dev/kmsg test") == nullptr);

  close(kmsg_fd);
}

TEST_F(SyslogTest, SyslogReadAll) {
  int kmsg_fd = open("/dev/kmsg", O_WRONLY);
  if (kmsg_fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg -> %s\n", strerror(errno));
    FAIL();
  }
  const char *message = "Hello from the read-all test\n";
  write(kmsg_fd, message, strlen(message));
  close(kmsg_fd);

  int size = klogctl(SYSLOG_ACTION_SIZE_BUFFER, nullptr, 0);
  std::string buf;
  buf.resize(size);

  // Logging is an asynchronous process, so we must loop.
  do {
    int size_read = klogctl(SYSLOG_ACTION_READ_ALL, buf.data(), static_cast<int>(buf.size()));
    if (size_read <= 0) {
      fprintf(stderr, "Failed to read: %s\n", strerror(errno));
      FAIL();
    }
  } while (!cpp23::contains(buf, "Hello from the read-all test"));
}

// Parses a single `syslog(2)` line (`<prefix>[optional timestamp] body`) into `*prefix` and
// `*body`.
bool ParseSyslogLine(std::string_view line, unsigned int *prefix, std::string_view *body) {
  if (line.size() < 3 || line.front() != '<') {
    return false;
  }
  const char *ptr = line.data() + 1;
  const char *end = line.data() + line.size();
  auto [next, ec] = std::from_chars(ptr, end, *prefix);
  if (ec != std::errc() || next == ptr || next >= end || *next != '>') {
    return false;
  }
  std::string_view rest(next + 1, static_cast<size_t>(end - (next + 1)));
  if (rest.starts_with('[')) {
    size_t close = rest.find("] ");
    if (close == std::string_view::npos) {
      return false;
    }
    rest.remove_prefix(close + 2);
  }
  *body = rest;
  return true;
}

TEST_F(SyslogTest, SyslogKmsgPrefixAndLevel) {
  fbl::unique_fd kmsg_fd(open("/dev/kmsg", O_WRONLY));
  ASSERT_TRUE(kmsg_fd.is_valid()) << strerror(errno);

  const std::string tag = MakeUniqueTag("SyslogKmsgPrefix");
  struct Case {
    unsigned int level;
    std::string body;
    bool found = false;
  };
  Case cases[] = {
      {.level = 6, .body = tag + ": info"},
      {.level = 5, .body = tag + ": notice"},
      {.level = 2, .body = tag + ": crit"},
  };
  for (const auto &c : cases) {
    ASSERT_NO_FATAL_FAILURE(
        WriteKmsg(kmsg_fd.get(), "<" + std::to_string(c.level) + ">" + c.body + "\n"));
  }

  ASSERT_NO_FATAL_FAILURE(WaitForSyslogReadAll(
      std::chrono::steady_clock::now() + std::chrono::seconds(5), [&](std::string_view remaining) {
        while (!remaining.empty()) {
          size_t nl = remaining.find('\n');
          std::string_view line =
              nl == std::string_view::npos ? remaining : remaining.substr(0, nl);
          remaining.remove_prefix(nl == std::string_view::npos ? remaining.size() : nl + 1);
          for (auto &c : cases) {
            if (!c.found && cpp23::contains(line, c.body)) {
              unsigned int prefix = 0;
              std::string_view parsed_body;
              if (ParseSyslogLine(line, &prefix, &parsed_body)) {
                EXPECT_EQ(prefix & 7u, c.level) << "Line: " << line;
                EXPECT_EQ(parsed_body, c.body) << "Line: " << line;
              } else {
                ADD_FAILURE() << "Unexpected line: " << line;
              }
              c.found = true;
            }
          }
        }
        return cases[0].found && cases[1].found && cases[2].found;
      }));
}

TEST_F(SyslogTest, Read) {
  int kmsg_fd = open("/dev/kmsg", O_RDWR);
  if (kmsg_fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg for writing: %s\n", strerror(errno));
    FAIL();
  }

  // Write a first log.
  const char *first_message = "SyslogRead -- first\n";
  write(kmsg_fd, first_message, strlen(first_message));

  //// Read that first log we wrote.
  char buf[4096];
  do {
    int size_read = klogctl(SYSLOG_ACTION_READ, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0);
    buf[size_read] = '\0';
  } while (strstr(buf, "SyslogRead -- first") == nullptr);

  // Write a second log.
  const char *second_message = "SyslogRead -- second\n";
  write(kmsg_fd, second_message, strlen(second_message));

  // Check that the first log we syslog(READ) from isn't present anymore.
  do {
    int size_read = klogctl(SYSLOG_ACTION_READ, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0);
    buf[size_read] = '\0';
    EXPECT_EQ(strstr(buf, "SyslogRead -- first"), nullptr);
  } while (strstr(buf, "SyslogRead -- second") == nullptr);

  // Check that all logs are present when reading from /dev/kmsg.
  do {
    ssize_t size_read = ReadDevKmsgRecord(kmsg_fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0) << (size_read < 0 ? strerror(errno) : "unexpected EOF");
    buf[size_read] = '\0';
  } while (strstr(buf, "SyslogRead -- first") == nullptr);

  while (strstr(buf, "SyslogRead -- second") == nullptr) {
    ssize_t size_read = ReadDevKmsgRecord(kmsg_fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0) << (size_read < 0 ? strerror(errno) : "unexpected EOF");
    buf[size_read] = '\0';
  }

  // Check that all logs are present when reading using SYSLOG_ACTION_READ_ALL
  int size = klogctl(SYSLOG_ACTION_SIZE_BUFFER, nullptr, 0);
  std::string buf_all;
  buf_all.resize(size);
  int size_read = klogctl(SYSLOG_ACTION_READ_ALL, buf_all.data(), static_cast<int>(buf_all.size()));
  if (size_read <= 0) {
    fprintf(stderr, "Failed to read: %s\n", strerror(errno));
    FAIL();
  }
  EXPECT_TRUE(cpp23::contains(buf_all, "SyslogRead -- first"));
  EXPECT_TRUE(cpp23::contains(buf_all, "SyslogRead -- second"));

  close(kmsg_fd);
}

TEST_F(SyslogTest, ReadProcKmsg) {
  int kmsg_fd = open("/dev/kmsg", O_WRONLY);
  if (kmsg_fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg -> %s\n", strerror(errno));
    FAIL();
  }
  const char *first_message = "ReadProcKmsg -- log one\n";
  write(kmsg_fd, first_message, strlen(first_message));

  int proc_kmsg_fd = open("/proc/kmsg", O_RDONLY);
  if (proc_kmsg_fd < 0) {
    fprintf(stderr, "Failed to open /proc/kmsg -> %s\n", strerror(errno));
    FAIL();
  }

  // Read that first log we wrote.
  char buf[4096];
  do {
    ssize_t size_read = read(proc_kmsg_fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0);
    buf[size_read] = '\0';
  } while (strstr(buf, "ReadProcKmsg -- log one") == nullptr);

  // Write a second log.
  const char *second_message = "ReadProcKmsg -- log two\n";
  write(kmsg_fd, second_message, strlen(second_message));
  close(kmsg_fd);

  // Check that the first log we read isn't present anymore.
  do {
    ssize_t size_read = read(proc_kmsg_fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0);
    buf[size_read] = '\0';
    EXPECT_EQ(strstr(buf, "ReadProcKmsg -- log one"), nullptr);

  } while (strstr(buf, "ReadProcKmsg -- log two") == nullptr);

  close(proc_kmsg_fd);
}

TEST_F(SyslogTest, NonBlockingRead) {
  int fd = open("/dev/kmsg", O_RDONLY | O_NONBLOCK);
  char buf[4096];
  ssize_t size_read;
  do {
    size_read = ReadDevKmsgRecord(fd, buf, sizeof(buf));
  } while (size_read > 0);
  EXPECT_EQ(size_read, -1);
  EXPECT_EQ(errno, EAGAIN);
  close(fd);
}

TEST_F(SyslogTest, ProcKmsgPoll) {
  int kmsg_fd = open("/dev/kmsg", O_WRONLY);
  if (kmsg_fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg -> %s\n", strerror(errno));
    FAIL();
  }
  const char *first_message = "ProcKmsgPoll -- log one\n";
  write(kmsg_fd, first_message, strlen(first_message));

  int proc_kmsg_fd = open("/proc/kmsg", O_RDONLY);

  // Drain the logs.
  char buf[4096];
  do {
    std::fill_n(buf, sizeof(buf), 0);
    ssize_t size_read = read(proc_kmsg_fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0);
  } while (strstr(buf, "ProcKmsgPoll -- log one") == nullptr);

  struct pollfd fds[] = {{
      .fd = proc_kmsg_fd,
      .events = POLLIN,
      .revents = 42,
  }};

  // Drain any background logs. Since other processes might write to kmsg concurrently,
  // we loop until it appears empty.
  int flags = fcntl(proc_kmsg_fd, F_GETFL);
  fcntl(proc_kmsg_fd, F_SETFL, flags | O_NONBLOCK);
  bool empty = false;
  for (int i = 0; i < 1000; i++) {
    if (poll(fds, 1, 0) == 0 && klogctl(SYSLOG_ACTION_SIZE_UNREAD, nullptr, 0) == 0) {
      empty = true;
      break;
    }
    ssize_t drain_read = read(proc_kmsg_fd, buf, sizeof(buf) - 1);
    (void)drain_read;
  }
  fcntl(proc_kmsg_fd, F_SETFL, flags);
  EXPECT_TRUE(empty);

  // Write a log.
  const char *second_message = "ProcKmsgPoll -- log two\n";
  write(kmsg_fd, second_message, strlen(second_message));

  // Wait for the log to be ready to read.
  EXPECT_EQ(1, poll(fds, 1, -1));
  EXPECT_EQ(POLLIN, fds[0].revents);

  // Syslog isn't empty anymore.
  EXPECT_GT(klogctl(SYSLOG_ACTION_SIZE_UNREAD, nullptr, 0), 0);

  close(kmsg_fd);
  close(proc_kmsg_fd);
}

TEST_F(SyslogTest, ProcKmsgEpoll) {
  fbl::unique_fd kmsg_fd(open("/dev/kmsg", O_WRONLY));
  ASSERT_TRUE(kmsg_fd.is_valid()) << strerror(errno);
  fbl::unique_fd proc_kmsg_fd(open("/proc/kmsg", O_RDONLY | O_NONBLOCK));
  ASSERT_TRUE(proc_kmsg_fd.is_valid()) << strerror(errno);
  fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);

  struct epoll_event ev = {
      .events = EPOLLIN,
      .data = {.u64 = 77},
  };
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, proc_kmsg_fd.get(), &ev), SyscallSucceeds());

  // Drain any unread records left by earlier tests so `EPOLL_CTL_MOD` and `epoll_wait` below
  // arm `LogSubscription`'s `WaitQueue` and wake on the new write rather than `do_recheck`.
  char buf[4096];
  const auto drain_deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5);
  bool drained = false;
  while (std::chrono::steady_clock::now() < drain_deadline) {
    struct epoll_event drain_ev = {};
    int ready = HANDLE_EINTR(epoll_wait(epfd.get(), &drain_ev, 1, 0));
    ASSERT_THAT(ready, SyscallSucceeds());
    if (ready == 0) {
      drained = true;
      break;
    }
    while (std::chrono::steady_clock::now() < drain_deadline) {
      ssize_t n = HANDLE_EINTR(read(proc_kmsg_fd.get(), buf, sizeof(buf)));
      if (n < 0) {
        ASSERT_THAT(n, SyscallFailsWithErrno(EAGAIN));
        break;
      }
      ASSERT_GT(n, 0);
    }
  }
  ASSERT_TRUE(drained);

  // Exercise `EpollFileObject::modify` (`EpollStateLock => SyslogSubscriptionLock`).
  ev.events = EPOLLIN | EPOLLPRI;
  ev.data.u64 = 78;
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_MOD, proc_kmsg_fd.get(), &ev), SyscallSucceeds());

  const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5);
  const std::string token = MakeUniqueTag("ProcKmsgEpoll");
  ASSERT_NO_FATAL_FAILURE(WriteKmsg(kmsg_fd.get(), "<6>" + token + "\n"));

  bool saw_marker = false;
  while (!saw_marker && std::chrono::steady_clock::now() < deadline) {
    struct epoll_event out_ev = {};
    int ready = epoll_wait(epfd.get(), &out_ev, 1, RemainingTimeoutMs(deadline));
    if (ready < 0 && errno == EINTR) {
      continue;
    }
    ASSERT_THAT(ready, SyscallSucceedsWithValue(::testing::Gt(0)));
    EXPECT_EQ(out_ev.data.u64, 78u);
    EXPECT_NE(out_ev.events & EPOLLIN, 0u);
    while (!saw_marker && std::chrono::steady_clock::now() < deadline) {
      ssize_t n = HANDLE_EINTR(read(proc_kmsg_fd.get(), buf, sizeof(buf)));
      if (n < 0) {
        ASSERT_THAT(n, SyscallFailsWithErrno(EAGAIN));
        break;
      }
      ASSERT_GT(n, 0);
      if (cpp23::contains(std::string_view(buf, static_cast<size_t>(n)), token)) {
        saw_marker = true;
      }
    }
  }
  ASSERT_TRUE(saw_marker);

  // Exercise explicit `EPOLL_CTL_DEL` as well as closing `/proc/kmsg` while registered
  // (`FileEpollFilesLock => EpollStateLock`).
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_DEL, proc_kmsg_fd.get(), nullptr), SyscallSucceeds());
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, proc_kmsg_fd.get(), &ev), SyscallSucceeds());
  proc_kmsg_fd.reset();
  struct epoll_event after_close_ev = {};
  ASSERT_THAT(HANDLE_EINTR(epoll_wait(epfd.get(), &after_close_ev, 1, 0)),
              SyscallSucceedsWithValue(0));
}

TEST_F(SyslogTest, DevKmsgSeekSet) {
  int fd = open("/dev/kmsg", O_RDWR);
  if (fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg for writing: %s\n", strerror(errno));
    FAIL();
  }
  const char *message = "DevKmsgSeekSet: hello\n";
  write(fd, message, strlen(message));

  // Advance until we have read the log written above.
  char buf[4096];
  do {
    ssize_t size_read = ReadDevKmsgRecord(fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0) << (size_read < 0 ? strerror(errno) : "unexpected EOF");
    buf[size_read] = '\0';
  } while (strstr(buf, "DevKmsgSeekSet: hello") == nullptr);

  // Seek to the beginning of the log.
  lseek(fd, 0, SEEK_SET);

  // We see the previous log again. If we had not done SEEK_SET,0. This would hang until some
  // unseen log arrives.
  do {
    ssize_t size_read = ReadDevKmsgRecord(fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0) << (size_read < 0 ? strerror(errno) : "unexpected EOF");
    buf[size_read] = '\0';
  } while (strstr(buf, "DevKmsgSeekSet: hello") == nullptr);

  close(fd);
}

TEST_F(SyslogTest, DevKmsgSeekEnd) {
  int fd = open("/dev/kmsg", O_RDWR);
  if (fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg for writing: %s\n", strerror(errno));
    FAIL();
  }
  const char *hello_message = "DevKmsgSeekEnd: hello\n";
  write(fd, hello_message, strlen(hello_message));

  // Ensure the log has been written.
  char buf[4096];
  do {
    ssize_t size_read = ReadDevKmsgRecord(fd, buf, sizeof(buf) - 1);
    ASSERT_GT(size_read, 0) << (size_read < 0 ? strerror(errno) : "unexpected EOF");
    buf[size_read] = '\0';
  } while (strstr(buf, "DevKmsgSeekEnd: hello") == nullptr);
  close(fd);

  // Open a new file, and seek to the end of the log.
  fd = open("/dev/kmsg", O_RDWR | O_NONBLOCK);
  if (fd < 0) {
    fprintf(stderr, "Failed to open /dev/kmsg for writing: %s\n", strerror(errno));
    FAIL();
  }

  lseek(fd, 0, SEEK_END);

  const char *bye_message = "DevKmsgSeekEnd: bye\n";
  write(fd, bye_message, strlen(bye_message));

  // We should see the second log but never the first one.
  // Do not swallow EPIPE here: because we sought to SEEK_END right before
  // writing `bye_message`, EPIPE would indicate records after SEEK_END (and
  // potentially `bye_message` itself) were overwritten.
  buf[0] = '\0';
  do {
    ssize_t size_read = read(fd, buf, sizeof(buf) - 1);
    if (size_read < 0 && (errno == EAGAIN || errno == EINTR)) {
      if (errno == EAGAIN) {
        usleep(1000);
      }
      continue;
    }
    ASSERT_GT(size_read, 0) << (size_read < 0 ? strerror(errno) : "unexpected EOF");
    buf[size_read] = '\0';
    EXPECT_EQ(strstr(buf, "DevKmsgSeekEnd: hello"), nullptr);
  } while (strstr(buf, "DevKmsgSeekEnd: bye") == nullptr);

  close(fd);
}

TEST_F(SyslogTest, DevKmsgSeekErrorsAndWriteOnly) {
  fbl::unique_fd rdwr_fd(open("/dev/kmsg", O_RDWR | O_NONBLOCK));
  ASSERT_TRUE(rdwr_fd.is_valid()) << strerror(errno);

  ASSERT_THAT(lseek(rdwr_fd.get(), 1, SEEK_SET), SyscallFailsWithErrno(ESPIPE));
  ASSERT_THAT(lseek(rdwr_fd.get(), 1, SEEK_END), SyscallFailsWithErrno(ESPIPE));
  ASSERT_THAT(lseek(rdwr_fd.get(), 1, SEEK_DATA), SyscallFailsWithErrno(ESPIPE));
  ASSERT_THAT(lseek(rdwr_fd.get(), 0, SEEK_HOLE), SyscallFailsWithErrno(EINVAL));

  fbl::unique_fd wronly_fd(open("/dev/kmsg", O_WRONLY));
  ASSERT_TRUE(wronly_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(lseek(wronly_fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
  ASSERT_THAT(lseek(wronly_fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(0));
  ASSERT_THAT(lseek(wronly_fd.get(), 0, SEEK_DATA), SyscallSucceedsWithValue(0));
  ASSERT_THAT(lseek(wronly_fd.get(), 1, SEEK_SET), SyscallFailsWithErrno(ESPIPE));
  ASSERT_THAT(lseek(wronly_fd.get(), 1, SEEK_END), SyscallFailsWithErrno(ESPIPE));
  ASSERT_THAT(lseek(wronly_fd.get(), 1, SEEK_DATA), SyscallFailsWithErrno(ESPIPE));
  ASSERT_THAT(lseek(wronly_fd.get(), 0, SEEK_HOLE), SyscallFailsWithErrno(EINVAL));
}

TEST_F(SyslogTest, DevKmsgEpollAcrossSeek) {
  fbl::unique_fd fd(open("/dev/kmsg", O_RDWR | O_NONBLOCK));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);

  // Seek to the end and drain until epoll reports no ready events so epoll holds an armed waiter
  // on `fd` before the tested `lseek()` calls run.
  ASSERT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(0));
  struct epoll_event ev = {
      .events = EPOLLIN,
      .data = {.u64 = 123},
  };
  ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, fd.get(), &ev), SyscallSucceeds());

  auto drain_until_epoll_armed = [&](std::chrono::steady_clock::time_point deadline) {
    bool armed = false;
    while (std::chrono::steady_clock::now() < deadline) {
      struct epoll_event out_ev = {};
      int ready = HANDLE_EINTR(epoll_wait(epfd.get(), &out_ev, 1, 0));
      ASSERT_THAT(ready, SyscallSucceedsWithValue(::testing::Ge(0)));
      if (ready == 0) {
        armed = true;
        break;
      }
      ASSERT_NO_FATAL_FAILURE(
          DrainDevKmsgNonBlocking(fd.get(), deadline, [](std::string_view) { return true; }));
    }
    ASSERT_TRUE(armed);
  };

  auto wait_epoll_for_marker = [&](std::string_view needle,
                                   std::chrono::steady_clock::time_point deadline) {
    bool saw_marker = false;
    while (!saw_marker && std::chrono::steady_clock::now() < deadline) {
      struct epoll_event out_ev = {};
      int ready = epoll_wait(epfd.get(), &out_ev, 1, RemainingTimeoutMs(deadline));
      if (ready < 0 && errno == EINTR) {
        continue;
      }
      ASSERT_THAT(ready, SyscallSucceedsWithValue(::testing::Gt(0)));
      EXPECT_EQ(out_ev.data.u64, 123u);
      EXPECT_NE(out_ev.events & EPOLLIN, 0u);
      EXPECT_EQ(out_ev.events & EPOLLHUP, 0u);
      ASSERT_NO_FATAL_FAILURE(
          DrainDevKmsgNonBlocking(fd.get(), deadline, [&](std::string_view record) {
            if (cpp23::contains(record, needle)) {
              saw_marker = true;
              return false;
            }
            return true;
          }));
    }
    ASSERT_TRUE(saw_marker);
  };

  // (1) Epoll remains armed across `lseek(SEEK_END, 0)`.
  ASSERT_NO_FATAL_FAILURE(
      drain_until_epoll_armed(std::chrono::steady_clock::now() + kLogWaitTimeout));
  ASSERT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(0));
  const auto end_deadline = std::chrono::steady_clock::now() + kLogWaitTimeout;
  const std::string after_end = MakeUniqueTag("DevKmsgEpollEnd");
  ASSERT_NO_FATAL_FAILURE(WriteKmsg(fd.get(), "<6>" + after_end + "\n"));
  ASSERT_NO_FATAL_FAILURE(wait_epoll_for_marker(after_end, end_deadline));

  auto verify_rewind_and_epoll = [&](int whence, std::string_view replay_marker,
                                     std::string_view new_marker) {
    ASSERT_NO_FATAL_FAILURE(
        drain_until_epoll_armed(std::chrono::steady_clock::now() + kLogWaitTimeout));
    ASSERT_THAT(lseek(fd.get(), 0, whence), SyscallSucceedsWithValue(0));
    const auto deadline = std::chrono::steady_clock::now() + kLogWaitTimeout;
    struct pollfd pfd = {.fd = fd.get(), .events = POLLIN, .revents = 0};
    ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(1));
    EXPECT_NE(pfd.revents & POLLIN, 0);
    EXPECT_EQ(pfd.revents & POLLHUP, 0);
    bool saw_replayed = false;
    ASSERT_NO_FATAL_FAILURE(
        DrainDevKmsgNonBlocking(fd.get(), deadline, [&](std::string_view record) {
          if (cpp23::contains(record, replay_marker)) {
            saw_replayed = true;
            return false;
          }
          return true;
        }));
    ASSERT_TRUE(saw_replayed);
    ASSERT_NO_FATAL_FAILURE(drain_until_epoll_armed(deadline));
    ASSERT_NO_FATAL_FAILURE(WriteKmsg(fd.get(), "<6>" + std::string(new_marker) + "\n"));
    ASSERT_NO_FATAL_FAILURE(wait_epoll_for_marker(new_marker, deadline));
  };

  // (2) Rewinding with `lseek(SEEK_SET, 0)` makes buffered records immediately readable via
  // `poll()`, and epoll remains armed for subsequent writes.
  const std::string after_set = MakeUniqueTag("DevKmsgEpollSet");
  ASSERT_NO_FATAL_FAILURE(verify_rewind_and_epoll(SEEK_SET, after_end, after_set));

  // (3) Rewinding with `lseek(SEEK_DATA, 0)` replays buffered records immediately and keeps epoll
  // armed.
  const std::string after_data = MakeUniqueTag("DevKmsgEpollData");
  ASSERT_NO_FATAL_FAILURE(verify_rewind_and_epoll(SEEK_DATA, after_set, after_data));
}

TEST_F(SyslogTest, DevKmsgNonBlockingSnapshotAndPoll) {
  const std::string tag = MakeUniqueTag("DevKmsgSnapshotPoll");
  const std::string snap_token = tag + ": snap";
  {
    fbl::unique_fd wr_fd(open("/dev/kmsg", O_WRONLY));
    ASSERT_TRUE(wr_fd.is_valid()) << strerror(errno);
    ASSERT_NO_FATAL_FAILURE(WriteKmsg(wr_fd.get(), "<5>" + snap_token + "\n"));
  }

  ASSERT_NO_FATAL_FAILURE(WaitForSyslogReadAll(
      std::chrono::steady_clock::now() + kLogWaitTimeout,
      [&](std::string_view snapshot) { return cpp23::contains(snapshot, snap_token); }));

  fbl::unique_fd fd(open("/dev/kmsg", O_RDONLY | O_NONBLOCK));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct pollfd pfd = {
      .fd = fd.get(),
      .events = POLLIN,
      .revents = 0,
  };
  // Opening with O_NONBLOCK makes existing snapshot records immediately readable without waiting
  // for a background wakeup.
  ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(1));
  EXPECT_NE(pfd.revents & POLLIN, 0);
  EXPECT_EQ(pfd.revents & POLLHUP, 0);

  int marker_count = 0;
  const auto drain_deadline = std::chrono::steady_clock::now() + kLogWaitTimeout;
  ASSERT_NO_FATAL_FAILURE(
      DrainDevKmsgNonBlocking(fd.get(), drain_deadline, [&](std::string_view record) {
        if (cpp23::contains(record, snap_token)) {
          marker_count++;
        }
        return true;
      }));
  EXPECT_EQ(marker_count, 1);

  // Once the snapshot backlog and any concurrent live logs are drained, `poll(..., 0)` reports 0.
  char read_buf[8192];
  bool drained_poll_zero = false;
  const auto poll_deadline = std::chrono::steady_clock::now() + kLogWaitTimeout;
  while (std::chrono::steady_clock::now() < poll_deadline) {
    pfd.revents = 0;
    int pr = HANDLE_EINTR(poll(&pfd, 1, 0));
    ASSERT_THAT(pr, SyscallSucceedsWithValue(::testing::Ge(0)));
    if (pr > 0) {
      ASSERT_EQ(pr, 1);
      EXPECT_NE(pfd.revents & POLLIN, 0);
      EXPECT_EQ(pfd.revents & POLLHUP, 0);
    }
    ssize_t r = HANDLE_EINTR(read(fd.get(), read_buf, sizeof(read_buf)));
    if (r < 0) {
      const int read_errno = errno;
      if (read_errno == EPIPE) {
        continue;
      }
      ASSERT_EQ(pr, 0) << "poll() reported POLLIN but read() failed: " << strerror(read_errno);
      ASSERT_EQ(read_errno, EAGAIN) << strerror(read_errno);
      drained_poll_zero = true;
      break;
    }
    ASSERT_GT(r, 0);
    EXPECT_FALSE(cpp23::contains(std::string_view(read_buf, static_cast<size_t>(r)), snap_token));
    if (pr == 0) {
      // Concurrent background logs can arrive between poll() == 0 and read(); keep draining.
      usleep(1000);
    }
  }
  ASSERT_TRUE(drained_poll_zero);

  // Verify live Subscribe arrivals after snapshot exhaustion wake poll() on the same fd.
  const std::string live_token = tag + ": live";
  {
    fbl::unique_fd wr_fd(open("/dev/kmsg", O_WRONLY));
    ASSERT_TRUE(wr_fd.is_valid()) << strerror(errno);
    ASSERT_NO_FATAL_FAILURE(WriteKmsg(wr_fd.get(), "<5>" + live_token + "\n"));
  }

  bool saw_live = false;
  const auto live_deadline = std::chrono::steady_clock::now() + kLogWaitTimeout;
  while (!saw_live && std::chrono::steady_clock::now() < live_deadline) {
    pfd.revents = 0;
    int pr = poll(&pfd, 1, RemainingTimeoutMs(live_deadline));
    if (pr < 0 && errno == EINTR) {
      continue;
    }
    ASSERT_THAT(pr, SyscallSucceedsWithValue(1));
    EXPECT_NE(pfd.revents & POLLIN, 0);
    EXPECT_EQ(pfd.revents & POLLHUP, 0);
    ASSERT_NO_FATAL_FAILURE(
        DrainDevKmsgNonBlocking(fd.get(), live_deadline, [&](std::string_view record) {
          if (cpp23::contains(record, live_token)) {
            saw_live = true;
            return false;
          }
          return true;
        }));
  }
  EXPECT_TRUE(saw_live);
}

TEST_F(SyslogTest, DevKmsgRecordFormatAndEscaping) {
  fbl::unique_fd fd(open("/dev/kmsg", O_RDWR | O_NONBLOCK));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  ASSERT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(0));

  const auto deadline = std::chrono::steady_clock::now() + kLogWaitTimeout;
  const std::string tag = MakeUniqueTag("DevKmsgFormat");

  const std::string anchor = "<6>" + tag + ": anchor\n";
  const std::string err_msg = "<3>" + tag + ": err\n";
  const std::string notice_msg = "<5>" + tag + ": notice;a=1\n";
  // Valid UTF-8 containing control (\n, \x1f), backslash, printable boundaries (' ', '~'), DEL
  // (\x7f), and multi-byte non-ASCII (\xc2\x80).
  const std::string esc_msg = "<4>" + tag + ": line1\n SUBSYSTEM=spoof\\x41\x1f ~\x7f\xc2\x80\n";
  const std::string end_msg = "<6>" + tag + ": done\n";

  const std::string_view messages[] = {anchor, err_msg, notice_msg, esc_msg, end_msg};
  for (std::string_view msg : messages) {
    ASSERT_NO_FATAL_FAILURE(WriteKmsg(fd.get(), msg));
  }

  ParsedKmsgRecord rec;
  ASSERT_NO_FATAL_FAILURE(WaitForParsedKmsgRecord(fd.get(), tag + ": anchor", deadline, &rec));
  EXPECT_EQ(rec.prefix & 7u, 6u);
  EXPECT_EQ(rec.body(), tag + ": anchor\n");
  uint64_t prev_seq = rec.seq;

  struct ExpectedRecord {
    unsigned int level;
    std::string needle;
    std::string expected_body;
    bool seen = false;
  };
  ExpectedRecord expected[] = {
      {.level = 3, .needle = tag + ": err", .expected_body = tag + ": err\n"},
      {.level = 5, .needle = tag + ": notice;a=1", .expected_body = tag + ": notice;a=1\n"},
      {
          .level = 4,
          .needle = tag + ": line1",
          .expected_body = tag + ": line1\\x0a SUBSYSTEM=spoof\\x5cx41\\x1f ~\\x7f\\xc2\\x80\n",
      },
      {.level = 6, .needle = tag + ": done", .expected_body = tag + ": done\n"},
  };
  auto all_seen = [&] {
    return std::ranges::all_of(expected, [](const ExpectedRecord &entry) { return entry.seen; });
  };
  while (!all_seen() && std::chrono::steady_clock::now() < deadline) {
    bool saw_overrun = false;
    ASSERT_NO_FATAL_FAILURE(ReadParsedKmsgRecord(fd.get(), deadline, &rec, &saw_overrun));
    if (saw_overrun) {
      EXPECT_GT(rec.seq, prev_seq);
    } else {
      EXPECT_EQ(rec.seq, prev_seq + 1);
    }
    prev_seq = rec.seq;

    for (auto &entry : expected) {
      if (!entry.seen && cpp23::contains(rec.body(), entry.needle)) {
        EXPECT_EQ(rec.prefix & 7u, entry.level);
        EXPECT_EQ(rec.body(), entry.expected_body);
        entry.seen = true;
        break;
      }
    }
  }
  for (const auto &entry : expected) {
    EXPECT_TRUE(entry.seen) << "Missing record: " << entry.needle;
  }
}

TEST_F(SyslogTest, DevKmsgShortBufferReturnsEinval) {
  fbl::unique_fd fd(open("/dev/kmsg", O_RDWR | O_NONBLOCK));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  ASSERT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(0));

  const auto deadline = std::chrono::steady_clock::now() + kLogWaitTimeout;
  const std::string tag = MakeUniqueTag("DevKmsgEinval");

  const std::string anchor_token = tag + ": anchor";
  ASSERT_NO_FATAL_FAILURE(WriteKmsg(fd.get(), "<6>" + anchor_token + "\n"));
  ParsedKmsgRecord rec;
  ASSERT_NO_FATAL_FAILURE(WaitForParsedKmsgRecord(fd.get(), anchor_token, deadline, &rec));
  const uint64_t anchor_seq = rec.seq;

  ASSERT_NO_FATAL_FAILURE(WriteKmsg(fd.get(), "<6>" + tag + ": short\n"));
  char probe_byte = 0;
  ASSERT_THAT(ReadKmsgWithDeadline(fd.get(), &probe_byte, sizeof(probe_byte), deadline),
              SyscallFailsWithErrno(EINVAL));

  // On Linux, a short-buffer EINVAL consumes the record and advances the sequence cursor without
  // stalling subsequent reads with an adequately sized buffer.
  const std::string after_token = tag + ": after_einval";
  ASSERT_NO_FATAL_FAILURE(WriteKmsg(fd.get(), "<6>" + after_token + "\n"));
  ASSERT_NO_FATAL_FAILURE(WaitForParsedKmsgRecord(fd.get(), after_token, deadline, &rec));
  EXPECT_GE(rec.seq, anchor_seq + 2);
}

class SyslogAccessTest : public ::testing::TestWithParam<std::tuple<bool, bool, bool, bool, bool>> {
 protected:
  void SetUp() override {
    if (getuid() != 0) {
      skipped_ = true;
      GTEST_SKIP() << "Can only be run as root";
    }

    dev_kmsg_ = fbl::unique_fd(open("/dev/kmsg", O_WRONLY));
    ASSERT_TRUE(dev_kmsg_.is_valid());

    std::tie(is_root_, has_cap_sys_admin_, has_cap_syslog_, has_dac_override_, dmesg_restrict_) =
        GetParam();

    EXPECT_THAT(prctl(PR_SET_SECUREBITS, SECBIT_KEEP_CAPS), SyscallSucceeds());
    auto sysctl = test_helper::ScopedSysctl::Create("/proc/sys/kernel/dmesg_restrict",
                                                    dmesg_restrict_ ? "1" : "0");
    ASSERT_THAT(sysctl, SyscallResultIsOk());
    dmesg_restrict_sysctl_ = std::move(sysctl.value());
    if (!is_root_) {
      EXPECT_THAT(seteuid(1), SyscallSucceeds());
    }
    if (has_cap_syslog_) {
      test_helper::SetCapabilityEffective(CAP_SYSLOG);
    } else {
      test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
    }
    if (has_cap_sys_admin_) {
      test_helper::SetCapabilityEffective(CAP_SYS_ADMIN);
    } else {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    }
    if (has_dac_override_) {
      test_helper::SetCapabilityEffective(CAP_DAC_READ_SEARCH);
      test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    } else {
      test_helper::UnsetCapabilityEffective(CAP_DAC_READ_SEARCH);
      test_helper::UnsetCapabilityEffective(CAP_DAC_OVERRIDE);
    }
  }

  void TearDown() override {
    if (skipped_) {
      return;
    }

    EXPECT_THAT(seteuid(0), SyscallSucceeds());
    test_helper::SetCapabilityEffective(CAP_SYSLOG);
    test_helper::SetCapabilityEffective(CAP_SYS_ADMIN);
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    test_helper::SetCapabilityEffective(CAP_DAC_READ_SEARCH);
    dmesg_restrict_sysctl_.Restore();
    EXPECT_THAT(prctl(PR_SET_SECUREBITS, 0), SyscallSucceeds());
  }

  bool is_root_;
  bool has_cap_sys_admin_;
  bool has_cap_syslog_;
  bool has_dac_override_;
  bool dmesg_restrict_;
  fbl::unique_fd dev_kmsg_;

 private:
  bool skipped_ = false;
  test_helper::ScopedSysctl dmesg_restrict_sysctl_;
};

TEST_P(SyslogAccessTest, ProcKmsgRead) {
  struct stat sb = {};
  EXPECT_GE(stat("/proc/kmsg", &sb), 0);
  EXPECT_EQ(sb.st_mode & 0777, 0400u);

  fbl::unique_fd fd = fbl::unique_fd(open("/proc/kmsg", O_RDONLY | O_NONBLOCK));
  bool expect_readable = has_cap_syslog_ && (is_root_ || has_dac_override_);
  if (expect_readable) {
    ASSERT_TRUE(fd);

    // We can drop CAP_SYSLOG without affecting the access check.
    test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
    char buf;
    EXPECT_THAT(read(fd.get(), &buf, 1), AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EAGAIN)));
  } else {
    EXPECT_FALSE(fd);
  }
}

TEST_P(SyslogAccessTest, ProcKmsgWrite) {
  fbl::unique_fd fd = fbl::unique_fd(open("/proc/kmsg", O_WRONLY));
  bool expect_writable = has_cap_syslog_ & has_dac_override_;
  if (expect_writable) {
    ASSERT_TRUE(fd);
    char buf = 'A';
    // /proc/kmsg is not actually writable.
    EXPECT_THAT(write(fd.get(), &buf, 1), SyscallFailsWithErrno(EIO));
  } else {
    EXPECT_FALSE(fd);
  }
}

TEST_P(SyslogAccessTest, ProcKmsgTrunc) {
  fbl::unique_fd fd = fbl::unique_fd(open("/proc/kmsg", O_WRONLY | O_TRUNC));
  bool expect_writable = has_cap_syslog_ & has_dac_override_;
  EXPECT_EQ(expect_writable, fd.is_valid()) << strerror(errno);
}

TEST_P(SyslogAccessTest, ProcKmsgReadWrite) {
  fbl::unique_fd fd = fbl::unique_fd(open("/proc/kmsg", O_RDWR));
  bool expect_writable = has_cap_syslog_ & has_dac_override_;
  EXPECT_EQ(expect_writable, fd.is_valid()) << strerror(errno);
}

TEST_P(SyslogAccessTest, DevKmsgRead) {
  struct stat sb;
  ASSERT_THAT(stat("/dev/kmsg", &sb), SyscallSucceeds());
  EXPECT_EQ(sb.st_uid, 0u);
  bool permissions_ok =
      (is_root_ && (sb.st_mode & 0400)) || (!is_root_ && (sb.st_mode & 0004)) || has_dac_override_;

  fbl::unique_fd fd = fbl::unique_fd(open("/dev/kmsg", O_RDONLY | O_NONBLOCK));

  bool expect_readable = permissions_ok && (has_cap_syslog_ || !dmesg_restrict_);
  if (expect_readable) {
    ASSERT_TRUE(fd);

    test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
    char buf[4096];
    EXPECT_THAT(read(fd.get(), &buf, 4096), AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EAGAIN),
                                                  SyscallFailsWithErrno(EPIPE)));
  } else {
    EXPECT_FALSE(fd);
  }
}

TEST_P(SyslogAccessTest, DevKmsgWrite) {
  struct stat sb;
  ASSERT_THAT(stat("/dev/kmsg", &sb), SyscallSucceeds());
  EXPECT_EQ(sb.st_uid, 0u);
  bool permissions_ok =
      (is_root_ && (sb.st_mode & 0200)) || (!is_root_ && (sb.st_mode & 0002)) || has_dac_override_;

  fbl::unique_fd fd = fbl::unique_fd(open("/dev/kmsg", O_WRONLY));

  bool expect_writable = permissions_ok;
  if (expect_writable) {
    ASSERT_TRUE(fd);

    const char message[] = "hello, world\n";
    EXPECT_THAT(write(fd.get(), &message, strlen(message)), SyscallSucceeds());
  } else {
    EXPECT_FALSE(fd);
  }
}

TEST_P(SyslogAccessTest, DevKmsgTrunc) {
  struct stat sb;
  ASSERT_THAT(stat("/dev/kmsg", &sb), SyscallSucceeds());
  EXPECT_EQ(sb.st_uid, 0u);
  bool permissions_ok =
      (is_root_ && (sb.st_mode & 0200)) || (!is_root_ && (sb.st_mode & 0002)) || has_dac_override_;

  fbl::unique_fd fd = fbl::unique_fd(open("/dev/kmsg", O_WRONLY | O_TRUNC));

  bool expect_writable = permissions_ok;
  if (expect_writable) {
    EXPECT_TRUE(fd);
  } else {
    EXPECT_FALSE(fd);
  }
}

TEST_P(SyslogAccessTest, SyslogActionClose) {
  EXPECT_THAT(klogctl(SYSLOG_ACTION_CLOSE, 0, 0),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionOpen) {
  EXPECT_THAT(klogctl(SYSLOG_ACTION_OPEN, 0, 0),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionRead) {
  test_helper::ForkHelper fork_helper;
  fork_helper.ExpectSignal(SIGKILL);

  // In some cases, our messages get removed from the buffer before we can read them. We fork to
  // ensure we get a steady supply of log messages we can read, with at most a 100ms wait.
  pid_t writing_child = fork_helper.RunInForkedProcess([this] {
    do {
      char write_buf[] = "hello, world!\n";
      EXPECT_THAT(write(dev_kmsg_.get(), write_buf, strlen(write_buf)), SyscallSucceeds());
    } while (usleep(100000) == 0);
  });
  char read_buf[4096];
  EXPECT_THAT(klogctl(SYSLOG_ACTION_READ, read_buf, sizeof(read_buf)),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
  EXPECT_THAT(kill(writing_child, SIGKILL), SyscallSucceeds());
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST_P(SyslogAccessTest, SyslogActionReadAll) {
  bool expect_allowed = has_cap_syslog_ || !dmesg_restrict_;
  char read_buf[4096];
  EXPECT_THAT(klogctl(SYSLOG_ACTION_READ_ALL, read_buf, sizeof(read_buf)),
              SyscallSucceedsOrFailsWithErrno(expect_allowed, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionReadClear) {
  char read_buf[4096];
  EXPECT_THAT(klogctl(SYSLOG_ACTION_READ_CLEAR, read_buf, sizeof(read_buf)),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionClear) {
  EXPECT_THAT(klogctl(SYSLOG_ACTION_CLEAR, 0, 0),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionConsoleOff) {
  EXPECT_THAT(klogctl(SYSLOG_ACTION_CONSOLE_OFF, 0, 0),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionConsoleOn) {
  EXPECT_THAT(klogctl(SYSLOG_ACTION_CONSOLE_ON, 0, 0),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionConsoleLevel) {
  EXPECT_THAT(klogctl(SYSLOG_ACTION_CONSOLE_LEVEL, 0, 7),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionSizeUnread) {
  EXPECT_THAT(klogctl(SYSLOG_ACTION_SIZE_UNREAD, 0, 0),
              SyscallSucceedsOrFailsWithErrno(has_cap_syslog_, EPERM));
}

TEST_P(SyslogAccessTest, SyslogActionSizeBuffer) {
  bool expect_allowed = has_cap_syslog_ || !dmesg_restrict_;
  EXPECT_THAT(klogctl(SYSLOG_ACTION_SIZE_BUFFER, 0, 0),
              SyscallSucceedsOrFailsWithErrno(expect_allowed, EPERM));
}

INSTANTIATE_TEST_SUITE_P(SyslogAccessTestAll, SyslogAccessTest,
                         ::testing::Combine(::testing::Bool(), ::testing::Bool(), ::testing::Bool(),
                                            ::testing::Bool(), ::testing::Bool()),
                         ([](const testing::TestParamInfo<SyslogAccessTest::ParamType> &info) {
                           auto [is_root, has_cap_sys_admin, has_cap_syslog, has_dac_override,
                                 dmesg_restrict] = info.param;
                           return std::string(is_root ? "Root" : "User") + "_" +
                                  (has_cap_sys_admin ? "SysAdmin" : "NoSysAdmin") + "_" +
                                  (has_cap_syslog ? "Syslog" : "NoSyslog") + "_" +
                                  (has_dac_override ? "DacOverride_" : "") +
                                  (dmesg_restrict ? "Restrict" : "NoRestrict");
                         }));

}  // namespace
