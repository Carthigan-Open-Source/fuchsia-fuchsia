// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fdio/limits.h>
#include <lib/fdio/spawn.h>
#include <lib/zx/channel.h>
#include <lib/zx/process.h>
#include <lib/zx/socket.h>
#include <unistd.h>
#include <zircon/processargs.h>

#include <array>
#include <format>
#include <iterator>
#include <string>
#include <string_view>

#include <test-utils/test-utils.h>
#include <zxtest/zxtest.h>

namespace {

std::string ReadSocket(const zx::socket& socket) {
  std::string output;
  char buffer[1024];
  size_t actual = 0;
  while (socket.read(0, buffer, sizeof(buffer), &actual) == ZX_OK && actual > 0) {
    output.append(buffer, actual);
  }
  return output;
}

void RunCwdChild(const char* bin, const char* const* envp, const char* expected_cwd) {
  zx::socket stdout_parent, stdout_child;
  ASSERT_OK(zx::socket::create(ZX_SOCKET_STREAM, &stdout_parent, &stdout_child));

  const fdio_spawn_action_t actions[] = {
      {
          .action = FDIO_SPAWN_ACTION_ADD_HANDLE,
          .h = {
              .id = PA_HND(PA_FD, STDOUT_FILENO),
              .handle = stdout_child.release(),
          },
      },
  };
  const char* const argv[] = {bin, expected_cwd, nullptr};
  zx::process process;
  char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH];
  ASSERT_OK(fdio_spawn_etc(
                ZX_HANDLE_INVALID,
                FDIO_SPAWN_DEFAULT_LDSVC | FDIO_SPAWN_CLONE_NAMESPACE | FDIO_SPAWN_CLONE_UTC_CLOCK,
                argv[0], argv, envp, std::size(actions), actions, process.reset_and_get_address(),
                err_msg),
            "%s", err_msg);

  ASSERT_OK(process.wait_one(ZX_PROCESS_TERMINATED, zx::time::infinite(), nullptr));

  const std::string output = ReadSocket(stdout_parent);

  zx_info_process_t pinfo;
  ASSERT_OK(process.get_info(ZX_INFO_PROCESS, &pinfo, sizeof(pinfo), nullptr, nullptr));
  EXPECT_EQ(pinfo.return_code, 0, "%s", output.c_str());
}

// Ensure that the child crashes when given bogus fd handle info.
template <uint32_t... Info>
void BadFdTest(std::string_view expected_stderr) {
  const char* const argv[] = {"/pkg/bin/hello-world", nullptr};

  // Place stderr first so fdio binds it before asserting on the subsequent
  // invalid or duplicate PA_FD entries, allowing us to capture ZX_ASSERT_MSG.
  constexpr size_t kNumHandles = 1 + sizeof...(Info);
  std::array<zx::socket, kNumHandles> parent_sockets;
  std::array<zx::socket, kNumHandles> child_sockets;
  std::array<uint32_t, kNumHandles> handle_ids = {PA_HND(PA_FD, STDERR_FILENO), Info...};

  // Use live stream sockets whose peers stay open across launch so
  // fdio::create() succeeds without blocking on a FIDL Query() and without
  // failing with ZX_ERR_PEER_CLOSED (which would skip the PA_FD assertions).
  for (size_t i = 0; i < kNumHandles; ++i) {
    ASSERT_OK(zx::socket::create(ZX_SOCKET_STREAM, &parent_sockets[i], &child_sockets[i]));
  }

  std::array<zx_handle_t, kNumHandles> handles;
  for (size_t i = 0; i < kNumHandles; ++i) {
    handles[i] = child_sockets[i].release();
  }

  // Launch via tu_launch_init (rather than fdio_spawn_etc, which rejects
  // invalid/duplicate PA_FD entries before spawning) while keeping the valid
  // bootstrap handles produced by fuchsia.process.Launcher so startup reaches
  // fdio's __libc_extensions_init.
  springboard_t* sb = tu_launch_init(ZX_HANDLE_INVALID, nullptr, 1, argv, 0, nullptr,
                                     handles.size(), handles.data(), handle_ids.data());
  zx::process proc(tu_launch_fini(sb));

  zx_signals_t signals;
  ASSERT_OK(proc.wait_one(ZX_PROCESS_TERMINATED, zx::time::infinite(), &signals));
  ASSERT_TRUE(signals & ZX_PROCESS_TERMINATED);

  const std::string stderr_output = ReadSocket(parent_sockets[0]);

  zx_info_process_t pinfo;
  ASSERT_OK(proc.get_info(ZX_INFO_PROCESS, &pinfo, sizeof(pinfo), nullptr, nullptr));

  EXPECT_EQ(pinfo.return_code, ZX_TASK_RETCODE_EXCEPTION_KILL, "%s", stderr_output.c_str());
  EXPECT_SUBSTR(stderr_output, expected_stderr);
}

TEST(Startup, InvalidFd) {
  BadFdTest<PA_HND(PA_FD, FDIO_MAX_FD)>(
      std::format("unreasonably large fd number {} in PA_FD", FDIO_MAX_FD));
}

TEST(Startup, DuplicateFd) {
  BadFdTest<PA_HND(PA_FD, 0), PA_HND(PA_FD, 0)>("duplicate fd number 0 in PA_FD");
}

TEST(Startup, FailedFdClearsStartupHandle) {
  constexpr int kTestFd = 3;

  zx::socket stdout_parent, stdout_child;
  ASSERT_OK(zx::socket::create(ZX_SOCKET_STREAM, &stdout_parent, &stdout_child));

  // Close the peer before spawning so fdio::create() fails with
  // ZX_ERR_PEER_CLOSED when querying the channel during startup.
  zx::channel closed_peer, failed_fd_child;
  ASSERT_OK(zx::channel::create(0, &closed_peer, &failed_fd_child));
  closed_peer.reset();

  const fdio_spawn_action_t actions[] = {
      {
          .action = FDIO_SPAWN_ACTION_ADD_HANDLE,
          .h = {
              .id = PA_HND(PA_FD, STDOUT_FILENO),
              .handle = stdout_child.release(),
          },
      },
      {
          .action = FDIO_SPAWN_ACTION_ADD_HANDLE,
          .h = {
              .id = PA_HND(PA_FD, kTestFd),
              .handle = failed_fd_child.release(),
          },
      },
  };
  const std::string fd_arg = std::to_string(kTestFd);
  const char* const argv[] = {"/pkg/bin/failed-fd-child", fd_arg.c_str(), nullptr};
  zx::process process;
  char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH];
  ASSERT_OK(fdio_spawn_etc(
                ZX_HANDLE_INVALID,
                FDIO_SPAWN_DEFAULT_LDSVC | FDIO_SPAWN_CLONE_NAMESPACE | FDIO_SPAWN_CLONE_UTC_CLOCK,
                argv[0], argv, nullptr, std::size(actions), actions,
                process.reset_and_get_address(), err_msg),
            "%s", err_msg);

  ASSERT_OK(process.wait_one(ZX_PROCESS_TERMINATED, zx::time::infinite(), nullptr));

  const std::string output = ReadSocket(stdout_parent);

  zx_info_process_t pinfo;
  ASSERT_OK(process.get_info(ZX_INFO_PROCESS, &pinfo, sizeof(pinfo), nullptr, nullptr));
  EXPECT_EQ(pinfo.return_code, 0, "%s", output.c_str());
}

TEST(Startup, CwdUnsetPwd) {
  const char* const envp[] = {nullptr};
  RunCwdChild("/pkg/bin/cwd-child", envp, "/");
}

TEST(Startup, CwdAbsolutePwd) {
  const char* const envp[] = {"PWD=/pkg/bin/..", nullptr};
  RunCwdChild("/pkg/bin/cwd-child", envp, "/pkg");
}

TEST(Startup, CwdRelativePwd) {
  const char* const envp[] = {"PWD=pkg/./bin", nullptr};
  RunCwdChild("/pkg/bin/cwd-child", envp, "/pkg/bin");
}

TEST(Startup, CwdWithoutFdioStartup) {
  const char* const envp[] = {"PWD=/pkg", nullptr};
  RunCwdChild("/pkg/bin/no-startup-cwd-child", envp, "/");
}

}  // namespace
