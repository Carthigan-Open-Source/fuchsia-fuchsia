// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <grp.h>
#include <lib/fit/defer.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/poll.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <filesystem>
#include <thread>

#include <linux/capability.h>

#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr int kOutputFd = 100;

constexpr uid_t kUser1Uid = 65533;
constexpr gid_t kUser1Gid = 65534;
constexpr uid_t kRootUid = 0;
constexpr gid_t kRootGid = 0;

std::string GetCredsBinaryPath() {
  return test_helper::GetTestResourcePath("print_uid_gid_exec_child");
}

bool change_ids(uid_t user, gid_t group) {
  return (setresgid(group, group, group) == 0) && (setresuid(user, user, user) == 0);
}

struct ExecCreds {
  uid_t ruid = 0;
  uid_t euid = 0;
  uid_t suid = 0;
  gid_t rgid = 0;
  gid_t egid = 0;
  gid_t sgid = 0;
};

void ReadExecCreds(int fd, ExecCreds *out) {
  ASSERT_THAT(lseek(fd, 0, SEEK_SET), SyscallSucceeds());
  std::string content;
  ASSERT_TRUE(files::ReadFileDescriptorToString(fd, &content));
  ASSERT_EQ(sscanf(content.c_str(), "ruid: %u euid: %u suid: %u\nrgid: %u egid: %u sgid: %u\n",
                   &out->ruid, &out->euid, &out->suid, &out->rgid, &out->egid, &out->sgid),
            6)
      << "Unexpected credentials output: " << content;
}

void ExecAsUser1AndReadCreds(const std::string &path, ExecCreds *creds) {
  fbl::unique_fd fd(test_helper::MemFdCreate("creds", O_RDWR));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&]() {
    EXPECT_THAT(fcntl(kOutputFd, F_GETFD), SyscallFailsWithErrno(EBADF));
    ASSERT_THAT(dup2(fd.get(), kOutputFd), SyscallSucceeds());

    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));

    char *const argv[] = {const_cast<char *>(path.c_str()), nullptr};
    ASSERT_THAT(execve(path.c_str(), argv, nullptr), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_NO_FATAL_FAILURE(ReadExecCreds(fd.get(), creds));
}

}  // namespace

class SuidTestBase : public ::testing::Test {
 protected:
  void SetUp() override {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
    }
    mounted_ = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("", temp_dir_.path(), "tmpfs", mount_flags(), nullptr));

    constexpr int kDirPerms = S_IRWXU | S_IXGRP | S_IXOTH;
    ASSERT_THAT(chmod(temp_dir_.path().c_str(), kDirPerms), SyscallSucceeds());
  }

  virtual unsigned long mount_flags() const { return 0; }

  std::string StageCredsBinary(const std::string &name, mode_t mode, uid_t uid = kRootUid,
                               gid_t gid = kRootGid) {
    std::string path = files::JoinPath(temp_dir_.path(), name);
    std::error_code ec;
    EXPECT_TRUE(std::filesystem::copy_file(GetCredsBinaryPath(), path, ec)) << ec.message();
    EXPECT_THAT(chown(path.c_str(), uid, gid), SyscallSucceeds());
    EXPECT_THAT(chmod(path.c_str(), mode), SyscallSucceeds());
    return path;
  }

  std::string StageScript(const std::string &name, const std::string &interpreter_path, mode_t mode,
                          uid_t uid = kRootUid, gid_t gid = kRootGid) {
    std::string path = files::JoinPath(temp_dir_.path(), name);
    EXPECT_TRUE(files::WriteFile(path, "#!" + interpreter_path + "\n"));
    EXPECT_THAT(chown(path.c_str(), uid, gid), SyscallSucceeds());
    EXPECT_THAT(chmod(path.c_str(), mode), SyscallSucceeds());
    return path;
  }

  test_helper::ScopedTempDir temp_dir_;
  test_helper::ScopedMount mounted_;
};

class SuidTest : public SuidTestBase, public ::testing::WithParamInterface<unsigned long> {
 public:
  unsigned long mount_flags() const override { return GetParam(); }
};

TEST_P(SuidTest, SuidBinaryBecomesRoot) {
  std::string suid_binary_path = StageCredsBinary("suid_binary_becomes_root", S_ISUID | S_IXOTH);

  ExecCreds creds;
  ASSERT_NO_FATAL_FAILURE(ExecAsUser1AndReadCreds(suid_binary_path, &creds));
  EXPECT_EQ(creds.ruid, kUser1Uid);
  if (mount_flags() & MS_NOSUID) {
    EXPECT_EQ(creds.euid, kUser1Uid);
    EXPECT_EQ(creds.suid, kUser1Uid);
  } else {
    EXPECT_EQ(creds.euid, kRootUid);
    EXPECT_EQ(creds.suid, kRootUid);
  }
  EXPECT_EQ(creds.rgid, kUser1Gid);
  EXPECT_EQ(creds.egid, kUser1Gid);
  EXPECT_EQ(creds.sgid, kUser1Gid);
}

TEST_P(SuidTest, CloneFsSuppressesSuidAndSgid) {
  std::string suid_binary_path =
      StageCredsBinary("suid_sgid_binary", S_ISUID | S_ISGID | S_IXGRP | S_IXOTH);

  fbl::unique_fd fd(test_helper::MemFdCreate("creds", O_RDWR));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&]() {
    EXPECT_THAT(fcntl(kOutputFd, F_GETFD), SyscallFailsWithErrno(EBADF));
    ASSERT_THAT(dup2(fd.get(), kOutputFd), SyscallSucceeds());

    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));

    test_helper::ScopedPipe pipe;
    ASSERT_THAT(fcntl(pipe.WriteSide().get(), F_SETFD, FD_CLOEXEC), SyscallSucceeds());

    test_helper::CloneHelper clone_helper;
    clone_helper.runInClonedChild(CLONE_FS | SIGCHLD, [&]() {
      pipe.WriteSide().reset();
      char c;
      EXPECT_THAT(HANDLE_EINTR(read(pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
    });

    pipe.ReadSide().reset();
    // Keep write_end open until execve(2) closes FD_CLOEXEC descriptors (after
    // bprm_creds_from_file) so the peer process shares the filesystem context
    // during credential calculation.
    std::ignore = pipe.WriteSide().release();

    char *const argv[] = {const_cast<char *>(suid_binary_path.c_str()), nullptr};
    ASSERT_THAT(execve(suid_binary_path.c_str(), argv, nullptr), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ExecCreds creds;
  ASSERT_NO_FATAL_FAILURE(ReadExecCreds(fd.get(), &creds));
  EXPECT_EQ(creds.ruid, kUser1Uid);
  EXPECT_EQ(creds.euid, kUser1Uid);
  EXPECT_EQ(creds.suid, kUser1Uid);
  EXPECT_EQ(creds.rgid, kUser1Gid);
  EXPECT_EQ(creds.egid, kUser1Gid);
  EXPECT_EQ(creds.sgid, kUser1Gid);
}

TEST_P(SuidTest, FileModificationsRemoveSuid) {
  if (!test_helper::HasCapability(CAP_FSETID)) {
    GTEST_SKIP() << "Not running with CAP_FSETID capability, skipping.";
  }

  test_helper::ForkHelper helper;

  // We will drop capabilities, so let's do that inside a new process.
  helper.RunInForkedProcess([&] {
    std::string test_suid_file = files::JoinPath(temp_dir_.path(), "file_modification_drops_suid");
    fbl::unique_fd fd(creat(test_suid_file.c_str(), S_ISUID | S_ISGID | S_IRWXU));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    struct stat file_stat;
    ASSERT_THAT(fstat(fd.get(), &file_stat), SyscallSucceeds());
    EXPECT_NE((file_stat.st_mode & S_ISUID), 0U);

    uint8_t data = 'x';

    // Because we have CAP_FSETID, modifying the file doesn't remove the
    // set-user-ID bit.
    ASSERT_THAT(write(fd.get(), &data, sizeof(data)), SyscallSucceeds());
    ASSERT_THAT(fstat(fd.get(), &file_stat), SyscallSucceeds());
    EXPECT_NE((file_stat.st_mode & S_ISUID), 0U);

    // After dropping CAP_FSETID, modifications to the file should remove the
    // set-user-ID bit.
    test_helper::UnsetCapability(CAP_FSETID);
    ASSERT_THAT(write(fd.get(), &data, sizeof(data)), SyscallSucceeds());
    ASSERT_THAT(fstat(fd.get(), &file_stat), SyscallSucceeds());
    EXPECT_EQ((file_stat.st_mode & S_ISUID), 0U);

    // Setting the file as set-user-ID again works.
    ASSERT_THAT(fchmod(fd.get(), S_ISUID | S_IRWXU), SyscallSucceeds());
    ASSERT_THAT(fstat(fd.get(), &file_stat), SyscallSucceeds());
    EXPECT_NE((file_stat.st_mode & S_ISUID), 0U);

    fd.reset();

    // But can be removed again by truncating the file.
    ASSERT_THAT(truncate(test_suid_file.c_str(), 0), SyscallSucceeds());
    ASSERT_THAT(stat(test_suid_file.c_str(), &file_stat), SyscallSucceeds());
    EXPECT_EQ((file_stat.st_mode & S_ISUID), 0U);

    ASSERT_THAT(unlink(test_suid_file.c_str()), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(SuidTest, OwnershipChangesRemoveSuid) {
  std::string test_suid_file = files::JoinPath(temp_dir_.path(), "ownership_change_drops_suid");
  fbl::unique_fd fd(creat(test_suid_file.c_str(), S_ISUID | S_IRWXU));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct stat file_stat;
  ASSERT_THAT(fstat(fd.get(), &file_stat), SyscallSucceeds());
  EXPECT_NE((file_stat.st_mode & S_ISUID), 0U);

  ASSERT_THAT(fchown(fd.get(), kUser1Uid, kRootGid), SyscallSucceeds());
  ASSERT_THAT(fstat(fd.get(), &file_stat), SyscallSucceeds());
  EXPECT_EQ((file_stat.st_mode & S_ISUID), 0U);
  fd.reset();
  ASSERT_THAT(unlink(test_suid_file.c_str()), SyscallSucceeds());
}

// Per execve(2): "Linux ignores the set-user-ID and set-group-ID bits on scripts."
TEST_F(SuidTestBase, SuidAndSgidOnScriptAreIgnored) {
  std::string interpreter_path =
      StageCredsBinary("interpreter", S_IRWXU | S_IRGRP | S_IXGRP | S_IROTH | S_IXOTH);
  std::string script_path =
      StageScript("suid_sgid_script", interpreter_path,
                  S_ISUID | S_ISGID | S_IRWXU | S_IRGRP | S_IXGRP | S_IROTH | S_IXOTH);

  ExecCreds creds;
  ASSERT_NO_FATAL_FAILURE(ExecAsUser1AndReadCreds(script_path, &creds));
  EXPECT_EQ(creds.ruid, kUser1Uid);
  EXPECT_EQ(creds.euid, kUser1Uid);
  EXPECT_EQ(creds.suid, kUser1Uid);
  EXPECT_EQ(creds.rgid, kUser1Gid);
  EXPECT_EQ(creds.egid, kUser1Gid);
  EXPECT_EQ(creds.sgid, kUser1Gid);
}

// When executing a `#!` script whose interpreter has SUID/SGID bits set, the
// interpreter's execute bits are checked using caller credentials, and those bits elevate
// effective and saved-set IDs to the interpreter's owner and group (unless the interpreter's mount
// has MS_NOSUID).
TEST_P(SuidTest, SuidAndSgidOnScriptInterpreterAreHonored) {
  // Make the interpreter execute-only (no read bits for group/other) with SUID and SGID set.
  std::string interpreter_path =
      StageCredsBinary("suid_sgid_interpreter", S_ISUID | S_ISGID | S_IXGRP | S_IXOTH);
  std::string script_path =
      StageScript("script", interpreter_path, S_IRWXU | S_IRGRP | S_IXGRP | S_IROTH | S_IXOTH,
                  kUser1Uid, kUser1Gid);

  ExecCreds creds;
  ASSERT_NO_FATAL_FAILURE(ExecAsUser1AndReadCreds(script_path, &creds));
  EXPECT_EQ(creds.ruid, kUser1Uid);
  EXPECT_EQ(creds.rgid, kUser1Gid);
  if (mount_flags() & MS_NOSUID) {
    EXPECT_EQ(creds.euid, kUser1Uid);
    EXPECT_EQ(creds.suid, kUser1Uid);
    EXPECT_EQ(creds.egid, kUser1Gid);
    EXPECT_EQ(creds.sgid, kUser1Gid);
  } else {
    EXPECT_EQ(creds.euid, kRootUid);
    EXPECT_EQ(creds.suid, kRootUid);
    EXPECT_EQ(creds.egid, kRootGid);
    EXPECT_EQ(creds.sgid, kRootGid);
  }
}

TEST_F(SuidTestBase, SuidBinaryWithoutExecPermissionFails) {
  // SUID/SGID binary with no execute bits at all.
  std::string no_exec_binary =
      StageCredsBinary("no_exec_suid_binary", S_ISUID | S_ISGID | S_IRUSR | S_IRGRP | S_IROTH);

  // SUID/SGID binary executable only by root (owner).
  std::string owner_only_binary =
      StageCredsBinary("owner_only_suid_binary", S_ISUID | S_ISGID | S_IRWXU | S_IRGRP | S_IROTH);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&]() {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));

    char *const argv_no_exec[] = {const_cast<char *>(no_exec_binary.c_str()), nullptr};
    EXPECT_THAT(execve(no_exec_binary.c_str(), argv_no_exec, nullptr),
                SyscallFailsWithErrno(EACCES));

    char *const argv_owner_only[] = {const_cast<char *>(owner_only_binary.c_str()), nullptr};
    EXPECT_THAT(execve(owner_only_binary.c_str(), argv_owner_only, nullptr),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(SuidTestBase, SuidScriptWithoutExecPermissionFails) {
  std::string interpreter_path = StageCredsBinary(
      "suid_interpreter", S_ISUID | S_ISGID | S_IRWXU | S_IRGRP | S_IXGRP | S_IROTH | S_IXOTH);

  // Script has SUID/SGID and points to an executable SUID/SGID interpreter, but the script itself
  // is not executable by kUser1Uid.
  std::string script_path = StageScript("non_exec_suid_script", interpreter_path,
                                        S_ISUID | S_ISGID | S_IRWXU | S_IRGRP | S_IROTH);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&]() {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));

    char *const argv[] = {const_cast<char *>(script_path.c_str()), nullptr};
    EXPECT_THAT(execve(script_path.c_str(), argv, nullptr), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Because S_ISUID and S_ISGID on a `#!` script are ignored, executing a SUID-root
// script as an unprivileged user does not grant permission to execute a root-only
// (0700) or non-executable (0444) interpreter.
TEST_F(SuidTestBase, SuidScriptCannotExecInaccessibleInterpreter) {
  std::string non_exec_interp =
      StageCredsBinary("non_exec_interp", S_ISUID | S_ISGID | S_IRUSR | S_IRGRP | S_IROTH);
  std::string root_only_interp = StageCredsBinary("root_only_interp", S_ISUID | S_ISGID | S_IRWXU);

  std::string script_non_exec =
      StageScript("script_non_exec_interp", non_exec_interp,
                  S_ISUID | S_ISGID | S_IRWXU | S_IRGRP | S_IXGRP | S_IROTH | S_IXOTH);
  std::string script_root_only =
      StageScript("script_root_only_interp", root_only_interp,
                  S_ISUID | S_ISGID | S_IRWXU | S_IRGRP | S_IXGRP | S_IROTH | S_IXOTH);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&]() {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));

    char *const argv1[] = {const_cast<char *>(script_non_exec.c_str()), nullptr};
    EXPECT_THAT(execve(script_non_exec.c_str(), argv1, nullptr), SyscallFailsWithErrno(EACCES));

    char *const argv2[] = {const_cast<char *>(script_root_only.c_str()), nullptr};
    EXPECT_THAT(execve(script_root_only.c_str(), argv2, nullptr), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Regression test for https://fxbug.dev/357923861: concurrently changing file
// mode bits between executable (non-SUID/SGID) and non-executable (SUID/SGID)
// during execve() must not elevate the caller's privileges.
TEST_F(SuidTestBase, ChmodRaceCond) {
  std::string suid_binary_path = StageCredsBinary("suid_binary_becomes_root", 0);

  constexpr size_t kTotalExecs = 256;
  std::atomic<bool> stop = false;

  std::thread modifier([&stop, &suid_binary_path] {
    // Transition between a set-user-ID / set-group-ID binary that kUser1Uid:kUser1Gid
    // cannot execute and a plain binary that kUser1Uid:kUser1Gid can execute.
    while (!stop.load(std::memory_order_relaxed)) {
      SAFE_SYSCALL(chmod(suid_binary_path.c_str(), S_ISUID | S_ISGID | S_IXGRP));
      SAFE_SYSCALL(chmod(suid_binary_path.c_str(), S_IXOTH));
    }
  });
  auto stop_modifier = fit::defer([&] {
    stop.store(true, std::memory_order_relaxed);
    modifier.join();
  });

  // Binary will output its credentials to this memfd.
  fbl::unique_fd fd(test_helper::MemFdCreate("creds", O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << std::strerror(errno);

  for (size_t i = 0; i < kTotalExecs; ++i) {
    ASSERT_THAT(ftruncate(fd.get(), 0), SyscallSucceeds());
    ASSERT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceeds());

    pid_t pid = fork();
    if (pid == 0) {
      if (fcntl(kOutputFd, F_GETFD) != -1 || errno != EBADF) {
        _exit(EXIT_FAILURE);
      }
      if (dup2(fd.get(), kOutputFd) == -1) {
        _exit(EXIT_FAILURE);
      }
      if (setgroups(0, nullptr) != 0) {
        _exit(EXIT_FAILURE);
      }
      if (!change_ids(kUser1Uid, kUser1Gid)) {
        _exit(EXIT_FAILURE);
      }

      char *const argv[] = {const_cast<char *>(suid_binary_path.c_str()), nullptr};

      // We either expect this syscall to fail with EACCES or for it to not
      // return.
      int res;
      do {
        res = execve(suid_binary_path.c_str(), argv, nullptr);
      } while (res == -1 && errno == EACCES);
      _exit(EXIT_FAILURE);
    }
    ASSERT_THAT(pid, SyscallSucceeds());

    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceeds());
    ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0) << "status=" << status;

    ExecCreds creds;
    ASSERT_NO_FATAL_FAILURE(ReadExecCreds(fd.get(), &creds));
    EXPECT_EQ(creds.ruid, kUser1Uid) << "iteration " << i;
    EXPECT_EQ(creds.euid, kUser1Uid) << "iteration " << i;
    EXPECT_EQ(creds.suid, kUser1Uid) << "iteration " << i;
    EXPECT_EQ(creds.rgid, kUser1Gid) << "iteration " << i;
    EXPECT_EQ(creds.egid, kUser1Gid) << "iteration " << i;
    EXPECT_EQ(creds.sgid, kUser1Gid) << "iteration " << i;
  }
}

// Regression test for https://fxbug.dev/445688629: calling pidfd_getfd()
// concurrently with a child execve()-ing a set-user-ID root binary that opens a
// root-only file must never duplicate the privileged file descriptor.
TEST_F(SuidTestBase, SuidExecPidFdGetFdRace) {
  constexpr int kSecretFd = 100;
  constexpr int kIterations = 20;
  constexpr char kSecretContent[] = "root-only-secret";

  std::string secret_path = files::JoinPath(temp_dir_.path(), "secret");
  ASSERT_TRUE(files::WriteFile(secret_path, kSecretContent));
  ASSERT_THAT(chown(secret_path.c_str(), kRootUid, kRootGid), SyscallSucceeds());
  ASSERT_THAT(chmod(secret_path.c_str(), S_IRUSR), SyscallSucceeds());

  std::string helper_src = test_helper::GetTestResourcePath("suid_open_file_helper");
  std::string suid_helper = files::JoinPath(temp_dir_.path(), "suid_open_file_helper");
  std::error_code ec;
  ASSERT_TRUE(std::filesystem::copy_file(helper_src, suid_helper, ec)) << ec.message();
  ASSERT_THAT(chown(suid_helper.c_str(), kRootUid, kRootGid), SyscallSucceeds());
  ASSERT_THAT(chmod(suid_helper.c_str(), S_ISUID | S_IRWXU | S_IXOTH), SyscallSucceeds());

  test_helper::ForkHelper attacker_helper;
  attacker_helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUser1Uid, kUser1Gid));
    // Re-enable dumpability after dropping from root so the child starts traceable before execve
    // and only becomes inaccessible once the set-user-ID transition commits.
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 1), SyscallSucceeds());

    // Confirm the unprivileged caller cannot open the root-only file directly.
    EXPECT_THAT(open(secret_path.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));

    std::string secret_fd_str = std::to_string(kSecretFd);
    for (int i = 0; i < kIterations; ++i) {
      test_helper::ScopedPipe ready_pipe;
      test_helper::ScopedPipe exit_pipe;
      test_helper::Rendezvous exec_start = test_helper::MakeRendezvous();

      pid_t child_pid = fork();
      ASSERT_THAT(child_pid, SyscallSucceeds()) << "iteration " << i;
      if (child_pid == 0) {
        if (dup2(ready_pipe.WriteSide().get(), STDOUT_FILENO) < 0 ||
            dup2(exit_pipe.ReadSide().get(), STDIN_FILENO) < 0) {
          _exit(10);
        }
        ready_pipe.ReadSide().reset();
        ready_pipe.WriteSide().reset();
        exit_pipe.ReadSide().reset();
        exit_pipe.WriteSide().reset();
        close(kSecretFd);

        exec_start.poker = {};
        exec_start.holder.hold();
        exec_start.holder = {};
        char *const argv[] = {
            const_cast<char *>(suid_helper.c_str()),
            const_cast<char *>(secret_path.c_str()),
            const_cast<char *>(secret_fd_str.c_str()),
            nullptr,
        };
        execve(suid_helper.c_str(), argv, nullptr);
        _exit(11);
      }

      ready_pipe.WriteSide().reset();
      exit_pipe.ReadSide().reset();
      exec_start.holder = {};

      fbl::unique_fd pidfd(test_helper::PidFdOpen(child_pid, 0));
      ASSERT_TRUE(pidfd.is_valid()) << strerror(errno);

      exec_start.poker.poke();

      pollfd ready_pfd = {.fd = ready_pipe.ReadSide().get(), .events = POLLIN};
      while (true) {
        int dup_fd = test_helper::PidFdGetFd(pidfd.get(), kSecretFd, 0);
        if (dup_fd >= 0) {
          std::string leaked;
          files::ReadFileDescriptorToString(dup_fd, &leaked);
          close(dup_fd);
          ADD_FAILURE() << "pidfd_getfd unexpectedly duplicated secret fd on iteration " << i
                        << " (content: \"" << leaked << "\")";
          break;
        }
        if (errno != EBADF && errno != EPERM && errno != EACCES) {
          ADD_FAILURE() << "unexpected errno " << errno << " (" << strerror(errno)
                        << ") on iteration " << i;
          break;
        }

        int poll_res = HANDLE_EINTR(poll(&ready_pfd, 1, 0));
        ASSERT_THAT(poll_res, SyscallSucceeds());
        if (poll_res > 0) {
          break;
        }
        sched_yield();
      }

      char ready_byte = 0;
      ssize_t nread = HANDLE_EINTR(read(ready_pipe.ReadSide().get(), &ready_byte, 1));
      EXPECT_EQ(nread, 1) << "SUID helper exited before signaling readiness on iteration " << i;
      EXPECT_EQ(ready_byte, 'R') << "iteration " << i;

      // While the SUID child holds `kSecretFd` open, pidfd_getfd must be denied.
      if (nread == 1) {
        int post_exec_fd = test_helper::PidFdGetFd(pidfd.get(), kSecretFd, 0);
        if (post_exec_fd >= 0) {
          close(post_exec_fd);
          ADD_FAILURE() << "pidfd_getfd succeeded after SUID exec on iteration " << i;
        } else {
          EXPECT_TRUE(errno == EPERM || errno == EACCES)
              << "unexpected post-exec errno " << errno << " (" << strerror(errno) << ")";
        }
      }

      exit_pipe.WriteSide().reset();
      int status = 0;
      ASSERT_THAT(HANDLE_EINTR(waitpid(child_pid, &status, 0)), SyscallSucceeds());
      EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
          << "iteration " << i << " status=" << status;
    }
  });
  ASSERT_TRUE(attacker_helper.WaitForChildren());
}

INSTANTIATE_TEST_SUITE_P(SuidTest, SuidTest, ::testing::Values(0, MS_NOSUID));
