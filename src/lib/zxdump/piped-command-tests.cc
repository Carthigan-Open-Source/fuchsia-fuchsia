// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <unistd.h>

#include <cerrno>
#include <cstring>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "piped-command.h"
#include "test-tool-process.h"

#ifndef __Fuchsia__
#include <sys/wait.h>

#include <csignal>
#endif

namespace {

constexpr const char* kTestChild = "zxdump-test-child";

// TestToolProcess uses ToolPath implicitly, but PipedCommand does not.
std::string TestChildPath() { return zxdump::testing::ToolPath(kTestChild); }

#ifdef __Fuchsia__

bool NoChildren() { return true; }

bool IsProcess(const zx::process& process) { return process.is_valid(); }

void WaitFor(zx::process process, int& status) {
  ASSERT_TRUE(process);
  zx_signals_t signals = 0;
  ASSERT_EQ(process.wait_one(ZX_PROCESS_TERMINATED, zx::time::infinite(), &signals), ZX_OK);
  ASSERT_TRUE(signals & ZX_PROCESS_TERMINATED);
  zx_info_process_t info;
  ASSERT_EQ(process.get_info(ZX_INFO_PROCESS, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  status = static_cast<int>(info.return_code);
}

#else

bool NoChildren() { return waitpid(-1, nullptr, WNOHANG) < 0 && errno == ECHILD; }

bool IsProcess(int pid) { return pid > 0; }

void WaitFor(int pid, int& status) {
  ASSERT_GT(pid, 0);
  ASSERT_EQ(waitpid(pid, &status, 0), pid) << "waitpid: " << pid << ": " << strerror(errno);
  status = WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
}

#endif

TEST(ZxdumpTests, PipedCommandStart) {
  ASSERT_TRUE(NoChildren());
  {
    zxdump::PipedCommand child;
    auto result = child.Start(TestChildPath(), {"-x", "0"});
    ASSERT_TRUE(result.is_ok()) << result.error_value();
  }
  // The destructor waited for the child to die.
  ASSERT_TRUE(NoChildren());
}

TEST(ZxdumpTests, PipedCommandProcessOwnership) {
  decltype(zxdump::PipedCommand().process()) process;
  {
    zxdump::PipedCommand child;
    auto result = child.Start(TestChildPath(), {"-x", "42"});
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(IsProcess(child.process()));
    process = std::move(child).process();
    ASSERT_FALSE(IsProcess(child.process()));
  }
  ASSERT_TRUE(IsProcess(process));
  int status;
  ASSERT_NO_FATAL_FAILURE(WaitFor(std::move(process), status));
  EXPECT_EQ(status, 42);
}

TEST(ZxdumpTests, PipedCommandMove) {
  ASSERT_TRUE(NoChildren());
  decltype(zxdump::PipedCommand().process()) process;
  {
    zxdump::PipedCommand moved_assigned;
    ASSERT_TRUE(moved_assigned.Start(TestChildPath(), {"-x", "0"}).is_ok());
    {
      zxdump::PipedCommand moved_constructed = [] {
        zxdump::PipedCommand orig;
        auto result = orig.Start(TestChildPath(), {"-x", "17"});
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        EXPECT_TRUE(IsProcess(orig.process()));
        zxdump::PipedCommand dest(std::move(orig));
        EXPECT_FALSE(IsProcess(orig.process()));  // NOLINT(bugprone-use-after-move)
        EXPECT_TRUE(IsProcess(dest.process()));
        return dest;
      }();
      ASSERT_TRUE(IsProcess(moved_constructed.process()));
      moved_assigned = std::move(moved_constructed);
      EXPECT_FALSE(IsProcess(moved_constructed.process()));  // NOLINT(bugprone-use-after-move)
    }
    ASSERT_TRUE(IsProcess(moved_assigned.process()));
    process = std::move(moved_assigned).process();
    EXPECT_FALSE(IsProcess(moved_assigned.process()));  // NOLINT(bugprone-use-after-move)
  }
  int status;
  // On Fuchsia, `process` is a move-only zx::process.
  ASSERT_NO_FATAL_FAILURE(
      WaitFor(std::move(process), status));  // NOLINT(performance-move-const-arg)
  EXPECT_EQ(status, 17);
  ASSERT_TRUE(NoChildren());
}

TEST(ZxdumpTests, PipedCommandRedirectClosesParentAndPreservesSameFd) {
  auto make_pipe = [](std::string_view payload, fbl::unique_fd& read_end) {
    int fds[2];
    ASSERT_EQ(pipe(fds), 0) << strerror(errno);
    read_end.reset(fds[0]);
    fbl::unique_fd write_end{fds[1]};
    ASSERT_EQ(write(write_end.get(), payload.data(), payload.size()),
              static_cast<ssize_t>(payload.size()));
  };

  auto read_all = [](int fd, std::string& out) {
    out.clear();
    char buf[64];
    while (true) {
      ssize_t n = read(fd, buf, sizeof(buf));
      ASSERT_GE(n, 0) << strerror(errno);
      if (n == 0) {
        break;
      }
      out.append(buf, static_cast<size_t>(n));
    }
  };

  // Same-fd redirection with FD_CLOEXEC set must clear FD_CLOEXEC without
  // closing the descriptor, and parent must close its copy of redirected fds.
  {
    constexpr std::string_view kPayload = "same-fd-ok";

    fbl::unique_fd in_read;
    ASSERT_NO_FATAL_FAILURE(make_pipe(kPayload, in_read));
    const int self_fd = in_read.get();
    ASSERT_EQ(fcntl(self_fd, F_SETFD, FD_CLOEXEC), 0) << strerror(errno);

    int out_pipe[2];
    ASSERT_EQ(pipe(out_pipe), 0) << strerror(errno);
    fbl::unique_fd out_read{out_pipe[0]};
    fbl::unique_fd out_write{out_pipe[1]};

    zxdump::PipedCommand child;
    child.Redirect(self_fd, std::move(in_read));
    child.Redirect(STDOUT_FILENO, std::move(out_write));

    auto result = child.Start(TestChildPath(), {"-f", std::to_string(self_fd), "-x", "0"});
    ASSERT_TRUE(result.is_ok()) << result.error_value();

    // Read to EOF while `child` is still alive: this would deadlock if the
    // parent kept its copy of out_pipe[1] open in redirect_, and would fail if
    // self_fd was closed or kept FD_CLOEXEC after the no-op dup2(self_fd, self_fd).
    std::string output;
    ASSERT_NO_FATAL_FAILURE(read_all(out_read.get(), output));
    EXPECT_EQ(output, kPayload);
  }

  // Swapped/overlapping target and source descriptors must not clobber each
  // other before dup2 completes.
  {
    fbl::unique_fd a_read;
    fbl::unique_fd b_read;
    ASSERT_NO_FATAL_FAILURE(make_pipe("alpha-", a_read));
    ASSERT_NO_FATAL_FAILURE(make_pipe("omega", b_read));
    const int fd_a = a_read.get();
    const int fd_b = b_read.get();

    int out_pipe[2];
    ASSERT_EQ(pipe(out_pipe), 0) << strerror(errno);
    fbl::unique_fd out_read{out_pipe[0]};
    fbl::unique_fd out_write{out_pipe[1]};

    zxdump::PipedCommand child;
    child.Redirect(fd_a, std::move(b_read));
    child.Redirect(fd_b, std::move(a_read));
    child.Redirect(STDOUT_FILENO, std::move(out_write));

    auto result = child.Start(TestChildPath(),
                              {"-f", std::to_string(fd_a), "-f", std::to_string(fd_b), "-x", "0"});
    ASSERT_TRUE(result.is_ok()) << result.error_value();

    std::string output;
    ASSERT_NO_FATAL_FAILURE(read_all(out_read.get(), output));
    EXPECT_EQ(output, "omegaalpha-");
  }
}

TEST(ZxdumpTests, PipedCommandRedirect) {
  // TestToolProcess uses PipedCommand::Redirect under the hood and
  // takes care of pushing to its stdin and pulling from its stdout.
  constexpr std::string_view kStdinContents = "stdin contents";
  zxdump::testing::TestToolProcess child;
  ASSERT_NO_FATAL_FAILURE(child.Init());
  ASSERT_NO_FATAL_FAILURE(child.Start(kTestChild, {"-c", "-", "-x", "0"}));
  ASSERT_NO_FATAL_FAILURE(child.CollectStdout());
  ASSERT_NO_FATAL_FAILURE(child.CollectStderr());
  ASSERT_NO_FATAL_FAILURE(child.SendStdin(std::string{kStdinContents}));
  int status;
  ASSERT_NO_FATAL_FAILURE(child.Finish(status));
  EXPECT_EQ(status, 0);
  EXPECT_EQ(child.collected_stdout(), kStdinContents);
  EXPECT_EQ(child.collected_stderr(), "");
}

TEST(ZxdumpTests, TestToolProcessInputFile) {
  constexpr std::string_view kFileContents = "file contents";
  std::string in_file_name;
  {
    zxdump::testing::TestToolProcess child;
    ASSERT_NO_FATAL_FAILURE(child.Init());
    auto& in_file = child.MakeFile("input");
    in_file_name = in_file.name();
    EXPECT_TRUE(in_file_name.contains("input"));
    {
      fbl::unique_fd in_fd = in_file.CreateInput();
      ASSERT_TRUE(in_fd) << strerror(errno);
      FILE* f = fdopen(in_fd.release(), "w");
      auto cleanup_f = fit::defer([f]() {
        if (f) {
          fclose(f);
        }
      });
      ASSERT_TRUE(f) << strerror(errno);
      fwrite(kFileContents.data(), kFileContents.size(), 1, f);
      ASSERT_FALSE(ferror(f));
    }
    ASSERT_NO_FATAL_FAILURE(child.Start(kTestChild, {"-c", in_file_name, "-x", "0"}));
    ASSERT_NO_FATAL_FAILURE(child.CollectStdout());
    ASSERT_NO_FATAL_FAILURE(child.CollectStderr());
    int status;
    ASSERT_NO_FATAL_FAILURE(child.Finish(status));
    EXPECT_EQ(status, 0);
    EXPECT_EQ(child.collected_stdout(), kFileContents);
    EXPECT_EQ(child.collected_stderr(), "");
  }
  // Should have been cleaned up on destruction.
  EXPECT_FALSE(fbl::unique_fd{open(in_file_name.c_str(), O_RDONLY)});
  EXPECT_EQ(errno, ENOENT);
}

TEST(ZxdumpTests, TestToolProcessOutputFile) {
  constexpr std::string_view kFileContents = "file contents";
  zxdump::testing::TestToolProcess child;
  ASSERT_NO_FATAL_FAILURE(child.Init());
  auto& out_file = child.MakeFile("output");
  const std::string out_file_name = out_file.name();
  EXPECT_TRUE(out_file_name.contains("output"));
  ASSERT_NO_FATAL_FAILURE(child.Start(kTestChild, {"-o", out_file_name, "-x", "0"}));
  ASSERT_NO_FATAL_FAILURE(child.CollectStdout());
  ASSERT_NO_FATAL_FAILURE(child.CollectStderr());
  ASSERT_NO_FATAL_FAILURE(child.SendStdin(std::string{kFileContents}));
  int status;
  ASSERT_NO_FATAL_FAILURE(child.Finish(status));
  EXPECT_EQ(status, 0);
  EXPECT_EQ(child.collected_stdout(), "");
  EXPECT_EQ(child.collected_stderr(), "");
  EXPECT_EQ(out_file.OutputContents(), kFileContents);
}

TEST(ZxdumpTests, ZstdBrokenPipeExitClassification) {
  const std::string epipe_msg = std::string("zstd: ") + strerror(EPIPE) + "\n";
  const std::string enospc_msg = std::string("zstd: ") + strerror(ENOSPC) + "\n";

  // Clean exit is not classified as a broken-pipe exit, and ExpectZstdPipeExit
  // accepts it with empty stderr.
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(EXIT_SUCCESS, ""));
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(EXIT_SUCCESS, epipe_msg));
  zxdump::testing::ExpectZstdPipeExit(EXIT_SUCCESS, "");

  // Any positive non-zero exit status with strerror(EPIPE) on stderr is
  // accepted as a broken-pipe exit.
  EXPECT_TRUE(zxdump::testing::IsZstdBrokenPipeExit(EXIT_FAILURE, epipe_msg));
  zxdump::testing::ExpectZstdPipeExit(EXIT_FAILURE, epipe_msg);
  EXPECT_TRUE(zxdump::testing::IsZstdBrokenPipeExit(70, epipe_msg));
  zxdump::testing::ExpectZstdPipeExit(70, epipe_msg);

#ifndef __Fuchsia__
  EXPECT_TRUE(zxdump::testing::IsZstdBrokenPipeExit(-SIGPIPE, ""));
  zxdump::testing::ExpectZstdPipeExit(-SIGPIPE, "");
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(-SIGPIPE, epipe_msg));
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(-SIGTERM, ""));
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(-SIGTERM, epipe_msg));
#else
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(-1, ""));
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(-1, epipe_msg));
#endif

  // Non-zero exits with empty stderr or unrelated errors must be rejected.
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(EXIT_FAILURE, ""));
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(EXIT_FAILURE, "corrupted stream\n"));
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(EXIT_FAILURE, enospc_msg));
  EXPECT_FALSE(zxdump::testing::IsZstdBrokenPipeExit(127, "command not found\n"));
}

TEST(ZxdumpTests, ZstdEarlyClosedStdoutPipe) {
  constexpr std::string_view kPayload = "zxdump broken pipe test payload";
  zxdump::testing::TestToolProcess zstd;
  ASSERT_NO_FATAL_FAILURE(zstd.Init());
  ASSERT_NO_FATAL_FAILURE(zstd.Start("zstd", {"-1", "-q"}));
  ASSERT_NO_FATAL_FAILURE(zstd.CollectStderr());

  // Close the read end of stdout before feeding stdin so zstd deterministically
  // hits broken pipe when flushing its compressed output.
  zstd.tool_stdout().reset();
  ASSERT_EQ(write(zstd.tool_stdin().get(), kPayload.data(), kPayload.size()),
            static_cast<ssize_t>(kPayload.size()))
      << strerror(errno);
  zstd.tool_stdin().reset();

  int exit_status;
  ASSERT_NO_FATAL_FAILURE(zstd.Finish(exit_status));
  const std::string stderr_output = zstd.collected_stderr();
  EXPECT_TRUE(zxdump::testing::IsZstdBrokenPipeExit(exit_status, stderr_output))
      << "exit_status=" << exit_status << ", stderr=\"" << stderr_output << "\"";
  zxdump::testing::ExpectZstdPipeExit(exit_status, stderr_output);
}

}  // namespace
