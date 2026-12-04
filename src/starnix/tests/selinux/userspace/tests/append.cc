// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <stdlib.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <unistd.h>

#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

TEST(AppendTest, DontRequireGetattrForAppend) {
  fbl::unique_fd fd =
      OpenTmpFileWithLabel("test_u:object_r:test_append_file_t:s0", O_APPEND | O_WRONLY);
  ASSERT_TRUE(fd.is_valid()) << errno;

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_write_t:s0", [&] {
    char message[] = "abcdef";
    EXPECT_THAT(write(fd.get(), message, sizeof(message)),
                SyscallSucceedsWithValue(sizeof(message)));
  }));
}

TEST(AppendTest, DontRequireGetattrForSeek) {
  fbl::unique_fd fd = OpenTmpFileWithLabel("test_u:object_r:test_append_file_t:s0", O_WRONLY);
  ASSERT_TRUE(fd.is_valid()) << errno;

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_append_t:s0", [&] {
    EXPECT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceeds());
  }));
}

// Verifies that a task with only 'append' rights to a file can still write to it
// after the O_APPEND flag has been cleared by a peer, provided the restricted task
// was the one that originally opened the file descriptor.
//
// This behavior is a consequence of SELinux bypassing repeat file permission
// checks on an established file descriptor when the calling task's security
// context, the file's security context, and the loaded policy have not changed
// since open().
TEST(AppendTest, WriteAllowedAfterOAppendClearedByPeer) {
  auto temp_file = ScopedTempFDWithLabel("test_u:object_r:test_append_file_t:s0");
  ASSERT_TRUE(temp_file.is_valid());

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_write_t:s0", [&] {
    // Open the file with O_APPEND as required by our restricted rights.
    fbl::unique_fd fd(open(temp_file.name().c_str(), O_APPEND | O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    // Initial write with O_APPEND should succeed.
    char message1[] = "append1";
    EXPECT_THAT(write(fd.get(), message1, sizeof(message1)),
                SyscallSucceedsWithValue(sizeof(message1)));

    // Fork Task B to clear O_APPEND.
    test_helper::ForkHelper fork_helper;
    RunInForkedProcessWithLabel(fork_helper, "test_u:test_r:test_append_t:s0", [&] {
      int flags = fcntl(fd.get(), F_GETFL);
      ASSERT_THAT(flags, SyscallSucceeds());
      EXPECT_THAT(fcntl(fd.get(), F_SETFL, flags & ~O_APPEND), SyscallSucceeds());
    });

    EXPECT_TRUE(fork_helper.WaitForChildren());

    // The write still succeeds because the calling task is the opener of the FD,
    // and neither the task context, file label, nor policy has changed.
    char message2[] = "write2";
    EXPECT_THAT(write(fd.get(), message2, sizeof(message2)),
                SyscallSucceedsWithValue(sizeof(message2)));
  }));
}

// Verifies that a task with 'write' (but not 'append') rights that opens a
// file O_WRONLY can set O_APPEND via fcntl(F_SETFL) and continue writing,
// because neither fcntl(F_SETFL, O_APPEND) nor subsequent writes by the opener
// re-check 'append' permission once open() has succeeded.
TEST(AppendTest, WriteAllowedAfterOAppendSetByOpenerWithoutAppend) {
  auto temp_file = ScopedTempFDWithLabel("test_u:object_r:test_append_file_t:s0");
  ASSERT_TRUE(temp_file.is_valid());

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_append_t:s0", [&] {
    fbl::unique_fd fd(open(temp_file.name().c_str(), O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    int flags = fcntl(fd.get(), F_GETFL);
    ASSERT_THAT(flags, SyscallSucceeds());
    EXPECT_THAT(fcntl(fd.get(), F_SETFL, flags | O_APPEND), SyscallSucceeds());

    char message[] = "append_via_write_opener";
    EXPECT_THAT(write(fd.get(), message, sizeof(message)),
                SyscallSucceedsWithValue(sizeof(message)));
  }));
}

// Verifies that when a file is opened in permissive mode without the required
// permission for its open flags, subsequent writes by the opening task after
// switching to enforcing mode still succeed because setenforce(1) does not
// invalidate the file's cached open state.
TEST(AppendTest, WriteAllowedAfterPermissiveOpenAndSetEnforce) {
  auto temp_file = ScopedTempFDWithLabel("test_u:object_r:test_append_file_t:s0");
  ASSERT_TRUE(temp_file.is_valid());

  auto permissive = ScopedEnforcement::SetPermissive();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_write_t:s0", [&] {
    // Opening O_WRONLY (without O_APPEND) requires 'write', which this domain
    // lacks, but succeeds in permissive mode.
    fbl::unique_fd fd(open(temp_file.name().c_str(), O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    auto enforce = ScopedEnforcement::SetEnforcing();

    char message[] = "write_after_setenforce";
    EXPECT_THAT(write(fd.get(), message, sizeof(message)),
                SyscallSucceedsWithValue(sizeof(message)));
  }));
}

// Verifies that a domain with `append` (but not `write`) cannot truncate a file via `ftruncate()`,
// even on a file descriptor it opened itself with `O_WRONLY | O_APPEND`.
TEST(AppendTest, FtruncateDeniedWithoutWrite) {
  auto temp_file = ScopedTempFDWithLabel("test_u:object_r:test_append_file_t:s0");
  ASSERT_TRUE(temp_file.is_valid());
  constexpr char kInitial[] = "initial";
  ASSERT_THAT(write(temp_file.fd(), kInitial, sizeof(kInitial) - 1),
              SyscallSucceedsWithValue(sizeof(kInitial) - 1));

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_write_t:s0", [&] {
    fbl::unique_fd fd(open(temp_file.name().c_str(), O_WRONLY | O_APPEND));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    EXPECT_THAT(ftruncate(fd.get(), 0), SyscallFailsWithErrno(EACCES));
  }));

  std::string content;
  ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &content));
  EXPECT_EQ(content, kInitial);
}

// Verifies that a domain with `write` (and without `setattr`) can truncate a file opened with
// `O_WRONLY | O_APPEND`.
TEST(AppendTest, FtruncateAllowedWithWriteOnAppendFd) {
  auto temp_file = ScopedTempFDWithLabel("test_u:object_r:test_append_file_t:s0");
  ASSERT_TRUE(temp_file.is_valid());
  constexpr char kInitial[] = "initial";
  ASSERT_THAT(write(temp_file.fd(), kInitial, sizeof(kInitial) - 1),
              SyscallSucceedsWithValue(sizeof(kInitial) - 1));

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_t:s0", [&] {
    fbl::unique_fd fd(open(temp_file.name().c_str(), O_WRONLY | O_APPEND));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    EXPECT_THAT(ftruncate(fd.get(), 0), SyscallSucceeds());
  }));

  struct stat st{};
  ASSERT_THAT(fstat(temp_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 0);
}

// Verifies that a domain with `append` (but not `write`) is denied
// `open(O_WRONLY | O_APPEND | O_TRUNC)` without truncating or modifying the file.
TEST(AppendTest, OpenAppendTruncDeniedWithoutWrite) {
  auto temp_file = ScopedTempFDWithLabel("test_u:object_r:test_append_file_t:s0");
  ASSERT_TRUE(temp_file.is_valid());
  constexpr char kInitial[] = "initial";
  ASSERT_THAT(write(temp_file.fd(), kInitial, sizeof(kInitial) - 1),
              SyscallSucceedsWithValue(sizeof(kInitial) - 1));

  fbl::unique_fd inotify_fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_THAT(inotify_fd.get(), SyscallSucceeds());
  int wd = inotify_add_watch(inotify_fd.get(), temp_file.name().c_str(),
                             IN_OPEN | IN_MODIFY | IN_CLOSE_WRITE | IN_CLOSE_NOWRITE);
  ASSERT_GE(wd, 0) << strerror(errno);

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_write_t:s0", [&] {
    EXPECT_THAT(open(temp_file.name().c_str(), O_WRONLY | O_APPEND | O_TRUNC),
                SyscallFailsWithErrno(EACCES));
  }));

  // `open()` succeeds for `O_WRONLY | O_APPEND`, then deferred `O_TRUNC` is denied before
  // modifying the file and closes the handle, emitting `IN_OPEN` and `IN_CLOSE_WRITE` only.
  struct inotify_event events[2] = {};
  ASSERT_THAT(read(inotify_fd.get(), events, sizeof(events)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(events))));
  EXPECT_EQ(events[0].wd, wd);
  EXPECT_EQ(events[0].mask, static_cast<uint32_t>(IN_OPEN));
  EXPECT_EQ(events[1].wd, wd);
  EXPECT_EQ(events[1].mask, static_cast<uint32_t>(IN_CLOSE_WRITE));
  struct inotify_event extra{};
  EXPECT_THAT(read(inotify_fd.get(), &extra, sizeof(extra)), SyscallFailsWithErrno(EAGAIN));

  std::string content;
  ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &content));
  EXPECT_EQ(content, kInitial);
}

// Verifies that a domain with `write` (but not `append`) is denied
// `open(O_WRONLY | O_APPEND | O_TRUNC)` before opening or modifying the file.
TEST(AppendTest, OpenAppendTruncDeniedWithoutAppend) {
  auto temp_file = ScopedTempFDWithLabel("test_u:object_r:test_append_file_t:s0");
  ASSERT_TRUE(temp_file.is_valid());
  constexpr char kInitial[] = "initial";
  ASSERT_THAT(write(temp_file.fd(), kInitial, sizeof(kInitial) - 1),
              SyscallSucceedsWithValue(sizeof(kInitial) - 1));

  fbl::unique_fd inotify_fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_THAT(inotify_fd.get(), SyscallSucceeds());
  ASSERT_THAT(inotify_add_watch(inotify_fd.get(), temp_file.name().c_str(),
                                IN_OPEN | IN_MODIFY | IN_CLOSE_WRITE | IN_CLOSE_NOWRITE),
              SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_append_no_append_t:s0", [&] {
    EXPECT_THAT(open(temp_file.name().c_str(), O_WRONLY | O_APPEND | O_TRUNC),
                SyscallFailsWithErrno(EACCES));
  }));

  struct inotify_event event{};
  EXPECT_THAT(read(inotify_fd.get(), &event, sizeof(event)), SyscallFailsWithErrno(EAGAIN));

  std::string content;
  ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &content));
  EXPECT_EQ(content, kInitial);
}

}  // namespace

extern std::string GetTestPolicyName() { return "append_policy"; }
