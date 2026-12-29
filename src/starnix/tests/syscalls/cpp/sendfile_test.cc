// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stdlib.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <unistd.h>

#include <string>
#include <string_view>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

TEST(SendFileTest, FailsWithPipeInput) {
  int fds[2];
  ASSERT_EQ(pipe(fds), 0);
  ASSERT_EQ(write(fds[1], "foo", 3), 3);
  char* tmp = getenv("TEST_TMPDIR");
  std::string path = tmp == nullptr ? "/tmp/sendfile_test" : std::string(tmp) + "/sendfile_test";
  int fd = open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0777);
  ASSERT_EQ(sendfile(fd, fds[0], nullptr, 3), -1);
  ASSERT_EQ(errno, EINVAL);
  close(fd);
  close(fds[0]);
  close(fds[1]);
}

TEST(SendFileTest, FailsWithSocketInput) {
  test_helper::ScopedSocketPair fds;
  ASSERT_TRUE(fds);
  ASSERT_EQ(write(fds[1].get(), "foo", 3), 3);
  char* tmp = getenv("TEST_TMPDIR");
  std::string path = tmp == nullptr ? "/tmp/sendfile_test" : std::string(tmp) + "/sendfile_test";
  int fd = open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0777);
  ASSERT_EQ(sendfile(fd, fds[0].get(), nullptr, 3), -1);
  ASSERT_EQ(errno, EINVAL);
  close(fd);
}

TEST(SendFileTest, SendToInetDgramSocket) {
  constexpr std::string_view kPayload = "hello udp sendfile";
  test_helper::ScopedTempFD src;
  ASSERT_TRUE(src);
  ASSERT_THAT(HANDLE_EINTR(write(src.fd(), kPayload.data(), kPayload.size())),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
  ASSERT_THAT(lseek(src.fd(), 0, SEEK_SET), SyscallSucceedsWithValue(0));

  fbl::unique_fd receiver(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_TRUE(receiver.is_valid()) << strerror(errno);
  sockaddr_in addr = {};
  addr.sin_family = AF_INET;
  addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  addr.sin_port = 0;
  ASSERT_THAT(bind(receiver.get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)),
              SyscallSucceeds());
  socklen_t addr_len = sizeof(addr);
  ASSERT_THAT(getsockname(receiver.get(), reinterpret_cast<sockaddr*>(&addr), &addr_len),
              SyscallSucceeds());

  fbl::unique_fd sender(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_TRUE(sender.is_valid()) << strerror(errno);
  ASSERT_THAT(connect(sender.get(), reinterpret_cast<sockaddr*>(&addr), addr_len),
              SyscallSucceeds());

  ASSERT_THAT(HANDLE_EINTR(sendfile(sender.get(), src.fd(), nullptr, kPayload.size())),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));

  char buf[64] = {};
  ASSERT_THAT(HANDLE_EINTR(recv(receiver.get(), buf, sizeof(buf), 0)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
  EXPECT_EQ(std::string_view(buf, kPayload.size()), kPayload);
}

}  // namespace
