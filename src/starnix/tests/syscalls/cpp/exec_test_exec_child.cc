// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stdio.h>
#include <stdlib.h>

constexpr int kReportFd = 100;

int main(int argc, char* argv[]) {
  FILE* fp = fdopen(kReportFd, "w");
  if (!fp) {
    perror("fdopen");
    return EXIT_FAILURE;
  }

  const bool has_argv0 = argv != nullptr && argc > 0 && argv[0] != nullptr;
  const char* argv0 = has_argv0 ? argv[0] : "<null>";
  const bool argv_terminated = argv != nullptr && argc >= 0 && argv[argc] == nullptr;
  const char* marker = getenv("EXEC_TEST_MARKER");

  if (fprintf(fp, "argc=%d\nhas_argv0=%d\nargv0=[%s]\nargv_terminated=%d\nmarker=%s\n", argc,
              has_argv0 ? 1 : 0, argv0, argv_terminated ? 1 : 0,
              marker != nullptr ? marker : "<null>") < 0) {
    perror("fprintf");
    fclose(fp);
    return EXIT_FAILURE;
  }

  if (fclose(fp) != 0) {
    perror("fclose");
    return EXIT_FAILURE;
  }
  return 0;
}
