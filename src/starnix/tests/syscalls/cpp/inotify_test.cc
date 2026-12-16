// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <signal.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/ptrace.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

TEST(InotifyTest, DeleteWatchedDirWithoutDeleteSelfMaskEmitsIgnored) {
  test_helper::ScopedTempDir temp_dir;
  std::string watched_dir = temp_dir.path() + "/watched";
  ASSERT_EQ(mkdir(watched_dir.c_str(), 0700), 0) << strerror(errno);

  fbl::unique_fd fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  int wd = inotify_add_watch(fd.get(), watched_dir.c_str(), IN_CREATE | IN_DELETE);
  ASSERT_GE(wd, 0) << strerror(errno);

  ASSERT_EQ(rmdir(watched_dir.c_str()), 0) << strerror(errno);

  struct inotify_event event = {};
  ssize_t bytes_read = read(fd.get(), &event, sizeof(event));
  ASSERT_EQ(bytes_read, static_cast<ssize_t>(sizeof(event))) << strerror(errno);
  EXPECT_EQ(event.wd, wd);
  EXPECT_EQ(event.mask, static_cast<uint32_t>(IN_IGNORED));

  // No further events should be queued, and the watch descriptor should already be removed.
  EXPECT_EQ(read(fd.get(), &event, sizeof(event)), -1);
  EXPECT_EQ(errno, EAGAIN);
  EXPECT_EQ(inotify_rm_watch(fd.get(), wd), -1);
  EXPECT_EQ(errno, EINVAL);
}

TEST(InotifyTest, DeleteWatchedDirWithDeleteSelfMaskEmitsDeleteSelfAndIgnored) {
  test_helper::ScopedTempDir temp_dir;
  std::string watched_dir = temp_dir.path() + "/watched";
  ASSERT_EQ(mkdir(watched_dir.c_str(), 0700), 0) << strerror(errno);

  fbl::unique_fd fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  int wd = inotify_add_watch(fd.get(), watched_dir.c_str(), IN_CREATE | IN_DELETE_SELF);
  ASSERT_GE(wd, 0) << strerror(errno);

  ASSERT_EQ(rmdir(watched_dir.c_str()), 0) << strerror(errno);

  struct inotify_event events[2] = {};
  ssize_t bytes_read = read(fd.get(), events, sizeof(events));
  ASSERT_EQ(bytes_read, static_cast<ssize_t>(sizeof(events))) << strerror(errno);
  EXPECT_EQ(events[0].wd, wd);
  EXPECT_EQ(events[0].mask, static_cast<uint32_t>(IN_DELETE_SELF));
  EXPECT_EQ(events[1].wd, wd);
  EXPECT_EQ(events[1].mask, static_cast<uint32_t>(IN_IGNORED));

  EXPECT_EQ(inotify_rm_watch(fd.get(), wd), -1);
  EXPECT_EQ(errno, EINVAL);
}

// Linux queues the child's self-events before the parent's IN_DELETE.
TEST(InotifyTest, DeleteWatchedDirEmitsSelfEventsBeforeParentDelete) {
  test_helper::ScopedTempDir temp_dir;
  std::string watched_dir = temp_dir.path() + "/subdir";
  ASSERT_EQ(mkdir(watched_dir.c_str(), 0700), 0) << strerror(errno);

  fbl::unique_fd fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  int wd_parent = inotify_add_watch(fd.get(), temp_dir.path().c_str(), IN_DELETE);
  ASSERT_GE(wd_parent, 0) << strerror(errno);
  int wd_child = inotify_add_watch(fd.get(), watched_dir.c_str(), IN_DELETE_SELF);
  ASSERT_GE(wd_child, 0) << strerror(errno);

  ASSERT_EQ(rmdir(watched_dir.c_str()), 0) << strerror(errno);

  alignas(struct inotify_event) char buf[4096] = {};
  ssize_t bytes_read = read(fd.get(), buf, sizeof(buf));
  ASSERT_GE(bytes_read, static_cast<ssize_t>(3 * sizeof(struct inotify_event))) << strerror(errno);

  size_t offset = 0;
  auto* ev0 = reinterpret_cast<struct inotify_event*>(buf + offset);
  EXPECT_EQ(ev0->wd, wd_child);
  EXPECT_EQ(ev0->mask, static_cast<uint32_t>(IN_DELETE_SELF));
  offset += sizeof(struct inotify_event) + ev0->len;
  ASSERT_LE(offset + sizeof(struct inotify_event), static_cast<size_t>(bytes_read));

  auto* ev1 = reinterpret_cast<struct inotify_event*>(buf + offset);
  EXPECT_EQ(ev1->wd, wd_child);
  EXPECT_EQ(ev1->mask, static_cast<uint32_t>(IN_IGNORED));
  offset += sizeof(struct inotify_event) + ev1->len;
  ASSERT_LE(offset + sizeof(struct inotify_event), static_cast<size_t>(bytes_read));

  auto* ev2 = reinterpret_cast<struct inotify_event*>(buf + offset);
  EXPECT_EQ(ev2->wd, wd_parent);
  EXPECT_EQ(ev2->mask, static_cast<uint32_t>(IN_DELETE | IN_ISDIR));
  ASSERT_GT(ev2->len, 0u);
  ASSERT_LE(offset + sizeof(struct inotify_event) + ev2->len, static_cast<size_t>(bytes_read));
  ASSERT_LT(strnlen(ev2->name, ev2->len), ev2->len);
  EXPECT_STREQ(ev2->name, "subdir");
  offset += sizeof(struct inotify_event) + ev2->len;

  EXPECT_EQ(offset, static_cast<size_t>(bytes_read));
}

// Linux emits IN_DELETE_SELF from fsnotify_inoderemove(), which runs only once the inode has no
// links left, so unlinking one of several hard links reports just the link count change and leaves
// the watch in place until the final link is removed.
void CheckHardLinkUnlinkOrder(bool watch_first) {
  test_helper::ScopedTempDir temp_dir;
  std::string first = temp_dir.path() + "/first";
  std::string second = temp_dir.path() + "/second";

  fbl::unique_fd created(open(first.c_str(), O_CREAT | O_RDWR, 0600));
  ASSERT_TRUE(created.is_valid()) << strerror(errno);
  created.reset();
  ASSERT_EQ(link(first.c_str(), second.c_str()), 0) << strerror(errno);

  fbl::unique_fd fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  const std::string& watched = watch_first ? first : second;
  int wd = inotify_add_watch(fd.get(), watched.c_str(), IN_ATTRIB | IN_DELETE_SELF);
  ASSERT_GE(wd, 0) << strerror(errno);

  ASSERT_EQ(unlink(first.c_str()), 0) << strerror(errno);

  struct inotify_event event = {};
  ASSERT_EQ(read(fd.get(), &event, sizeof(event)), static_cast<ssize_t>(sizeof(event)))
      << strerror(errno);
  EXPECT_EQ(event.wd, wd);
  EXPECT_EQ(event.mask, static_cast<uint32_t>(IN_ATTRIB));
  EXPECT_EQ(read(fd.get(), &event, sizeof(event)), -1);
  EXPECT_EQ(errno, EAGAIN);

  // Unlinking the remaining link destroys the inode and emits IN_ATTRIB, IN_DELETE_SELF, and
  // IN_IGNORED.
  ASSERT_EQ(unlink(second.c_str()), 0) << strerror(errno);

  struct inotify_event final_events[3] = {};
  ASSERT_EQ(read(fd.get(), final_events, sizeof(final_events)),
            static_cast<ssize_t>(sizeof(final_events)))
      << strerror(errno);
  EXPECT_EQ(final_events[0].wd, wd);
  EXPECT_EQ(final_events[0].mask, static_cast<uint32_t>(IN_ATTRIB));
  EXPECT_EQ(final_events[1].wd, wd);
  EXPECT_EQ(final_events[1].mask, static_cast<uint32_t>(IN_DELETE_SELF));
  EXPECT_EQ(final_events[2].wd, wd);
  EXPECT_EQ(final_events[2].mask, static_cast<uint32_t>(IN_IGNORED));

  EXPECT_EQ(inotify_rm_watch(fd.get(), wd), -1);
  EXPECT_EQ(errno, EINVAL);
}

TEST(InotifyTest, UnlinkOneOfTwoHardLinksDoesNotEmitDeleteSelf) {
  ASSERT_NO_FATAL_FAILURE(CheckHardLinkUnlinkOrder(/*watch_first=*/false));
}

// TODO(https://fxbug.dev/565365826): Unlinking the watched link first currently pins its
// `DirEntryHandle` in `InotifyState::watches`, preventing `DELETE_SELF` when the surviving link is
// unlinked.
TEST(InotifyTest, UnlinkWatchedHardLinkFirstEmitsDeleteSelfOnLastUnlink) {
  ASSERT_NO_FATAL_FAILURE(CheckHardLinkUnlinkOrder(/*watch_first=*/true));
}

TEST(InotifyTest, AddWatchRequiresReadPermission) {
  test_helper::ScopedTempDir temp_dir;
  std::string watched_file = temp_dir.path() + "/file";
  std::string watched_dir = temp_dir.path() + "/dir";

  fbl::unique_fd created(open(watched_file.c_str(), O_CREAT | O_WRONLY, 0200));
  ASSERT_TRUE(created.is_valid()) << strerror(errno);
  created.reset();
  ASSERT_EQ(chmod(watched_file.c_str(), 0200), 0) << strerror(errno);

  ASSERT_EQ(mkdir(watched_dir.c_str(), 0300), 0) << strerror(errno);
  ASSERT_EQ(chmod(watched_dir.c_str(), 0300), 0) << strerror(errno);

  if (test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE) ||
      test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH)) {
    fbl::unique_fd fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    int file_wd = inotify_add_watch(fd.get(), watched_file.c_str(), IN_MODIFY);
    EXPECT_GE(file_wd, 0) << strerror(errno);
    EXPECT_EQ(inotify_rm_watch(fd.get(), file_wd), 0) << strerror(errno);

    int dir_wd = inotify_add_watch(fd.get(), watched_dir.c_str(), IN_CREATE);
    EXPECT_GE(dir_wd, 0) << strerror(errno);
    EXPECT_EQ(inotify_rm_watch(fd.get(), dir_wd), 0) << strerror(errno);
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);

    fbl::unique_fd fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_EQ(inotify_add_watch(fd.get(), watched_file.c_str(), IN_MODIFY), -1);
    EXPECT_EQ(errno, EACCES);

    EXPECT_EQ(inotify_add_watch(fd.get(), watched_dir.c_str(), IN_CREATE), -1);
    EXPECT_EQ(errno, EACCES);

    ASSERT_EQ(chmod(watched_file.c_str(), 0400), 0) << strerror(errno);
    int file_wd = inotify_add_watch(fd.get(), watched_file.c_str(), IN_MODIFY);
    EXPECT_GE(file_wd, 0) << strerror(errno);

    ASSERT_EQ(chmod(watched_dir.c_str(), 0500), 0) << strerror(errno);
    int dir_wd = inotify_add_watch(fd.get(), watched_dir.c_str(), IN_CREATE);
    EXPECT_GE(dir_wd, 0) << strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// Verifies that opening an actively executing binary with `O_TRUNC` fails with `ETXTBSY` without
// truncating: `O_WRONLY | O_TRUNC` fails before opening (emitting no inotify events), while
// `O_RDONLY | O_TRUNC` opens read-only before truncation fails (emitting `IN_OPEN` and
// `IN_CLOSE_NOWRITE`, with no `IN_MODIFY`).
TEST(InotifyTest, OpenExecutingBinaryWithTruncReturnsEtxtbsy) {
  test_helper::ScopedTempDir temp_dir;
  std::string exec_path = temp_dir.path() + "/exec_target";
  std::string exe_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/exe", &exe_contents));
  ASSERT_TRUE(files::WriteFile(exec_path, exe_contents));
  ASSERT_THAT(chmod(exec_path.c_str(), 0755), SyscallSucceeds());

  struct stat initial_st{};
  ASSERT_THAT(stat(exec_path.c_str(), &initial_st), SyscallSucceeds());
  ASSERT_GT(initial_st.st_size, 0);

  pid_t child_pid = fork();
  ASSERT_GE(child_pid, 0) << strerror(errno);
  if (child_pid == 0) {
    if (ptrace(PTRACE_TRACEME, 0, nullptr, nullptr) != 0) {
      _exit(1);
    }
    raise(SIGSTOP);
    char* const argv[] = {
        const_cast<char*>(exec_path.c_str()),
        const_cast<char*>("--gtest_filter=None"),
        nullptr,
    };
    char* const envp[] = {nullptr};
    execve(exec_path.c_str(), argv, envp);
    _exit(127);
  }
  bool child_reaped = false;
  auto cleanup_child = fit::defer([child_pid, &child_reaped] {
    if (!child_reaped) {
      kill(child_pid, SIGKILL);
      int status = 0;
      HANDLE_EINTR(waitpid(child_pid, &status, 0));
    }
  });

  int status = 0;
  ASSERT_EQ(HANDLE_EINTR(waitpid(child_pid, &status, 0)), child_pid) << strerror(errno);
  if (WIFEXITED(status) || WIFSIGNALED(status)) {
    child_reaped = true;
  }
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << "status=" << status;
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, nullptr), SyscallSucceeds());
  ASSERT_EQ(HANDLE_EINTR(waitpid(child_pid, &status, 0)), child_pid) << strerror(errno);
  if (WIFEXITED(status) || WIFSIGNALED(status)) {
    child_reaped = true;
  }
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP) << "status=" << status;

  fbl::unique_fd inotify_fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
  ASSERT_THAT(inotify_fd.get(), SyscallSucceeds());
  int wd = inotify_add_watch(inotify_fd.get(), exec_path.c_str(),
                             IN_OPEN | IN_MODIFY | IN_CLOSE_WRITE | IN_CLOSE_NOWRITE);
  ASSERT_GE(wd, 0) << strerror(errno);

  // Writable open with `O_TRUNC` fails with `ETXTBSY` before opening, emitting no inotify events.
  EXPECT_THAT(open(exec_path.c_str(), O_WRONLY | O_TRUNC), SyscallFailsWithErrno(ETXTBSY));
  struct inotify_event event{};
  EXPECT_THAT(read(inotify_fd.get(), &event, sizeof(event)), SyscallFailsWithErrno(EAGAIN));

  // Read-only open with `O_TRUNC` fails with `ETXTBSY` during deferred truncation after open,
  // emitting `IN_OPEN` and `IN_CLOSE_NOWRITE` without `IN_MODIFY`.
  EXPECT_THAT(open(exec_path.c_str(), O_RDONLY | O_TRUNC), SyscallFailsWithErrno(ETXTBSY));
  struct inotify_event events[2] = {};
  ASSERT_THAT(read(inotify_fd.get(), events, sizeof(events)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(events))));
  EXPECT_EQ(events[0].wd, wd);
  EXPECT_EQ(events[0].mask, static_cast<uint32_t>(IN_OPEN));
  EXPECT_EQ(events[1].wd, wd);
  EXPECT_EQ(events[1].mask, static_cast<uint32_t>(IN_CLOSE_NOWRITE));
  EXPECT_THAT(read(inotify_fd.get(), &event, sizeof(event)), SyscallFailsWithErrno(EAGAIN));

  struct stat after_st{};
  ASSERT_THAT(stat(exec_path.c_str(), &after_st), SyscallSucceeds());
  EXPECT_EQ(after_st.st_size, initial_st.st_size);
}

}  // namespace
