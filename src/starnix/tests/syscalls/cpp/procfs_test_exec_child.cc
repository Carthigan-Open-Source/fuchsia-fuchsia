// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <pthread.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace {

bool WriteExact(int fd, const void* buf, size_t len) {
  const char* p = static_cast<const char*>(buf);
  size_t written = 0;
  while (written < len) {
    ssize_t n = write(fd, p + written, len - written);
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
      return false;
    }
    written += static_cast<size_t>(n);
  }
  return true;
}

bool ReadExact(int fd, void* buf, size_t len) {
  char* p = static_cast<char*>(buf);
  size_t total = 0;
  while (total < len) {
    ssize_t n = read(fd, p + total, len - total);
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
      return false;
    }
    if (n == 0) {
      return false;
    }
    total += static_cast<size_t>(n);
  }
  return true;
}

void* WorkerMain(void*) {
  pid_t tid = static_cast<pid_t>(syscall(SYS_gettid));
  if (!WriteExact(STDOUT_FILENO, &tid, sizeof(tid))) {
    _exit(1);
  }
  char trigger = 0;
  if (!ReadExact(STDIN_FILENO, &trigger, 1)) {
    _exit(2);
  }
  return nullptr;
}

}  // namespace

int main(int argc, char* argv[]) {
  // Signal to the test that the program has started.
  char buf[] = "poke";
  if (!WriteExact(STDOUT_FILENO, buf, sizeof buf)) {
    return 1;
  }

  if (argc == 3 && strcmp(argv[1], "--reexec") == 0) {
    // Wait for a 1-byte trigger on stdin, then re-exec with the requested post-exec env.
    char trigger = 0;
    if (!ReadExact(STDIN_FILENO, &trigger, 1)) {
      return 1;
    }
    char* const next_argv[] = {argv[0], nullptr};
    char* const next_envp[] = {argv[2], nullptr};
    execve(argv[0], next_argv, next_envp);
    return 127;
  }

  if (argc == 2 && strcmp(argv[1], "--worker") == 0) {
    pthread_t worker;
    if (pthread_create(&worker, nullptr, WorkerMain, nullptr) != 0) {
      return 1;
    }
    if (pthread_join(worker, nullptr) != 0) {
      return 2;
    }
    char done = 'd';
    if (!WriteExact(STDOUT_FILENO, &done, 1)) {
      return 3;
    }
  }

  // Wait for the test to signal that the program can exit.
  (void)ReadExact(STDIN_FILENO, buf, sizeof buf);

  return 0;
}
