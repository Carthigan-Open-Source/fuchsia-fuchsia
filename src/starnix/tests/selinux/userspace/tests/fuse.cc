// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <new>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/fuse.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "fuse_policy"; }

namespace {

constexpr uint64_t kOwnedFileNodeId = 2;
constexpr uint64_t kOtherOwnerFileNodeId = 3;
constexpr uint64_t kSubdirNodeId = 4;

constexpr uid_t kOtherOwnerUid = 1234;
constexpr uint64_t kInitialFileSize = 16;
constexpr uint64_t kInitialMtimeSec = 1000;

constexpr char kFuseFileContext[] = "test_u:object_r:test_fuse_file_t:s0";

// Domain with `file { read write append getattr open }` and `dir { search getattr open read }` on
// `kFuseFileContext` (explicitly denied `setattr`), and denied `dir { search }` on `fuse_t`.
constexpr char kCallerDomain[] = "test_u:test_r:test_fuse_caller_t:s0";
// Domain with `file { read append getattr setattr open }` and `dir { search getattr setattr open
// read }` on `kFuseFileContext` (explicitly denied `write` on both files and directories).
constexpr char kNoWriteWithSetattrDomain[] = "test_u:test_r:test_fuse_no_write_with_setattr_t:s0";

struct FuseMountOptions {
  bool default_permissions = false;
  std::string_view context_label;
  int32_t access_error = 0;
  uid_t root_uid = 0;
  uint64_t attr_valid = 10;
};

struct SharedFuseState {
  std::atomic<int> access_count{0};
  std::atomic<int> setattr_count{0};
  std::atomic<int> open_count{0};
  std::atomic<int32_t> access_error{0};
  std::atomic<uid_t> root_uid{0};
  std::atomic<uid_t> owned_file_uid{0};
  std::atomic<uint64_t> attr_valid{10};
  std::atomic<uint64_t> owned_file_size{kInitialFileSize};
  std::atomic<uint64_t> owned_file_mtime_sec{kInitialMtimeSec};
};

void WriteResponse(int fd, uint64_t unique, int32_t error, const void* payload = nullptr,
                   size_t payload_size = 0) {
  fuse_out_header header = {};
  header.len = static_cast<uint32_t>(sizeof(header) + payload_size);
  header.error = error;
  header.unique = unique;

  std::vector<char> buf(header.len);
  memcpy(buf.data(), &header, sizeof(header));
  if (payload && payload_size > 0) {
    memcpy(buf.data() + sizeof(header), payload, payload_size);
  }
  ssize_t written = HANDLE_EINTR(write(fd, buf.data(), buf.size()));
  (void)written;
}

bool FillNodeAttr(uint64_t nodeid, const SharedFuseState& state, fuse_attr* attr) {
  memset(attr, 0, sizeof(*attr));
  attr->ino = nodeid;
  attr->blksize = 4096;
  switch (nodeid) {
    case FUSE_ROOT_ID: {
      uid_t uid = state.root_uid.load();
      attr->mode = S_IFDIR | 0777;
      attr->nlink = 2;
      attr->uid = uid;
      attr->gid = uid;
      attr->atime = kInitialMtimeSec;
      attr->mtime = kInitialMtimeSec;
      attr->ctime = kInitialMtimeSec;
      return true;
    }
    case kOwnedFileNodeId: {
      uid_t uid = state.owned_file_uid.load();
      attr->mode = S_IFREG | 0666;
      attr->nlink = 1;
      attr->uid = uid;
      attr->gid = uid;
      attr->size = state.owned_file_size.load();
      attr->atime = state.owned_file_mtime_sec.load();
      attr->mtime = state.owned_file_mtime_sec.load();
      attr->ctime = state.owned_file_mtime_sec.load();
      return true;
    }
    case kOtherOwnerFileNodeId:
      attr->mode = S_IFREG | 0666;
      attr->nlink = 1;
      attr->uid = kOtherOwnerUid;
      attr->gid = kOtherOwnerUid;
      attr->size = kInitialFileSize;
      attr->atime = kInitialMtimeSec;
      attr->mtime = kInitialMtimeSec;
      attr->ctime = kInitialMtimeSec;
      return true;
    case kSubdirNodeId:
      attr->mode = S_IFDIR | 0777;
      attr->nlink = 2;
      attr->uid = 0;
      attr->gid = 0;
      attr->atime = kInitialMtimeSec;
      attr->mtime = kInitialMtimeSec;
      attr->ctime = kInitialMtimeSec;
      return true;
    default:
      return false;
  }
}

int RunFuseDaemon(int fuse_fd, SharedFuseState* state) {
  std::vector<char> buf(65536);
  while (true) {
    ssize_t bytes_read = read(fuse_fd, buf.data(), buf.size());
    if (bytes_read < 0) {
      if (errno == EINTR || errno == ENOENT) {
        continue;
      }
      return errno == ENODEV ? 0 : 1;
    }
    if (static_cast<size_t>(bytes_read) < sizeof(fuse_in_header)) {
      return 2;
    }

    const auto* header = reinterpret_cast<const fuse_in_header*>(buf.data());
    switch (header->opcode) {
      case FUSE_INIT: {
        fuse_init_out out = {};
        out.major = FUSE_KERNEL_VERSION;
        out.minor = FUSE_KERNEL_MINOR_VERSION;
        out.max_write = 4096;
        WriteResponse(fuse_fd, header->unique, 0, &out, sizeof(out));
        break;
      }
      case FUSE_LOOKUP: {
        const char* name = reinterpret_cast<const char*>(header + 1);
        uint64_t nodeid = 0;
        if (header->nodeid == FUSE_ROOT_ID) {
          if (strcmp(name, "file") == 0) {
            nodeid = kOwnedFileNodeId;
          } else if (strcmp(name, "other_owner_file") == 0) {
            nodeid = kOtherOwnerFileNodeId;
          } else if (strcmp(name, "subdir") == 0) {
            nodeid = kSubdirNodeId;
          }
        }
        if (nodeid == 0) {
          WriteResponse(fuse_fd, header->unique, -ENOENT);
          break;
        }
        fuse_entry_out out = {};
        out.nodeid = nodeid;
        out.entry_valid = 10;
        out.attr_valid = state->attr_valid.load();
        FillNodeAttr(nodeid, *state, &out.attr);
        WriteResponse(fuse_fd, header->unique, 0, &out, sizeof(out));
        break;
      }
      case FUSE_GETATTR: {
        fuse_attr_out out = {};
        out.attr_valid = state->attr_valid.load();
        if (!FillNodeAttr(header->nodeid, *state, &out.attr)) {
          WriteResponse(fuse_fd, header->unique, -ENOENT);
          break;
        }
        WriteResponse(fuse_fd, header->unique, 0, &out, sizeof(out));
        break;
      }
      case FUSE_ACCESS: {
        state->access_count.fetch_add(1);
        WriteResponse(fuse_fd, header->unique, state->access_error.load());
        break;
      }
      case FUSE_SETATTR: {
        state->setattr_count.fetch_add(1);
        const auto* in = reinterpret_cast<const fuse_setattr_in*>(header + 1);
        if (header->nodeid == kOwnedFileNodeId) {
          if (in->valid & FATTR_SIZE) {
            state->owned_file_size.store(in->size);
          }
          if ((in->valid & FATTR_MTIME) && !(in->valid & FATTR_MTIME_NOW)) {
            state->owned_file_mtime_sec.store(in->mtime);
          }
        }
        fuse_attr_out out = {};
        out.attr_valid = state->attr_valid.load();
        if (!FillNodeAttr(header->nodeid, *state, &out.attr)) {
          WriteResponse(fuse_fd, header->unique, -ENOENT);
          break;
        }
        WriteResponse(fuse_fd, header->unique, 0, &out, sizeof(out));
        break;
      }
      case FUSE_OPEN: {
        state->open_count.fetch_add(1);
        fuse_open_out out = {};
        out.fh = 1;
        WriteResponse(fuse_fd, header->unique, 0, &out, sizeof(out));
        break;
      }
      case FUSE_OPENDIR: {
        fuse_open_out out = {};
        out.fh = 2;
        WriteResponse(fuse_fd, header->unique, 0, &out, sizeof(out));
        break;
      }
      case FUSE_FLUSH:
      case FUSE_RELEASE:
      case FUSE_RELEASEDIR:
      case FUSE_DESTROY:
        WriteResponse(fuse_fd, header->unique, 0);
        break;
      case FUSE_FORGET:
      case FUSE_BATCH_FORGET:
        // No response is expected for forget requests.
        break;
      default:
        WriteResponse(fuse_fd, header->unique, -ENOSYS);
        break;
    }
  }
}

class ScopedFuseMount {
 public:
  explicit ScopedFuseMount(const FuseMountOptions& opts) {
    auto mapping =
        test_helper::ScopedMMap::MMap(nullptr, sizeof(SharedFuseState), PROT_READ | PROT_WRITE,
                                      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    EXPECT_THAT(mapping, SyscallResultIsOk());
    if (mapping.is_error()) {
      return;
    }
    state_mapping_ = std::move(mapping.value());
    state_ = new (state_mapping_.mapping()) SharedFuseState();
    state_->access_error.store(opts.access_error);
    state_->root_uid.store(opts.root_uid);
    state_->attr_valid.store(opts.attr_valid);

    fbl::unique_fd fuse_fd(open("/dev/fuse", O_RDWR | O_CLOEXEC));
    EXPECT_THAT(fuse_fd.get(), SyscallSucceeds());
    if (!fuse_fd.is_valid()) {
      return;
    }

    std::string options =
        "fd=" + std::to_string(fuse_fd.get()) + ",rootmode=40000,user_id=0,group_id=0";
    if (opts.default_permissions) {
      options += ",default_permissions";
    }
    if (!opts.context_label.empty()) {
      options += ",context=";
      options += opts.context_label;
    }

    const int mount_res = mount("fuse_test", mount_dir_.path().c_str(), "fuse", 0, options.c_str());
    EXPECT_THAT(mount_res, SyscallSucceeds());
    if (mount_res != 0) {
      return;
    }
    mounted_ = true;

    daemon_pid_ = fork();
    if (daemon_pid_ == 0) {
      _exit(RunFuseDaemon(fuse_fd.get(), state_));
    }
    EXPECT_THAT(daemon_pid_, SyscallSucceeds());
  }

  ~ScopedFuseMount() {
    bool clean_umount = false;
    if (mounted_) {
      const int umount_res = umount(mount_dir_.path().c_str());
      EXPECT_THAT(umount_res, SyscallSucceeds());
      clean_umount = (umount_res == 0);
      if (!clean_umount) {
        EXPECT_THAT(umount2(mount_dir_.path().c_str(), MNT_DETACH), SyscallSucceeds());
        if (daemon_pid_ > 0) {
          kill(daemon_pid_, SIGKILL);
        }
      }
    }
    if (daemon_pid_ > 0) {
      int status = 0;
      const pid_t waited = HANDLE_EINTR(waitpid(daemon_pid_, &status, 0));
      EXPECT_THAT(waited, SyscallSucceedsWithValue(daemon_pid_));
      if (clean_umount && waited == daemon_pid_) {
        EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0) << "status=" << status;
      }
    }
    if (state_) {
      state_->~SharedFuseState();
      state_ = nullptr;
    }
  }

  ScopedFuseMount(const ScopedFuseMount&) = delete;
  ScopedFuseMount& operator=(const ScopedFuseMount&) = delete;

  bool is_valid() const { return mounted_ && daemon_pid_ > 0 && state_ != nullptr; }
  const std::string& path() const { return mount_dir_.path(); }
  const SharedFuseState& state() const { return *state_; }
  SharedFuseState& mutable_state() { return *state_; }

 private:
  test_helper::ScopedTempDir mount_dir_;
  test_helper::ScopedMMap state_mapping_;
  SharedFuseState* state_ = nullptr;
  pid_t daemon_pid_ = -1;
  bool mounted_ = false;
};

class FuseTestBase : public IsolatedMountNamespaceTest {
 protected:
  static void SetUpTestSuite() {
    IsolatedMountNamespaceTest::SetUpTestSuite();
    ASSERT_THAT(EnsureDeviceNode("/dev/fuse", S_IFCHR | 0666, makedev(10, 229)),
                SyscallResultIsOk());
  }
};

class FuseAccessTest : public FuseTestBase, public ::testing::WithParamInterface<bool> {};

class FuseWithoutDefaultPermissionsTest : public FuseTestBase {};

// Verify that when SELinux policy denies `file { write }` (while the FUSE daemon itself is
// permissive), `access(W_OK)`, `truncate()`, `open(O_RDONLY | O_TRUNC)`, and `open(O_WRONLY)` fail
// with `EACCES` regardless of `default_permissions`, and neither `FUSE_SETATTR` nor `FUSE_OPEN` is
// delivered to the FUSE daemon.
TEST_P(FuseAccessTest, AccessAndTruncateDeniedWithoutWrite) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    EXPECT_THAT(access(file_path.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(file_path.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(truncate(file_path.c_str(), 0), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(file_path.c_str(), O_RDONLY | O_TRUNC), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(file_path.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
  }));

  // Confirm `default_permissions` handles `access()` locally without issuing `FUSE_ACCESS`, while
  // without `default_permissions` the daemon received and permitted `FUSE_ACCESS` for only the two
  // `access()` calls (so the denials came from SELinux MAC and `truncate()`/`open()` did not emit
  // `FUSE_ACCESS`).
  EXPECT_EQ(fuse.state().access_count.load(), default_permissions ? 0 : 2);
  EXPECT_EQ(fuse.state().setattr_count.load(), 0);
  EXPECT_EQ(fuse.state().open_count.load(), 0);
  EXPECT_EQ(fuse.state().owned_file_size.load(), kInitialFileSize);
}

// Verify that an allowed domain can `access(R_OK | W_OK)`, `truncate()`, and `open(O_TRUNC)` on
// FUSE mounts both with and without `default_permissions`.
TEST_P(FuseAccessTest, AccessAndTruncateAllowedWithWrite) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(access(file_path.c_str(), R_OK | W_OK), SyscallSucceeds());
    EXPECT_THAT(truncate(file_path.c_str(), 4), SyscallSucceeds());
    fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY | O_TRUNC));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 2);
  EXPECT_EQ(fuse.state().owned_file_size.load(), 0u);
}

// Verify that `open(O_WRONLY | O_APPEND)` preserves `PermissionFlags::APPEND` and checks SELinux
// `file { append }` rather than `file { write }` both with and without `default_permissions`.
TEST_P(FuseAccessTest, OpenAppendOnlyAllowedWithoutWrite) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    fbl::unique_fd fd(open(file_path.c_str(), O_WRONLY | O_APPEND));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }));

  EXPECT_EQ(fuse.state().open_count.load(), 1);
}

// Verify that `chdir()`, `access(X_OK)`, and path traversal fail with `EACCES` when SELinux denies
// `dir { search }` on a FUSE mount even without `default_permissions`.
TEST_P(FuseAccessTest, ChdirAndSearchDeniedWithoutSearch) {
  const bool default_permissions = GetParam();
  // Default `genfscon fuse /` labels the mount `system_u:object_r:fuse_t:s0`, on which
  // `kCallerDomain` has no `dir { search }` permission.
  ScopedFuseMount fuse({.default_permissions = default_permissions});
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(chdir(fuse.path().c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(fuse.path().c_str(), X_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(file_path.c_str(), F_OK), SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().access_count.load(), default_permissions ? 0 : 2);
}

// Verify that `chdir()` succeeds for a domain granted `dir { search }`.
TEST_P(FuseAccessTest, ChdirAllowedWithSearch) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string subdir_path = fuse.path() + "/subdir";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(chdir(fuse.path().c_str()), SyscallSucceeds());
    EXPECT_THAT(chdir(subdir_path.c_str()), SyscallSucceeds());
  }));
}

// Verify that setting explicit timestamps via `utimensat()` checks `file { setattr }` (not
// `file { write }`) on FUSE mounts both with and without `default_permissions`.
TEST_P(FuseAccessTest, UtimensatExplicitTimesRequiresSetattrNotWrite) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";
  const struct timespec times_allowed[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };
  const struct timespec times_denied[2] = {
      {.tv_sec = 3000, .tv_nsec = 0},
      {.tv_sec = 3000, .tv_nsec = 0},
  };

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // `kNoWriteWithSetattrDomain` has `file { setattr }` without `file { write }` and owns `file`.
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), times_allowed, 0), SyscallSucceeds());
  }));
  EXPECT_EQ(fuse.state().setattr_count.load(), 1);
  EXPECT_EQ(fuse.state().owned_file_mtime_sec.load(), 2000u);

  // `kCallerDomain` has `file { write }` without `file { setattr }`: must fail with `EACCES` and
  // not send `FUSE_SETATTR`.
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), times_denied, 0),
                SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_EQ(fuse.state().setattr_count.load(), 1);
  EXPECT_EQ(fuse.state().owned_file_mtime_sec.load(), 2000u);
}

// Verify that setting explicit timestamps as a non-owner without `CAP_FOWNER` (with `file {
// setattr }` permitted) fails with `EPERM` when `default_permissions` is enabled, but delegates
// discretionary ownership checks to the FUSE daemon and sends `FUSE_SETATTR` when
// `default_permissions` is not set (matching Linux's `fuse_setattr()` skipping
// `setattr_prepare()`).
TEST_P(FuseAccessTest, UtimensatExplicitTimesNonOwnerWithoutCapFowner) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/other_owner_file";
  const struct timespec times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    if (default_permissions) {
      EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), times, 0), SyscallFailsWithErrno(EPERM));
    } else {
      EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), times, 0), SyscallSucceeds());
    }
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), default_permissions ? 0 : 1);
}

// Verify that setting timestamps to `UTIME_NOW` (`times == nullptr`) as the file owner without
// `CAP_FOWNER` requires `file { write }` rather than `file { setattr }`, matching Linux's
// `utimes_common()` -> `notify_change(ATTR_TOUCH)` -> `selinux_inode_setattr()`.
TEST_P(FuseAccessTest, UtimensatNowOwnerAllowedWithoutSetattr) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  // `kCallerDomain` has `file { write }` without `file { setattr }` and owns `file` (`uid == 0`).
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), nullptr, 0), SyscallSucceeds());
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 1);
}

// Verify that setting timestamps to `UTIME_NOW` (`times == nullptr`) as the file owner without
// `CAP_FOWNER` requires `file { write }` even when `file { setattr }` is granted.
TEST_P(FuseAccessTest, UtimensatNowOwnerDeniedWithoutWrite) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), nullptr, 0), SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 0);
}

// Verify that setting timestamps to `UTIME_NOW` (`times == nullptr`) as a non-owner with write
// access (without `CAP_FOWNER` or `file { setattr }`) succeeds.
TEST_P(FuseAccessTest, UtimensatNowNonOwnerAllowedWithWrite) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/other_owner_file";

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), nullptr, 0), SyscallSucceeds());
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 1);
}

// Verify that setting timestamps to `UTIME_NOW` (`times == nullptr`) as a non-owner without
// `CAP_FOWNER` requires `file { write }` even when `file { setattr }` is granted and
// `default_permissions` is not set.
TEST_P(FuseAccessTest, UtimensatNowNonOwnerDeniedWithoutWrite) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/other_owner_file";

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), nullptr, 0), SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 0);
}

// Verify that `utimensat(..., nullptr, 0)` on a FUSE root node refreshes uninitialized attributes
// before checking ownership so a non-owner `fsuid == 0` caller without `CAP_FOWNER` still enforces
// `dir { write }`.
TEST_P(FuseAccessTest, UtimensatNowRefreshesExpiredRootUid) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
      .root_uid = kOtherOwnerUid,
  });
  ASSERT_TRUE(fuse.is_valid());

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, fuse.path().c_str(), nullptr, 0),
                SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 0);
}

// Verify that `utimensat(..., nullptr, 0)` refreshes expired node attributes before checking
// ownership when a file's owner changes after `attr_valid` expires.
TEST_P(FuseAccessTest, UtimensatNowRefreshesExpiredFileUid) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
      .attr_valid = 0,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  // Populate the cached node with `uid == 0`, then change the server-side owner to
  // `kOtherOwnerUid` while `attr_valid == 0` forces a refresh on the next check.
  struct stat st = {};
  ASSERT_THAT(stat(file_path.c_str(), &st), SyscallSucceeds());
  ASSERT_EQ(st.st_uid, 0u);
  fuse.mutable_state().owned_file_uid.store(kOtherOwnerUid);

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), nullptr, 0), SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 0);
}

// Verify that `chmod()`, `chown()`, and explicit-timestamp `utimensat()` by a non-owner enforce
// SELinux `file { setattr }` (`EACCES`) before DAC/capability checks and before sending
// `FUSE_SETATTR`, both with and without `default_permissions`.
// Regression test for https://fxbug.dev/592580871.
TEST_P(FuseAccessTest, SetattrChecksSelinuxBeforeDacAndDaemon) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/other_owner_file";
  const struct timespec times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(chmod(file_path.c_str(), 0600), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(chown(file_path.c_str(), 2, 2), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), times, 0), SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 0);
}

// Verify that `utimensat(..., nullptr, 0)` with `CAP_FOWNER` held (denied by SELinux) checks
// ownership before auditing `CAP_FOWNER`: the file owner emits no `fowner` AVC, while a non-owner
// audits `CAP_FOWNER` before falling back to write access, both with and without
// `default_permissions`.
// Regression test for https://fxbug.dev/592580871.
TEST_P(FuseAccessTest, UtimensatNowCapFownerAuditing) {
  const bool default_permissions = GetParam();
  ScopedFuseMount fuse({
      .default_permissions = default_permissions,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string owned_path = fuse.path() + "/file";
  std::string other_owner_path = fuse.path() + "/other_owner_file";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, owned_path.c_str(), nullptr, 0), SyscallSucceeds());
    EXPECT_THAT(utimensat(AT_FDCWD, other_owner_path.c_str(), nullptr, 0), SyscallSucceeds());
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 2);
}

// Verify that when a FUSE daemon without `default_permissions` returns `-ENOSYS` for `FUSE_ACCESS`,
// SELinux MAC checks still run on both the initial call and subsequent cached short-circuited
// calls.
TEST_F(FuseWithoutDefaultPermissionsTest, AccessDeniedBySelinuxWhenDaemonReturnsEnosys) {
  ScopedFuseMount fuse({
      .default_permissions = false,
      .context_label = kFuseFileContext,
      .access_error = -ENOSYS,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    // Initial call triggers `FUSE_ACCESS`, receives `-ENOSYS`, and still enforces SELinux `write`.
    EXPECT_THAT(access(file_path.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    // Subsequent calls short-circuit `FUSE_ACCESS` via cached `ENOSYS` and still enforce SELinux.
    EXPECT_THAT(access(file_path.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(file_path.c_str(), R_OK), SyscallSucceeds());
  }));

  EXPECT_EQ(fuse.state().access_count.load(), 1);
}

// Verify that when a FUSE daemon without `default_permissions` denies `FUSE_ACCESS` with
// `-EACCES`, the denial short-circuits before `security::fs_node_permission` without emitting an
// AVC denial.
TEST_F(FuseWithoutDefaultPermissionsTest, AccessDeniedByDaemonShortCircuitsBeforeSelinux) {
  ScopedFuseMount fuse({
      .default_permissions = false,
      .context_label = kFuseFileContext,
      .access_error = -EACCES,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/file";

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kNoWriteWithSetattrDomain, [&] {
    EXPECT_THAT(access(file_path.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(file_path.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().access_count.load(), 2);
}

// Verify that without `default_permissions`, setting explicit timestamps as a non-owner without
// `CAP_FOWNER` still enforces SELinux `file { setattr }` and fails with `EACCES` before sending
// `FUSE_SETATTR`.
TEST_F(FuseWithoutDefaultPermissionsTest, UtimensatExplicitTimesNonOwnerDeniedWithoutSetattr) {
  ScopedFuseMount fuse({
      .default_permissions = false,
      .context_label = kFuseFileContext,
  });
  ASSERT_TRUE(fuse.is_valid());

  std::string file_path = fuse.path() + "/other_owner_file";
  const struct timespec times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };

  test_helper::UnsetCapability(CAP_FOWNER);
  auto restore_cap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FOWNER); });

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs(kCallerDomain, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, file_path.c_str(), times, 0), SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_EQ(fuse.state().setattr_count.load(), 0);
}

INSTANTIATE_TEST_SUITE_P(FuseAccessTests, FuseAccessTest, ::testing::Values(false, true),
                         [](const ::testing::TestParamInfo<bool>& info) {
                           return info.param ? "WithDefaultPermissions"
                                             : "WithoutDefaultPermissions";
                         });

}  // namespace
