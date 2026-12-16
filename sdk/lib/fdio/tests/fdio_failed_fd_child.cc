// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Used by Startup.FailedFdClearsStartupHandle in fdio_startup.cc. Verifies
// that when fdio startup fails to wrap a PA_FD handle, the fd is left unbound
// and the consumed handle is cleared from the startup handle table instead of
// remaining as a stale closed handle.

#include <errno.h>
#include <fcntl.h>
#include <zircon/process.h>
#include <zircon/processargs.h>
#include <zircon/types.h>

#include <charconv>
#include <print>
#include <string_view>
#include <system_error>

int main(int argc, char** argv) {
  if (argc != 2) {
    std::println("ERROR: expected 1 argument (fd), got {}", argc - 1);
    return 2;
  }

  const std::string_view arg(argv[1]);
  int fd = -1;
  const auto [ptr, ec] = std::from_chars(arg.data(), arg.data() + arg.size(), fd);
  if (ec != std::errc{} || ptr != arg.data() + arg.size() || fd < 0) {
    std::println("ERROR: invalid fd argument: {}", arg);
    return 3;
  }

  errno = 0;
  if (fcntl(fd, F_GETFD) != -1 || errno != EBADF) {
    std::println("ERROR: expected fd {} to be unbound (EBADF), errno={}", fd, errno);
    return 4;
  }

  // Do not close or invoke syscalls on the returned handle: if the bug
  // regresses, it is a stale already-closed handle and using it would trigger
  // ZX_POL_BAD_HANDLE.
  const zx_handle_t leftover = zx_take_startup_handle(PA_HND(PA_FD, static_cast<uint32_t>(fd)));
  if (leftover != ZX_HANDLE_INVALID) {
    std::println("ERROR: stale PA_FD startup handle {:#x} remained for fd {}", leftover, fd);
    return 5;
  }

  return 0;
}
