// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <sys/wait.h>
#include <unistd.h>
#include <zircon/assert.h>

#include <cerrno>
#include <cstdio>
#include <cstring>
#include <string_view>
#include <utility>
#include <vector>

#include "piped-command.h"

namespace zxdump {
namespace {

void WriteStderr(std::string_view msg) {
  while (!msg.empty()) {
    ssize_t n = write(STDERR_FILENO, msg.data(), msg.size());
    if (n <= 0) {
      if (n < 0 && errno == EINTR) {
        continue;
      }
      break;
    }
    msg.remove_prefix(static_cast<size_t>(n));
  }
}

}  // namespace

PipedCommand::PipedCommand(PipedCommand&& other) noexcept
    : redirect_(std::move(other.redirect_)), pid_(std::exchange(other.pid_, -1)) {}

PipedCommand& PipedCommand::operator=(PipedCommand&& other) noexcept {
  if (this != &other) {
    {
      // Reap any currently started child process before replacing state.
      PipedCommand old = std::move(*this);
    }
    redirect_ = std::move(other.redirect_);
    pid_ = std::exchange(other.pid_, -1);
  }
  return *this;
}

fit::result<std::string> PipedCommand::StartArgv(std::span<const char*> argv) {
  ZX_DEBUG_ASSERT(pid_ == -1);

  pid_ = fork();
  if (pid_ < 0) {
    return fit::error{strerror(errno)};
  }
  if (pid_ > 0) {
    redirect_.clear();
    return fit::ok();
  }

  // Relocate any source fd that collides with a target fd number so the dup2
  // loop below cannot overwrite an unread source descriptor (e.g., swapping
  // fds or chained redirections).
  if (!redirect_.empty()) {
    const int min_temp_fd = redirect_.rbegin()->first + 1;
    for (auto& [number, fd] : redirect_) {
      if (fd.get() != number && redirect_.contains(fd.get())) {
        int moved = fcntl(fd.get(), F_DUPFD_CLOEXEC, min_temp_fd);
        if (moved < 0) {
          WriteStderr("fcntl(F_DUPFD_CLOEXEC) failed\n");
          _exit(127);
        }
        fd.reset(moved);
      }
    }
  }

  for (auto& [number, fd] : redirect_) {
    if (fd.get() != number) {
      if (dup2(fd.get(), number) < 0) {
        WriteStderr("dup2 failed\n");
        _exit(127);
      }
      fd.reset();
    } else {
      // Keep the descriptor open and clear FD_CLOEXEC so execvp inherits it.
      int flags = fcntl(number, F_GETFD);
      if (flags != -1) {
        fcntl(number, F_SETFD,
              static_cast<int>(static_cast<unsigned>(flags) & ~static_cast<unsigned>(FD_CLOEXEC)));
      }
      fd.release();
    }
  }
  execvp(argv[0], const_cast<char* const*>(argv.data()));
  fprintf(stderr, "%s: %s\n", argv[0], strerror(errno));
  _exit(127);
}

PipedCommand::~PipedCommand() {
  if (pid_ != -1) {
    while (waitpid(pid_, nullptr, 0) < 0 && errno == EINTR) {
    }
  }
}

}  // namespace zxdump
