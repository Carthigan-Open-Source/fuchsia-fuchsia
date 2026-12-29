// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdlib.h>
#include <unistd.h>

// Helper invoked as a set-user-ID executable by `SuidTestBase.SuidExecPidFdGetFdRace`.
// Opens `argv[1]` read-only at descriptor `argv[2]`, writes 'R' to stdout once open,
// and waits for EOF or a byte on stdin before exiting.
int main(int argc, char** argv) {
  if (argc != 3) {
    return 2;
  }
  char* end = nullptr;
  errno = 0;
  int64_t parsed_fd = strtol(argv[2], &end, 10);
  if (errno != 0 || end == argv[2] || *end != '\0' || parsed_fd <= STDERR_FILENO ||
      parsed_fd > INT_MAX) {
    return 2;
  }
  int target_fd = static_cast<int>(parsed_fd);
  int fd = open(argv[1], O_RDONLY);
  if (fd < 0) {
    return 3;
  }
  if (fd != target_fd) {
    if (dup2(fd, target_fd) < 0) {
      close(fd);
      return 4;
    }
    close(fd);
  }
  char ready = 'R';
  ssize_t written;
  do {
    written = write(STDOUT_FILENO, &ready, 1);
  } while (written < 0 && errno == EINTR);
  if (written != 1) {
    return 5;
  }
  char unused = 0;
  ssize_t nread;
  do {
    nread = read(STDIN_FILENO, &unused, 1);
  } while (nread < 0 && errno == EINTR);
  return 0;
}
