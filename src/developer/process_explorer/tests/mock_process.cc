// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Helper program launched in the test.

#include <unistd.h>
#include <zircon/syscalls.h>

#include <cstddef>
#include <cstdlib>
#include <thread>
#include <vector>

int main(int argc, char** argv) {
  std::vector<zx_handle_t> handles;
  if (argc > 1) {
    const size_t count = std::strtoull(argv[1], nullptr, 10);
    handles.reserve(count);
    for (size_t i = 0; i < count; ++i) {
      zx_handle_t h = ZX_HANDLE_INVALID;
      if (zx_event_create(0, &h) != ZX_OK) {
        break;
      }
      handles.push_back(h);
    }
  }
  close(STDOUT_FILENO);
  char buffer[1];
  read(STDIN_FILENO, buffer, 1);
  if (!handles.empty()) {
    zx_handle_close_many(handles.data(), handles.size());
  }
}
