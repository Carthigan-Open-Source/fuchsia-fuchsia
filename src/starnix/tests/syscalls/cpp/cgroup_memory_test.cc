// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <sys/epoll.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <unistd.h>

#include <cerrno>
#include <cstdint>
#include <cstring>
#include <iterator>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/cgroup_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr char kMemoryStatFile[] = "memory.stat";
constexpr char kMemoryReclaimFile[] = "memory.reclaim";
constexpr char kMemoryCurrentFile[] = "memory.current";
constexpr char kMemoryPeakFile[] = "memory.peak";
constexpr char kMemoryMinFile[] = "memory.min";
constexpr char kMemoryLowFile[] = "memory.low";
constexpr char kMemoryHighFile[] = "memory.high";
constexpr char kMemoryMaxFile[] = "memory.max";
constexpr char kMemoryOomGroupFile[] = "memory.oom.group";
constexpr char kMemoryEventsFile[] = "memory.events";
constexpr char kMemoryEventsLocalFile[] = "memory.events.local";
constexpr char kMemorySwapCurrentFile[] = "memory.swap.current";
constexpr char kMemorySwapPeakFile[] = "memory.swap.peak";
constexpr char kMemorySwapHighFile[] = "memory.swap.high";
constexpr char kMemorySwapMaxFile[] = "memory.swap.max";
constexpr char kMemorySwapEventsFile[] = "memory.swap.events";

constexpr const char* kRootMemoryFiles[] = {
    kMemoryStatFile,
    kMemoryReclaimFile,
};

constexpr const char* kNonRootOnlyMemoryFiles[] = {
    kMemoryCurrentFile,     kMemoryPeakFile,        kMemoryMinFile,      kMemoryLowFile,
    kMemoryHighFile,        kMemoryMaxFile,         kMemoryOomGroupFile, kMemoryEventsFile,
    kMemoryEventsLocalFile, kMemorySwapCurrentFile, kMemorySwapPeakFile, kMemorySwapHighFile,
    kMemorySwapMaxFile,     kMemorySwapEventsFile,
};

std::vector<const char*> AllMemoryFiles() {
  std::vector<const char*> files(std::begin(kRootMemoryFiles), std::end(kRootMemoryFiles));
  files.insert(files.end(), std::begin(kNonRootOnlyMemoryFiles), std::end(kNonRootOnlyMemoryFiles));
  return files;
}

class CgroupMemoryTest : public CgroupTestBase {
 protected:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(CgroupTestBase::SetUp());
    if (IsSkipped()) {
      return;
    }
    ASSERT_TRUE(EnableRootController("memory"));
  }

  // Writes `input` followed by a newline at offset 0 of `fd`, reads back from offset 0, and
  // returns the result with its trailing newline stripped.
  static std::string WriteAndRead(int fd, std::string_view input) {
    SCOPED_TRACE(input);
    std::string payload(input);
    payload.push_back('\n');
    EXPECT_THAT(pwrite(fd, payload.c_str(), payload.size(), 0),
                SyscallSucceedsWithValue(static_cast<ssize_t>(payload.size())));
    char buf[64] = {};
    ssize_t n = SAFE_SYSCALL(pread(fd, buf, sizeof(buf) - 1, 0));
    std::string result(buf, static_cast<size_t>(n));
    if (n > 0) {
      EXPECT_TRUE(result.ends_with('\n')) << result;
      if (result.ends_with('\n')) {
        result.pop_back();
      }
    }
    return result;
  }
};

TEST_F(CgroupMemoryTest, PresenceAndHierarchyIsolation) {
  std::string parent_path = root_path() + "/mem_presence_parent";
  std::string child_path = parent_path + "/child";
  ASSERT_TRUE(CreateCgroup(parent_path));

  const std::vector<const char*> memory_files = AllMemoryFiles();

  // Root exposes only the memory interface files allowed on root (not per-cgroup limits/events).
  struct stat st;
  for (const char* name : kRootMemoryFiles) {
    EXPECT_THAT(stat((root_path() + "/" + name).c_str(), &st), SyscallSucceeds()) << name;
  }
  for (const char* name : kNonRootOnlyMemoryFiles) {
    EXPECT_THAT(stat((root_path() + "/" + name).c_str(), &st), SyscallFailsWithErrno(ENOENT))
        << name;
  }

  ASSERT_TRUE(CreateCgroup(child_path));

  // Parent has +memory from root, but child does not until parent enables +memory.
  auto child_entries = test_helper::ListDirectory(child_path.c_str());
  ASSERT_THAT(child_entries, SyscallResultIsOk());
  for (const char* name : memory_files) {
    EXPECT_THAT(stat((parent_path + "/" + name).c_str(), &st), SyscallSucceeds()) << name;
    EXPECT_THAT(stat((child_path + "/" + name).c_str(), &st), SyscallFailsWithErrno(ENOENT))
        << name;
    EXPECT_FALSE(child_entries->contains(name)) << name;
  }

  // Enable +memory on parent's subtree_control.
  ASSERT_TRUE(WriteSubtreeControl(parent_path, "+memory"));

  child_entries = test_helper::ListDirectory(child_path.c_str());
  ASSERT_THAT(child_entries, SyscallResultIsOk());
  for (const char* name : memory_files) {
    EXPECT_THAT(stat((child_path + "/" + name).c_str(), &st), SyscallSucceeds()) << name;
    EXPECT_TRUE(child_entries->contains(name)) << name;
  }

  // Disable -memory on parent's subtree_control; child loses memory.* files while parent keeps its
  // own.
  ASSERT_TRUE(WriteSubtreeControl(parent_path, "-memory"));
  child_entries = test_helper::ListDirectory(child_path.c_str());
  ASSERT_THAT(child_entries, SyscallResultIsOk());
  for (const char* name : memory_files) {
    EXPECT_THAT(stat((parent_path + "/" + name).c_str(), &st), SyscallSucceeds()) << name;
    EXPECT_THAT(stat((child_path + "/" + name).c_str(), &st), SyscallFailsWithErrno(ENOENT))
        << name;
    EXPECT_FALSE(child_entries->contains(name)) << name;
  }
}

TEST_F(CgroupMemoryTest, OwnershipFollowsSubtreeControlWriter) {
  std::string parent_path = root_path() + "/mem_owner_parent";
  std::string child_path = parent_path + "/child";
  ASSERT_TRUE(CreateCgroup(parent_path));
  ASSERT_TRUE(CreateCgroup(child_path));

  constexpr uid_t kChildDirUid = 2000;
  constexpr gid_t kChildDirGid = 2001;
  constexpr uid_t kWriterUid = 1000;
  constexpr gid_t kWriterGid = 1001;

  // Ensure parent_path is traversable regardless of ambient umask, keep parent's
  // cgroup.subtree_control owned by 0:0 (mode 0666), and chown child directory to 2000:2001.
  ASSERT_THAT(chmod(parent_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(chown(child_path.c_str(), kChildDirUid, kChildDirGid), SyscallSucceeds());
  std::string parent_subtree = parent_path + "/" + kSubtreeControlFile;
  ASSERT_THAT(chmod(parent_subtree.c_str(), 0666), SyscallSucceeds());

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.RunInForkedProcess([parent_path] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kWriterUid, kWriterGid));
    ASSERT_TRUE(WriteSubtreeControl(parent_path, "+memory"));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());

  // Newly created memory.* files must be owned by the +memory writer (1000:1001), not by
  // cgroup.subtree_control's owner (0:0) or the child directory's owner (2000:2001).
  for (const char* name : AllMemoryFiles()) {
    EXPECT_THAT(child_path + "/" + name, HasUidAndGid(kWriterUid, kWriterGid)) << name;
  }
}

TEST_F(CgroupMemoryTest, PermissionsChownAndChmod) {
  std::string cgroup_path = root_path() + "/mem_perms";
  ASSERT_TRUE(CreateCgroup(cgroup_path));

  std::string events_path = cgroup_path + "/" + kMemoryEventsFile;
  std::string reclaim_path = cgroup_path + "/" + kMemoryReclaimFile;

  struct stat initial_st;
  ASSERT_THAT(stat(events_path.c_str(), &initial_st), SyscallSucceeds());
  EXPECT_EQ(initial_st.st_mode & 0777u, 0444u);
  ASSERT_THAT(stat(reclaim_path.c_str(), &initial_st), SyscallSucceeds());
  EXPECT_EQ(initial_st.st_mode & 0777u, 0200u);

  // Verify chown and chmod 0775 persist across subsequent stat lookups.
  ASSERT_THAT(chown(events_path.c_str(), 1000, 1001), SyscallSucceeds());
  ASSERT_THAT(chmod(events_path.c_str(), 0775), SyscallSucceeds());

  struct stat st;
  ASSERT_THAT(stat(events_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_uid, 1000u);
  EXPECT_EQ(st.st_gid, 1001u);
  EXPECT_EQ(st.st_mode & 0777u, 0775u);
}

TEST_F(CgroupMemoryTest, DeactivationRevokesFdsAndReactivationResets) {
  std::string parent_path = root_path() + "/mem_deact_parent";
  std::string child_path = parent_path + "/child";
  ASSERT_TRUE(CreateCgroup(parent_path));
  ASSERT_TRUE(WriteSubtreeControl(parent_path, "+memory"));
  ASSERT_TRUE(CreateCgroup(child_path));

  std::string events_path = child_path + "/" + kMemoryEventsFile;
  std::string high_path = child_path + "/" + kMemoryHighFile;

  struct stat old_high_st;
  ASSERT_THAT(stat(high_path.c_str(), &old_high_st), SyscallSucceeds());
  ASSERT_THAT(chown(high_path.c_str(), 1000, 1001), SyscallSucceeds());
  ASSERT_THAT(chmod(high_path.c_str(), 0600), SyscallSucceeds());

  const int64_t page_size = sysconf(_SC_PAGESIZE);
  ASSERT_GT(page_size, 0);
  std::string one_page = std::to_string(page_size) + "\n";

  fbl::unique_fd events_fd(open(events_path.c_str(), O_RDONLY));
  ASSERT_TRUE(events_fd.is_valid()) << strerror(errno);
  fbl::unique_fd high_fd(open(high_path.c_str(), O_RDWR));
  ASSERT_TRUE(high_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(write(high_fd.get(), one_page.c_str(), one_page.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(one_page.size())));
  EXPECT_EQ(ReadFile(high_path), one_page);

  // Deactivate -memory: open FDs must fail with ENODEV.
  ASSERT_TRUE(WriteSubtreeControl(parent_path, "-memory"));

  char buf[128];
  EXPECT_THAT(pread(events_fd.get(), buf, sizeof(buf), 0), SyscallFailsWithErrno(ENODEV));
  EXPECT_THAT(pread(high_fd.get(), buf, sizeof(buf), 0), SyscallFailsWithErrno(ENODEV));
  EXPECT_THAT(pwrite(high_fd.get(), one_page.c_str(), one_page.size(), 0),
              SyscallFailsWithErrno(ENODEV));

  // fstat on the open FD still succeeds with its original metadata, while path lookups fail with
  // ENOENT even with the old FDs still open.
  struct stat fd_st = {};
  ASSERT_THAT(fstat(high_fd.get(), &fd_st), SyscallSucceeds());
  EXPECT_EQ(fd_st.st_ino, old_high_st.st_ino);
  EXPECT_EQ(fd_st.st_uid, 1000u);
  EXPECT_EQ(fd_st.st_gid, 1001u);
  EXPECT_EQ(fd_st.st_mode & 0777u, 0600u);
  struct stat missing_st;
  EXPECT_THAT(stat(high_path.c_str(), &missing_st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(stat(events_path.c_str(), &missing_st), SyscallFailsWithErrno(ENOENT));

  // Re-activate +memory: old FDs remain ENODEV, new files have new inode, 0:0 owner, 0644, "max\n".
  ASSERT_TRUE(WriteSubtreeControl(parent_path, "+memory"));

  EXPECT_THAT(pread(events_fd.get(), buf, sizeof(buf), 0), SyscallFailsWithErrno(ENODEV));
  EXPECT_THAT(pread(high_fd.get(), buf, sizeof(buf), 0), SyscallFailsWithErrno(ENODEV));
  EXPECT_THAT(pwrite(high_fd.get(), one_page.c_str(), one_page.size(), 0),
              SyscallFailsWithErrno(ENODEV));

  struct stat new_high_st;
  ASSERT_THAT(stat(high_path.c_str(), &new_high_st), SyscallSucceeds());
  EXPECT_NE(new_high_st.st_ino, old_high_st.st_ino);
  EXPECT_EQ(new_high_st.st_uid, 0u);
  EXPECT_EQ(new_high_st.st_gid, 0u);
  EXPECT_EQ(new_high_st.st_mode & 0777u, 0644u);
  EXPECT_EQ(ReadFile(high_path), "max\n");
}

TEST_F(CgroupMemoryTest, DefaultValues) {
  std::string cgroup_path = root_path() + "/mem_defaults";
  ASSERT_TRUE(CreateCgroup(cgroup_path));

  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemoryCurrentFile), "0\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemoryPeakFile), "0\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemorySwapCurrentFile), "0\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemorySwapPeakFile), "0\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemorySwapEventsFile), "high 0\nmax 0\nfail 0\n");
  EXPECT_FALSE(ReadFile(cgroup_path + "/" + kMemoryStatFile).empty());

  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemoryMinFile), "0\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemoryLowFile), "0\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemoryHighFile), "max\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemoryMaxFile), "max\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemorySwapHighFile), "max\n");
  EXPECT_EQ(ReadFile(cgroup_path + "/" + kMemorySwapMaxFile), "max\n");
}

TEST_F(CgroupMemoryTest, LimitsParsingAndRounding) {
  std::string cgroup_path = root_path() + "/mem_limits";
  ASSERT_TRUE(CreateCgroup(cgroup_path));

  const int64_t page_size = sysconf(_SC_PAGESIZE);
  ASSERT_GT(page_size, 0);

  std::string high_path = cgroup_path + "/" + kMemoryHighFile;
  fbl::unique_fd fd(open(high_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  // Floor to PAGE_SIZE.
  EXPECT_EQ(WriteAndRead(fd.get(), std::to_string(page_size + 123)), std::to_string(page_size));
  EXPECT_EQ(WriteAndRead(fd.get(), std::to_string(page_size - 1)), "0");

  // Suffixes K/M/G.
  EXPECT_EQ(WriteAndRead(fd.get(), "64K"), std::to_string(64ULL * 1024));
  EXPECT_EQ(WriteAndRead(fd.get(), "2m"), std::to_string(2ULL * 1024 * 1024));
  EXPECT_EQ(WriteAndRead(fd.get(), "1G"), std::to_string(1ULL * 1024 * 1024 * 1024));

  // Whitespace-only sets 0; "max" and very large values clamp to "max".
  EXPECT_EQ(WriteAndRead(fd.get(), ""), "0");
  EXPECT_EQ(WriteAndRead(fd.get(), "max"), "max");
  EXPECT_EQ(WriteAndRead(fd.get(), "64K"), std::to_string(64ULL * 1024));
  EXPECT_EQ(WriteAndRead(fd.get(), "9223372036854775807"), "max");  // INT64_MAX

  // Invalid inputs return EINVAL without modifying the previously stored limit.
  EXPECT_EQ(WriteAndRead(fd.get(), "64K"), std::to_string(64ULL * 1024));
  EXPECT_THAT(pwrite(fd.get(), "-1\n", 3, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(pwrite(fd.get(), "+4096\n", 6, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(pwrite(fd.get(), "10KiB\n", 6, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(pwrite(fd.get(), "abc\n", 4, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(ReadFile(high_path), std::to_string(64ULL * 1024) + "\n");
}

TEST_F(CgroupMemoryTest, LimitFilesTruncateWrite) {
  std::string cgroup_path = root_path() + "/mem_limits_trunc";
  ASSERT_TRUE(CreateCgroup(cgroup_path));

  constexpr const char* kLimitFiles[] = {
      kMemoryMinFile, kMemoryLowFile,      kMemoryHighFile,
      kMemoryMaxFile, kMemorySwapHighFile, kMemorySwapMaxFile,
  };
  const std::string expected_bytes = std::to_string(1ULL * 1024 * 1024);

  for (const char* file : kLimitFiles) {
    std::string path = cgroup_path + "/" + file;
    fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_TRUNC));
    ASSERT_TRUE(fd.is_valid()) << path << ": " << strerror(errno);
    EXPECT_EQ(WriteAndRead(fd.get(), "1M"), expected_bytes) << file;

    // Re-opening with O_WRONLY | O_TRUNC must not clear the stored limit.
    fbl::unique_fd trunc_fd(open(path.c_str(), O_WRONLY | O_TRUNC));
    ASSERT_TRUE(trunc_fd.is_valid()) << path << ": " << strerror(errno);
    EXPECT_EQ(ReadFile(path), expected_bytes + "\n") << file;
  }
}

TEST_F(CgroupMemoryTest, OomGroup) {
  std::string cgroup_path = root_path() + "/mem_oom_group";
  ASSERT_TRUE(CreateCgroup(cgroup_path));

  std::string oom_path = cgroup_path + "/" + kMemoryOomGroupFile;
  EXPECT_EQ(ReadFile(oom_path), "0\n");

  fbl::unique_fd fd(open(oom_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  EXPECT_EQ(WriteAndRead(fd.get(), "1"), "1");
  EXPECT_THAT(pwrite(fd.get(), "2\n", 2, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(pwrite(fd.get(), "abc\n", 4, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(ReadFile(oom_path), "1\n");
  EXPECT_EQ(WriteAndRead(fd.get(), "0"), "0");
}

TEST_F(CgroupMemoryTest, Reclaim) {
  std::string cgroup_path = root_path() + "/mem_reclaim";
  ASSERT_TRUE(CreateCgroup(cgroup_path));

  const int64_t page_size = sysconf(_SC_PAGESIZE);
  ASSERT_GT(page_size, 0);
  std::string one_page = std::to_string(page_size) + "\n";

  std::string reclaim_path = cgroup_path + "/" + kMemoryReclaimFile;
  fbl::unique_fd fd(open(reclaim_path.c_str(), O_WRONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  EXPECT_THAT(pwrite(fd.get(), "0\n", 2, 0), SyscallSucceedsWithValue(2));
  EXPECT_THAT(pwrite(fd.get(), one_page.c_str(), one_page.size(), 0),
              SyscallFailsWithErrno(EAGAIN));
  EXPECT_THAT(pwrite(fd.get(), "max\n", 4, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(pwrite(fd.get(), "-1\n", 3, 0), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(pwrite(fd.get(), "invalid\n", 8, 0), SyscallFailsWithErrno(EINVAL));
}

TEST_F(CgroupMemoryTest, EventsInotifyAndEpoll) {
  std::string parent_path = root_path() + "/mem_watch_parent";
  std::string child_path = parent_path + "/child";
  ASSERT_TRUE(CreateCgroup(parent_path));
  ASSERT_TRUE(WriteSubtreeControl(parent_path, "+memory"));
  ASSERT_TRUE(CreateCgroup(child_path));

  constexpr const char* kWatchFiles[] = {kMemoryEventsFile, kMemoryEventsLocalFile};
  // Keep watched event FDs open across `-memory` so inode eviction does not queue `IN_IGNORED` on
  // `inotify_fds`.
  std::vector<fbl::unique_fd> event_fds;
  std::vector<fbl::unique_fd> inotify_fds;
  for (const char* name : kWatchFiles) {
    std::string path = child_path + "/" + name;
    fbl::unique_fd fd(open(path.c_str(), O_RDONLY | O_CLOEXEC));
    ASSERT_TRUE(fd.is_valid()) << path << ": " << strerror(errno);

    // Read initial contents directly from `fd` so kernfs syncs the open file's event counter
    // before polling with `epoll_wait`.
    std::string contents;
    ASSERT_TRUE(files::ReadFileDescriptorToString(fd.get(), &contents)) << path;
    EXPECT_THAT(contents, ::testing::StartsWith(
                              "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n"))
        << path;

    fbl::unique_fd ifd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
    ASSERT_TRUE(ifd.is_valid()) << strerror(errno);
    std::string proc_fd_path = "/proc/self/fd/" + std::to_string(fd.get());
    ASSERT_THAT(inotify_add_watch(ifd.get(), proc_fd_path.c_str(), IN_MODIFY), SyscallSucceeds())
        << path;

    fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_TRUE(epfd.is_valid()) << strerror(errno);
    struct epoll_event ev = {.events = EPOLLPRI | EPOLLET, .data = {.fd = fd.get()}};
    ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, fd.get(), &ev), SyscallSucceeds()) << path;
    struct epoll_event out = {};
    EXPECT_THAT(epoll_wait(epfd.get(), &out, 1, 0), SyscallSucceedsWithValue(0)) << path;

    event_fds.push_back(std::move(fd));
    inotify_fds.push_back(std::move(ifd));
  }

  // Deactivating -memory must not emit spurious inotify IN_MODIFY events.
  ASSERT_TRUE(WriteSubtreeControl(parent_path, "-memory"));
  char buf[128];
  for (const auto& ifd : inotify_fds) {
    EXPECT_THAT(read(ifd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EAGAIN));
  }
}

}  // namespace
