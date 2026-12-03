// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include <signal.h>
#include <string.h>
#include <unistd.h>

#include <cerrno>
#include <cstdio>
#include <cstdlib>

namespace {

volatile sig_atomic_t g_sigusr1_handled = 0;

void Sigusr1Handler(int /*sig*/) { g_sigusr1_handled = 1; }

}  // namespace

int main(int argc, char** argv) {
  if (argc == 0) {
    exit(EXIT_FAILURE);
  }

  if (argc < 2) {
    goto usage;
  }

  if (strcmp(argv[1], "close_fd") == 0 && argc == 3) {
    int fd = atoi(argv[2]);
    if (close(atoi(argv[2])) != 0) {
      fprintf(stderr, "Failed to close FD %d: %d (%s)\n", fd, errno, strerror(errno));
      exit(EXIT_FAILURE);
    }
    return 0;
  }

  if (strcmp(argv[1], "set_cwd") == 0 && argc == 3) {
    if (chdir(argv[2]) != 0) {
      fprintf(stderr, "Failed to chdir to %s: %d (%s)\n", argv[2], errno, strerror(errno));
      exit(EXIT_FAILURE);
    }
    return 0;
  }

  if (strcmp(argv[1], "catch_sigusr1") == 0 && argc == 3) {
    int ready_fd = atoi(argv[2]);

    sigset_t block_set, old_set;
    sigemptyset(&block_set);
    sigaddset(&block_set, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &block_set, &old_set) != 0) {
      fprintf(stderr, "sigprocmask failed: %d (%s)\n", errno, strerror(errno));
      exit(EXIT_FAILURE);
    }

    struct sigaction sa = {};
    sa.sa_handler = Sigusr1Handler;
    sigemptyset(&sa.sa_mask);
    struct sigaction old_sa = {};
    if (sigaction(SIGUSR1, &sa, &old_sa) != 0) {
      fprintf(stderr, "sigaction failed: %d (%s)\n", errno, strerror(errno));
      exit(EXIT_FAILURE);
    }
    if (old_sa.sa_handler != SIG_DFL) {
      fprintf(stderr, "Expected SIGUSR1 to be reset to SIG_DFL across execve\n");
      exit(EXIT_FAILURE);
    }

    if (TEMP_FAILURE_RETRY(write(ready_fd, "R", 1)) != 1) {
      fprintf(stderr, "Failed to write ready byte: %d (%s)\n", errno, strerror(errno));
      exit(EXIT_FAILURE);
    }

    sigdelset(&old_set, SIGUSR1);
    g_sigusr1_handled = 0;
    sigsuspend(&old_set);

    return g_sigusr1_handled ? 0 : EXIT_FAILURE;
  }

usage:
  fprintf(stderr, "Usage: %s <command> [<arg>]\n", argv[0]);
  fprintf(stderr, "commands:\n");
  fprintf(stderr, "\tclose_fd <fd>: close the specified FD and exit.\n");
  fprintf(stderr, "\tset_cwd <path>: chdir to path and exit.\n");
  fprintf(stderr,
          "\tcatch_sigusr1 <ready_fd>: verify SIGUSR1 is SIG_DFL, install a handler, signal ready, "
          "wait for SIGUSR1, and exit.\n");
  exit(EXIT_FAILURE);
}
